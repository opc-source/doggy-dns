//! Kernel-side Response Rate Limiting for cache hits.
//!
//! The table is per-CPU (`PerCpuHashMap`) and never evicts rows: a full table
//! falls back to userspace instead of resetting a rate bucket, so rotating
//! prefixes cannot regain burst credit. No lock is needed and a lost update
//! cannot weaken the limit. Userspace divides each configured rate by
//! the CPU count and stores it in milli-tokens per second, so the per-CPU
//! buckets together approximate the configured aggregate rate. Refill keeps
//! nanosecond precision and carries the fractional milli-token forward between
//! hits, so a per-CPU rate below one response per millisecond still refills.

use crate::{
    RRL_BUCKET_SCRATCH, RRL_BUCKETS, RRL_CONFIG, RRL_EXEMPT_V4, RRL_EXEMPT_V6, RRL_KEY_SCRATCH,
};
use aya_ebpf::{helpers::bpf_ktime_get_ns, maps::lpm_trie::Key};
use doggy_dns_xdp_abi::{RRL_TOKEN_SCALE, RrlBucket, rrl_refill};

use crate::protocol::mapped_v4;

/// One lookup owns all budgets. Aggregate buckets store their next free
/// transmission times, avoiding three independent map lookups and refills.
#[repr(C)]
pub(crate) struct Prefix {
    categories: [RrlBucket; 5],
    next_response: u64,
    next_byte: u64,
    response_epoch: u32,
    byte_epoch: u32,
}

const _: () = assert!(core::mem::size_of::<Prefix>() == doggy_dns_xdp_abi::RRL_ROW_LEN);

/// What the kernel should do with one cache hit.
pub(crate) enum Verdict {
    Fallback,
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
pub(crate) fn charge(family: u8, src: *const u8, end: usize, category: u8, size: u16) -> Verdict {
    let Some(config) = RRL_CONFIG.get(0) else {
        return Verdict::Fallback;
    };
    if config.enabled == doggy_dns_xdp_abi::RRL_BYPASS {
        return Verdict::Fallback;
    }
    if config.enabled == 0 {
        return Verdict::Pass;
    }
    let range = if family == 6 { 16usize } else { 4usize };
    if (src as usize).saturating_add(range) > end {
        return Verdict::Fallback;
    }

    // A full category match here multiplies verifier states across key
    // construction and map lookups. The policy writer folds in both budgets.
    if config.unlimited_categories & (1u16 << (category & 7)) != 0 {
        return Verdict::Pass;
    }

    // Build the key in the per-CPU scratch, not on the BPF stack: the cache
    // programs run with a tight stack budget, and a 24-byte key plus a 32-byte
    // bucket on the stack left too little headroom for the parse and replay
    // frames.
    let Some(key_ptr) = RRL_KEY_SCRATCH.get_ptr_mut(0) else {
        return Verdict::Fallback;
    };
    let dst = key_ptr.cast::<u8>();
    // The Ethernet header leaves the source at offset 26 or 22. Bounds
    // checks prove readability, but packet memory has no word alignment.
    // Safety: the range check covers the source, and the per-CPU scratch
    // holds 16 address bytes. mask_map clears the unused IPv4 suffix.
    unsafe {
        if family == 6 {
            dst.cast::<[u8; 16]>().write(src.cast::<[u8; 16]>().read());
        } else {
            dst.cast::<[u8; 4]>().write(src.cast::<[u8; 4]>().read());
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
    if config.has_exemptions != 0 && is_exempt(family, dst) {
        return Verdict::Pass;
    }

    mask_map(dst, bits);
    let key = unsafe { &mut *key_ptr };
    key._pad = 0;
    key.tag = u32::from(family);
    let ptr = match RRL_BUCKETS.get_ptr_mut(key) {
        Some(ptr) => ptr,
        None => {
            let Some(zero) = RRL_BUCKET_SCRATCH.get(0) else {
                return Verdict::Fallback;
            };
            // BPF_NOEXIST protects a simultaneous insertion on another CPU.
            let _ = RRL_BUCKETS.insert(key, zero, 1);
            let Some(ptr) = RRL_BUCKETS.get_ptr_mut(key) else {
                return Verdict::Fallback;
            };
            ptr
        }
    };
    // This CPU owns the row for the remainder of the program.
    let row = unsafe { &mut *ptr };
    // Deadlines are expressed in time at the previous rate. Reset lazily,
    // including rows that saw no traffic while the policy was disabled.
    if row.response_epoch != config.response_epoch {
        row.next_response = 0;
        row.response_epoch = config.response_epoch;
    }
    if row.byte_epoch != config.byte_epoch {
        row.next_byte = 0;
        row.byte_epoch = config.byte_epoch;
    }
    let now = unsafe { bpf_ktime_get_ns() };
    let window_ns = u64::from(config.window_secs) * 1_000_000_000;
    let interval = config.response_interval_ns;
    let next_response = row.next_response.max(now) + interval;
    let byte_rate = config.bytes_per_second;
    let byte_cost = if byte_rate == 0 {
        0
    } else {
        // Branchless ceiling: size is at most u16::MAX, so the numerator
        // cannot overflow. Avoids div_ceil's remainder branch, which
        // multiplies verifier states in the bucket path.
        (u64::from(size) * 1_000_000_000 + byte_rate - 1) / byte_rate
    };
    let next_byte = row.next_byte.max(now) + byte_cost;
    if (interval != 0 && next_response > now + window_ns.max(interval))
        || (byte_rate != 0 && next_byte > now + window_ns)
    {
        return if config.log_only != 0 {
            Verdict::Logged
        } else {
            Verdict::Drop
        };
    }
    let (index, rate) = config.category_rate(category);
    let mut verdict = Verdict::Pass;
    if rate != 0 {
        let bucket = &mut row.categories[index];
        let capacity = (rate * u64::from(config.window_secs)).max(RRL_TOKEN_SCALE);
        if bucket.last_ns == 0 {
            bucket.tokens = capacity;
        } else {
            (bucket.tokens, bucket.carry) = rrl_refill(
                bucket.tokens,
                bucket.carry,
                now.saturating_sub(bucket.last_ns),
                rate,
                window_ns,
                capacity,
            );
        }
        bucket.last_ns = now;
        if bucket.tokens >= RRL_TOKEN_SCALE {
            bucket.tokens -= RRL_TOKEN_SCALE;
            bucket.over_limit = 0;
        } else {
            bucket.over_limit = bucket.over_limit.saturating_add(1);
            if category != doggy_dns_xdp_abi::RRL_CATEGORY_ERROR
                && config.slip > 0
                && bucket.over_limit >= u64::from(config.slip)
            {
                bucket.over_limit = 0;
                verdict = if config.log_only != 0 {
                    Verdict::Logged
                } else {
                    Verdict::Truncate
                };
            } else {
                return if config.log_only != 0 {
                    Verdict::Logged
                } else {
                    Verdict::Drop
                };
            }
        }
    }
    row.next_response = next_response;
    row.next_byte = next_byte;
    verdict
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
