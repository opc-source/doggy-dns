//! Kernel-side Response Rate Limiting for cache hits.
//!
//! The table is per-CPU (`LruPerCpuHashMap`), so no lock is needed and a lost
//! update cannot weaken the limit. Userspace divides each configured rate by
//! the CPU count and stores it in milli-tokens per second, so the per-CPU
//! buckets together approximate the configured aggregate rate at millisecond
//! resolution.

use crate::{
    RRL_BUCKET_SCRATCH, RRL_BUCKETS, RRL_CONFIG, RRL_EXEMPT_V4, RRL_EXEMPT_V6, RRL_KEY_SCRATCH,
};
use aya_ebpf::{helpers::bpf_ktime_get_ns, maps::lpm_trie::Key};
use doggy_dns_xdp_abi::{
    RRL_CATEGORY_NODATA, RRL_CATEGORY_NXDOMAIN, RRL_CATEGORY_POSITIVE, RRL_CATEGORY_REFERRAL,
    RRL_TOKEN_SCALE,
};

use crate::protocol::mapped_v4;

/// What the kernel should do with one cache hit.
pub(crate) enum Verdict {
    Pass,
    /// `log_only`: replay normally, count the over-limit hit.
    Logged,
    Drop,
    Truncate,
}

/// Charge one cache hit. `src` points at the source address in the packet and
/// `end` is the frame end. The bytes are copied with constant offsets: a
/// variable offset into the packet (`src + prefix_bytes`) drops the verifier's
/// packet range, so the mask runs on the scratch key instead.
#[inline(always)]
pub(crate) fn charge(family: u8, src: *const u8, end: usize, category: u8) -> Verdict {
    let Some(config) = RRL_CONFIG.get(0) else {
        return Verdict::Pass;
    };
    if config.enabled == 0 {
        return Verdict::Pass;
    }
    let rate = match category {
        RRL_CATEGORY_POSITIVE => config.positive_milli_per_second,
        RRL_CATEGORY_NODATA => config.nodata_milli_per_second,
        RRL_CATEGORY_NXDOMAIN => config.nxdomain_milli_per_second,
        RRL_CATEGORY_REFERRAL => config.referral_milli_per_second,
        _ => return Verdict::Pass,
    };
    if rate == 0 {
        return Verdict::Pass;
    }

    let range = if family == 6 { 16usize } else { 4usize };
    if (src as usize).saturating_add(range) > end {
        return Verdict::Pass;
    }

    // Build the key in the per-CPU scratch, not on the BPF stack: the cache
    // programs run with a tight stack budget, and a 24-byte key plus a 24-byte
    // bucket on the stack left too little headroom for the parse and replay
    // frames.
    let Some(key_ptr) = RRL_KEY_SCRATCH.get_ptr_mut(0) else {
        return Verdict::Pass;
    };
    let dst = key_ptr.cast::<u8>();
    // Wide moves at constant offsets: `src` has `range` readable bytes (checked
    // above) and `dst` addresses the 24-byte scratch key. Byte-wise copies here
    // cost sixteen load/store pairs per address instead of two.
    // Safety: as above. For IPv4 only the low four bytes are written here;
    // `mask_map` zeroes the rest, so their prior contents never matter.
    unsafe {
        if family == 6 {
            let lo = *(src as *const u64);
            let hi = *(src.add(8) as *const u64);
            *(dst as *mut u64) = lo;
            *(dst.add(8) as *mut u64) = hi;
        } else {
            let v4 = *(src as *const u32);
            *(dst as *mut u32) = v4;
        }
    }

    // An IPv4-mapped IPv6 source is charged as IPv4, like the userspace
    // `normalize_ip` and the ACL stage's `mapped_v4`. Without this it lands in
    // a v6 prefix bucket the userspace limiter never uses, and the IPv4
    // exemption list — the only form `Cidr::parse` accepts — cannot exempt it.
    let family = if family == 6 {
        // Safety: the copy above wrote all sixteen `addr` bytes.
        match mapped_v4(unsafe { &*(dst as *const [u8; 16]) }) {
            // Safety: as above; only the low four bytes matter once the family
            // is 4, and `mask_map` zeroes the rest.
            Some(v4) => {
                unsafe { *(dst as *mut [u8; 4]) = v4 };
                4
            }
            None => 6,
        }
    } else {
        family
    };

    // Clamp before deriving the byte offset: the verifier sees the raw u8 range
    // (0..255) and would otherwise reject `addr + prefix_len / 8` past the
    // 24-byte key.
    let bits = if family == 6 {
        u32::from(config.ipv6_prefix_len).min(128)
    } else {
        u32::from(config.ipv4_prefix_len).min(32)
    };

    // Exemption is tested against the client's own address, before the prefix
    // mask, matching the userspace `cidr.contains(ip)` check. Masking first
    // would silently drop every exempt CIDR narrower than the RRL prefix
    // length: a /32 exemption under the default /24 masks to a /24 network
    // address that no /32 trie entry contains.
    if is_exempt(family, dst) {
        return Verdict::Pass;
    }

    mask_map(dst, bits);
    // Safety: `mask_map` wrote all 16 `addr` bytes, and this writes the two
    // scalar fields.
    unsafe {
        core::ptr::addr_of_mut!((*key_ptr).tag)
            .write(u32::from(family) | (u32::from(category) << 8));
        core::ptr::addr_of_mut!((*key_ptr)._pad).write(0);
    }
    let key = unsafe { &*key_ptr };

    // At least one response of burst per CPU, even when the configured window
    // holds fewer than one response across the whole machine. Userspace clamps
    // `rate` to 1_000_000 milli/s and `window_secs` is u32, so this product
    // stays inside u64 — a plain multiply avoids the `__multi3` libcall.
    let capacity = (rate * u64::from(config.window_secs)).max(RRL_TOKEN_SCALE);
    let now = unsafe { bpf_ktime_get_ns() };

    let Some(bucket) = RRL_BUCKETS.get_ptr_mut(key) else {
        // The first hit of a new prefix is served, like the userspace bucket
        // that starts full and charges itself. The value is built in scratch
        // for the same stack reason as the key.
        let Some(new_ptr) = RRL_BUCKET_SCRATCH.get_ptr_mut(0) else {
            return Verdict::Pass;
        };
        // Safety: the scratch belongs to this CPU and every field is written.
        unsafe {
            core::ptr::addr_of_mut!((*new_ptr).tokens)
                .write(capacity.saturating_sub(RRL_TOKEN_SCALE));
            core::ptr::addr_of_mut!((*new_ptr).last_ns).write(now);
            core::ptr::addr_of_mut!((*new_ptr).over_limit).write(0);
        }
        let _ = RRL_BUCKETS.insert(key, unsafe { &*new_ptr }, 0);
        return Verdict::Pass;
    };
    // Safety: the pointer belongs to this CPU's map lookup result and stays
    // valid for the duration of the program.
    let bucket = unsafe { &mut *bucket };

    let window_ns = u64::from(config.window_secs) * 1_000_000_000;
    let idle_ns = now.saturating_sub(bucket.last_ns);
    if idle_ns >= window_ns {
        // A full window refills to capacity; the excess is irrelevant, and
        // skipping the multiplication keeps every product inside u64.
        bucket.tokens = capacity;
        bucket.last_ns = now;
    } else {
        let elapsed_ms = idle_ns / 1_000_000;
        if elapsed_ms > 0 {
            let refill = elapsed_ms * rate / RRL_TOKEN_SCALE;
            bucket.tokens = (bucket.tokens + refill).min(capacity);
            // Advance by the consumed whole milliseconds only. Setting
            // `last_ns = now` would discard the sub-millisecond remainder on
            // every hit and starve refill above 1 kHz.
            bucket.last_ns += elapsed_ms * 1_000_000;
        }
    }

    if bucket.tokens >= RRL_TOKEN_SCALE {
        bucket.tokens -= RRL_TOKEN_SCALE;
        bucket.over_limit = 0;
        return Verdict::Pass;
    }

    bucket.over_limit += 1;
    if config.log_only != 0 {
        return Verdict::Logged;
    }
    // Count up to N instead of `over_limit % slip`: a variable 64-bit modulo
    // can lower to a compiler-rt call, which an eBPF program cannot link.
    if config.slip > 0 && bucket.over_limit >= u64::from(config.slip) {
        bucket.over_limit = 0;
        return Verdict::Truncate;
    }
    Verdict::Drop
}

