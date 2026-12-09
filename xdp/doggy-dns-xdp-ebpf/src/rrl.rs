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
    // Clamp before deriving the byte offset: the verifier sees the raw u8 range
    // (0..255) and would otherwise reject `addr + prefix_len / 8` past the
    // 24-byte key.
    let bits = if family == 6 {
        u32::from(config.ipv6_prefix_len).min(128)
    } else {
        u32::from(config.ipv4_prefix_len).min(32)
    };

    // Build the key in the per-CPU scratch, not on the BPF stack: the cache
    // programs are already close to the 512-byte limit, and a 24-byte key plus
    // a 24-byte new bucket pushed `dns_xdp_v6` over it.
    let Some(key_ptr) = RRL_KEY_SCRATCH.get_ptr_mut(0) else {
        return Verdict::Pass;
    };
    let dst = key_ptr.cast::<u8>();
    // Constant offsets only: this is the part the verifier can bound. IPv4
    // leaves 4..16 for `mask_map` to zero without reading them.
    // Safety: `src` has `needed` readable bytes (checked above) and `dst`
    // addresses the 24-byte scratch key.
    unsafe {
        *dst = *src;
        *dst.add(1) = *src.add(1);
        *dst.add(2) = *src.add(2);
        *dst.add(3) = *src.add(3);
        if family == 6 {
            *dst.add(4) = *src.add(4);
            *dst.add(5) = *src.add(5);
            *dst.add(6) = *src.add(6);
            *dst.add(7) = *src.add(7);
            *dst.add(8) = *src.add(8);
            *dst.add(9) = *src.add(9);
            *dst.add(10) = *src.add(10);
            *dst.add(11) = *src.add(11);
            *dst.add(12) = *src.add(12);
            *dst.add(13) = *src.add(13);
            *dst.add(14) = *src.add(14);
            *dst.add(15) = *src.add(15);
        }
    }
    mask_map(dst, range, bits);
    // Safety: `mask_map` wrote all 16 `addr` bytes (reading only the copied
    // prefix), and this writes the two scalar fields.
    unsafe {
        core::ptr::addr_of_mut!((*key_ptr).tag)
            .write(u32::from(family) | (u32::from(category) << 8));
        core::ptr::addr_of_mut!((*key_ptr)._pad).write(0);
    }
    let key = unsafe { &*key_ptr };

    if is_exempt(family, &key.addr) {
        return Verdict::Pass;
    }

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
/// Bytes `0..len` of `addr` are initialised; every byte `0..16` is written.
/// The mask runs on the scratch key, where a variable offset keeps a known
/// map-value range (a variable offset into the packet does not).
#[inline(always)]
fn mask_map(addr: *mut u8, len: usize, bits: u32) {
    let full = (bits / 8) as usize;
    let partial = bits % 8;
    let mut i = 0;
    while i < 16 {
        let value = if i < len && i < full {
            // Safety: bytes `0..len` were copied into the scratch.
            unsafe { *addr.add(i) }
        } else if i < len && i == full && partial != 0 {
            // Safety: as above.
            unsafe { *addr.add(i) & partial_mask(partial) }
        } else {
            0
        };
        // Safety: `i < 16` and the key's address field is 16 bytes.
        unsafe { *addr.add(i) = value };
        i += 1;
    }
}

#[inline(always)]
fn partial_mask(bits: u32) -> u8 {
    let mut mask = 0u8;
    let mut i = 0u32;
    while i < 8 {
        if i < bits {
            mask |= 1u8 << (7 - i);
        }
        i += 1;
    }
    mask
}

#[inline(always)]
fn is_exempt(family: u8, addr: &[u8; 16]) -> bool {
    if family == 4 {
        let key = [addr[0], addr[1], addr[2], addr[3]];
        return RRL_EXEMPT_V4.get(&Key::new(32, key)).is_some();
    }
    RRL_EXEMPT_V6.get(&Key::new(128, *addr)).is_some()
}
