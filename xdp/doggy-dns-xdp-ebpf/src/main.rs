#![no_std]
#![no_main]

mod acl;
mod cache;
mod dns;
mod protocol;
mod rrl;

use aya_ebpf::maps::lpm_trie::Key;
use aya_ebpf::{
    bindings::xdp_action,
    macros::{map, xdp},
    maps::{Array, LpmTrie, LruHashMap, LruPerCpuHashMap, PerCpuArray, ProgramArray},
    programs::XdpContext,
};
use doggy_dns_xdp_abi::{
    ACL_TRIE_MAX_ENTRIES, AclRuntimeConfig, CacheKey, CacheValue, RRL_BUCKET_MAX_ENTRIES,
    RrlBucket, RrlKey, RrlRuntimeConfig, VIEW_TRIE_MAX_ENTRIES, XdpRuntimeConfig, XdpStats,
};

#[map]
static DNS_CACHE: LruHashMap<CacheKey, CacheValue> = LruHashMap::with_max_entries(65536, 0);

/// Single-entry map holding the settings the userspace loader supplies.
#[map]
static XDP_CONFIG: Array<XdpRuntimeConfig> = Array::with_max_entries(1, 0);

/// Per-CPU counters classified at the single exit point of the program.
#[map]
static XDP_STATS: PerCpuArray<XdpStats> = PerCpuArray::with_max_entries(1, 0);

/// Outcome code handed from the IPv6 cache stage to its checksum stage, so a
/// replay is counted as a hit only after the checksum stage transmits it.
#[map]
static XDP_PENDING: PerCpuArray<u32> = PerCpuArray::with_max_entries(1, 0);

/// Kernel ACL switch and default action.
#[map]
static ACL_CONFIG: Array<AclRuntimeConfig> = Array::with_max_entries(1, 0);

#[map]
static ACL_ALLOW_V4: LpmTrie<[u8; 4], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_DENY_V4: LpmTrie<[u8; 4], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_ALLOW_V6: LpmTrie<[u8; 16], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_DENY_V6: LpmTrie<[u8; 16], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

/// Kernel RRL switch and policy. Rates are milli-tokens already divided by the
/// CPU count; the bucket table is per-CPU so no lock is needed.
#[map]
static RRL_CONFIG: Array<RrlRuntimeConfig> = Array::with_max_entries(1, 0);

#[map]
static RRL_BUCKETS: LruPerCpuHashMap<RrlKey, RrlBucket> =
    LruPerCpuHashMap::with_max_entries(RRL_BUCKET_MAX_ENTRIES, 0);

/// Per-CPU scratch for the key and the new-bucket value, kept off the BPF
/// stack so the cache programs' frames stay small.
#[map]
static RRL_KEY_SCRATCH: PerCpuArray<RrlKey> = PerCpuArray::with_max_entries(1, 0);

#[map]
static RRL_BUCKET_SCRATCH: PerCpuArray<RrlBucket> = PerCpuArray::with_max_entries(1, 0);

#[map]
static RRL_EXEMPT_V4: LpmTrie<[u8; 4], u8> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static RRL_EXEMPT_V6: LpmTrie<[u8; 16], u8> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

/// Client-region view tables: source prefix -> view id. The cache key carries
/// the view id, so a reply cached for one view is never replayed for another.
/// The userspace loader seeds both before attach; an absent key is the default
/// view (`0`).
#[map]
static VIEW_V4: LpmTrie<[u8; 4], u32> = LpmTrie::with_max_entries(VIEW_TRIE_MAX_ENTRIES, 0);

#[map]
static VIEW_V6: LpmTrie<[u8; 16], u32> = LpmTrie::with_max_entries(VIEW_TRIE_MAX_ENTRIES, 0);

/// Per-CPU scratch for the view lookup's LPM key. Kept off the BPF stack for
/// the same reason as `RRL_KEY_SCRATCH`: the cache programs run with a tight
/// stack budget, and a 16-byte address plus a 20-byte `Key<[u8; 16]>` local
/// would leave too little headroom for the parse and replay frames.
#[map]
static VIEW_KEY_SCRATCH: PerCpuArray<Key<[u8; 16]>> = PerCpuArray::with_max_entries(1, 0);

/// Tail-call targets; indexes [`doggy_dns_xdp_abi::PROG_INDEX_CACHE`],
/// [`doggy_dns_xdp_abi::PROG_INDEX_CACHE_V6`] and
/// [`doggy_dns_xdp_abi::PROG_INDEX_CACHE_V6_FINISH`].
#[map]
static PROGS: ProgramArray = ProgramArray::with_max_entries(3, 0);