/// Mask the copied address in place, zeroing every byte outside the prefix.
///
/// Two 64-bit words rather than sixteen byte writes: the offsets are constant,
/// which is what the verifier can bound, and the whole thing stays
/// branch-free. Bytes past the copied prefix are masked away without their
/// value mattering, so an IPv4 key needs no zero padding first.
#[inline(always)]
fn mask_map(addr: *mut u8, bits: u32) {
    let full = bits / 8;
    let partial = bits % 8;
    // Byte `full` keeps its top `partial` bits. `partial_mask(0)` is zero, so
    // a byte-aligned prefix needs no special case.
    let edge = u64::from(partial_mask(partial)) << ((full % 8) * 8);
    // Bytes `0..full` are kept whole. `full` is at most 16, so on either word
    // the shift below stays below 64.
    let keep_lo = if full >= 8 {
        u64::MAX
    } else {
        ((1u64 << (full * 8)) - 1) | edge
    };
    let keep_hi = if full >= 16 {
        u64::MAX
    } else if full >= 8 {
        ((1u64 << ((full - 8) * 8)) - 1) | edge
    } else {
        0
    };
    // Safety: `addr` addresses the 16-byte `addr` field of the scratch key,
    // and the scratch is a map value, so both words are readable.
    unsafe {
        let lo = *(addr as *const u64);
        let hi = *(addr.add(8) as *const u64);
        *(addr as *mut u64) = lo & keep_lo;
        *(addr.add(8) as *mut u64) = hi & keep_hi;
    }
}

/// The top `bits` bits of a byte, for `bits` in `1..=7`.
#[inline(always)]
fn partial_mask(bits: u32) -> u8 {
    !(0xFFu8 >> bits)
}

/// Whether the client is exempt. `addr` holds the raw source address; only
/// the family's own bytes are read, so an IPv4 key needs no zero padding.
#[inline(always)]
fn is_exempt(family: u8, addr: *const u8) -> bool {
    if family == 4 {
        // Safety: the caller copied four bytes to `addr`.
        let key = unsafe { *(addr as *const [u8; 4]) };
        return RRL_EXEMPT_V4.get(&Key::new(32, key)).is_some();
    }
    // Safety: the caller copied sixteen bytes to `addr`.
    let key = unsafe { *(addr as *const [u8; 16]) };
    RRL_EXEMPT_V6.get(&Key::new(128, key)).is_some()
}
