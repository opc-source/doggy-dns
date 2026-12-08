#![no_std]
#![no_main]

mod cache;
mod dns;
mod protocol;

use aya_ebpf::{
    bindings::xdp_action,
    macros::{map, xdp},
    maps::{Array, LruHashMap, PerCpuArray},
    programs::XdpContext,
};
use doggy_dns_xdp_abi::{CacheKey, CacheValue, XdpRuntimeConfig, XdpStats};

#[map]
static DNS_CACHE: LruHashMap<CacheKey, CacheValue> = LruHashMap::with_max_entries(65536, 0);

/// Single-entry map holding the settings the userspace loader supplies.
#[map]
static XDP_CONFIG: Array<XdpRuntimeConfig> = Array::with_max_entries(1, 0);

/// Per-CPU counters classified at the single exit point of the program.
#[map]
static XDP_STATS: PerCpuArray<XdpStats> = PerCpuArray::with_max_entries(1, 0);

/// Why a packet fetched or matched nothing in the cache.
pub(crate) enum Outcome {
    Hit,
    StaleHit,
    NegativeHit,
    StaleNegativeHit,
    Miss,
    Expired,
    Drop,
}

#[xdp]
pub fn dns_xdp(ctx: XdpContext) -> u32 {
    let (action, outcome) = match cache::run(&ctx) {
        Ok(result) => result,
        // Errors only happen after the frame has been resized, so the packet
        // can no longer be handed on as the original query. Every failure site
        // logs before returning `Err`, so this catch-all stays silent.
        Err(()) => (xdp_action::XDP_DROP, Some(Outcome::Drop)),
    };
    if let Some(outcome) = outcome {
        record(outcome);
    }
    action
}

/// Increment the current CPU's counter. One map lookup per classified packet;
/// non-DNS traffic never reaches this path.
#[inline(always)]
pub(crate) fn record(outcome: Outcome) {
    let Some(stats) = XDP_STATS.get_ptr_mut(0) else {
        return;
    };
    // Safety: the per-CPU map value belongs to the current CPU, and XDP runs
    // with bottom halves disabled, so no other instance can write this slot.
    unsafe {
        match outcome {
            Outcome::Hit => (*stats).hit += 1,
            Outcome::StaleHit => {
                (*stats).hit += 1;
                (*stats).stale_hit += 1;
            }
            Outcome::NegativeHit => (*stats).negative_hit += 1,
            Outcome::StaleNegativeHit => {
                (*stats).negative_hit += 1;
                (*stats).stale_hit += 1;
            }
            Outcome::Miss => (*stats).miss += 1,
            Outcome::Expired => (*stats).expired += 1,
            Outcome::Drop => (*stats).drop += 1,
        }
    }
}

// ---------------------------------------------------------------------------
// Panic handler
// ---------------------------------------------------------------------------

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { core::hint::unreachable_unchecked() }
}
