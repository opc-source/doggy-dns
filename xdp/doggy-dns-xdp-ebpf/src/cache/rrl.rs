//! The RRL stage shared by the IPv4 and IPv6 cache programs.
//!
//! Only the source address width and the header rewrite after this stage are
//! family-specific. Everything here is `#[inline(always)]`: a real subprogram
//! loses the packet range the verifier needs (see `dns.rs`).

use crate::dns::prepare_truncated_reply;
use crate::rrl::{self, Verdict};
use crate::{Outcome, record};
use aya_ebpf::programs::XdpContext;
use doggy_dns_xdp_abi::{CacheValue, cache_flags_have_opt, rrl_category_from_cache_flags};

/// What the caller should do after the RRL stage.
pub(crate) enum RrlStage {
    Fallback,
    /// The hit may be replayed (possibly counted as `log_only`).
    Continue,
    /// Drop the packet and count it as `rrl_dropped`.
    Drop,
    /// The frame already holds an empty `TC=1` reply of this length.
    Truncated(usize),
}

/// Charge one cache hit and, when elected by `slip`, rewrite the frame to an
/// empty `TC=1` reply. Returns `Err` only after the frame was resized, where
/// the caller must drop instead of passing the rewritten query on.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_rrl(
    ctx: &XdpContext,
    family: u8,
    src: *const u8,
    end: usize,
    entry: &CacheValue,
    dns_offset: usize,
    old_dns_len: usize,
    question_len: usize,
    query_flags: u16,
    now: u64,
) -> Result<RrlStage, ()> {
    let category = rrl_category_from_cache_flags(entry.flags);
    match rrl::charge(family, src, end, category, entry.resp_len as u16, Some(now)) {
        Verdict::Fallback => Ok(RrlStage::Fallback),
        Verdict::Pass => Ok(RrlStage::Continue),
        Verdict::Logged => {
            record(Outcome::RrlLogged);
            Ok(RrlStage::Continue)
        }
        Verdict::Drop => Ok(RrlStage::Drop),
        Verdict::Truncate => {
            let Some(truncated_len) = prepare_truncated_reply(
                ctx,
                dns_offset,
                old_dns_len,
                question_len,
                entry,
                query_flags,
                cache_flags_have_opt(entry.flags),
            )?
            else {
                return Ok(RrlStage::Drop);
            };
            Ok(RrlStage::Truncated(truncated_len))
        }
    }
}