/// Why a packet fetched or matched nothing in the cache.
pub(crate) enum Outcome {
    Hit,
    StaleHit,
    NegativeHit,
    StaleNegativeHit,
    Miss,
    Expired,
    Drop,
    AclRefused,
    AclDropped,
    RrlDropped,
    RrlTruncated,
    RrlLogged,
}

#[xdp]
pub fn dns_xdp_acl(ctx: XdpContext) -> u32 {
    let (action, outcome) = match acl::run(&ctx) {
        Ok(result) => result,
        Err(()) => (xdp_action::XDP_DROP, Some(Outcome::Drop)),
    };
    if let Some(outcome) = outcome {
        record(outcome);
    }
    action
}

#[xdp]
pub fn dns_xdp(ctx: XdpContext) -> u32 {
    let (action, outcome) = match cache::run_v4(&ctx) {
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

#[xdp]
pub fn dns_xdp_v6(ctx: XdpContext) -> u32 {
    let (action, outcome) = match cache::run_v6(&ctx) {
        Ok(result) => result,
        // Same contract as `dns_xdp`: resized frames are answered or dropped.
        Err(()) => (xdp_action::XDP_DROP, Some(Outcome::Drop)),
    };
    if let Some(outcome) = outcome {
        record(outcome);
    }
    action
}

/// Finishes a replayed IPv6 reply: computes the mandatory UDP checksum and
/// transmits. Reached only through the cache program's tail call.
#[xdp]
pub fn dns_xdp_v6_finish(ctx: XdpContext) -> u32 {
    match cache::finish_v6(&ctx) {
        Ok(action) => {
            record_pending();
            action
        }
        Err(()) => {
            record(Outcome::Drop);
            xdp_action::XDP_DROP
        }
    }
}

// Codes start at 1: 0 is the map's zeroed default, so a lost write cannot
// fabricate a hit.
const PENDING_HIT: u32 = 1;
const PENDING_NEGATIVE_HIT: u32 = 2;
const PENDING_STALE_HIT: u32 = 3;
const PENDING_STALE_NEGATIVE_HIT: u32 = 4;
const PENDING_RRL_TRUNCATED: u32 = 5;
const PENDING_ACL_REFUSED: u32 = 6;

/// Hand the replay's classification to the checksum stage. The stage that
/// rewrote the frame runs before the checksum stage can still fail, so counting
/// the outcome here would make a dropped frame look answered.
#[inline(always)]
pub(crate) fn set_pending(outcome: Outcome) {
    let code = match outcome {
        Outcome::Hit => PENDING_HIT,
        Outcome::NegativeHit => PENDING_NEGATIVE_HIT,
        Outcome::StaleHit => PENDING_STALE_HIT,
        Outcome::StaleNegativeHit => PENDING_STALE_NEGATIVE_HIT,
        Outcome::RrlTruncated => PENDING_RRL_TRUNCATED,
        Outcome::AclRefused => PENDING_ACL_REFUSED,
        _ => return,
    };
    if let Some(slot) = XDP_PENDING.get_ptr_mut(0) {
        // Safety: the per-CPU value belongs to the current CPU, and XDP runs
        // with bottom halves disabled.
        unsafe { *slot = code };
    }
}

/// Count the outcome stored by [`set_pending`] once the checksum stage has
/// successfully transmitted the reply.
#[inline(always)]
pub(crate) fn record_pending() {
    let Some(slot) = XDP_PENDING.get_ptr_mut(0) else {
        return;
    };
    // Safety: as in `record`; the value is read on the same CPU that wrote it.
    let outcome = match unsafe { *slot } {
        PENDING_HIT => Outcome::Hit,
        PENDING_NEGATIVE_HIT => Outcome::NegativeHit,
        PENDING_STALE_HIT => Outcome::StaleHit,
        PENDING_STALE_NEGATIVE_HIT => Outcome::StaleNegativeHit,
        PENDING_RRL_TRUNCATED => Outcome::RrlTruncated,
        PENDING_ACL_REFUSED => Outcome::AclRefused,
        _ => return,
    };
    record(outcome);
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
            Outcome::AclRefused => (*stats).acl_refused += 1,
            Outcome::AclDropped => (*stats).acl_dropped += 1,
            Outcome::RrlDropped => (*stats).rrl_dropped += 1,
            Outcome::RrlTruncated => (*stats).rrl_truncated += 1,
            Outcome::RrlLogged => (*stats).rrl_logged += 1,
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
