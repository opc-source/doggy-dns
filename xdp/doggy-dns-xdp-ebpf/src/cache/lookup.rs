//! The DNS-level gates, cache lookup and RRL stage shared by both families.
//!
//! Everything from the DNS header onwards is family-independent: a cached reply
//! is DNS bytes, and the addresses and ports are rebuilt from the live query.
//! Only the L2/L3/L4 parse before this stage and the header rewrite after it
//! differ, so both cache programs call in here for the middle.
//!
//! `#[inline(always)]` throughout: as a real subprogram the compiler passes
//! `data_end` across the call and then truncates it, which the verifier rejects
//! as `pkt_end` arithmetic.

use super::rrl::{RrlStage, apply_rrl};
use crate::dns::{
    DNS_CLASS_IN, DNS_FLAG_QR, DNS_HDR_LEN, DNS_OPCODE_SHIFT, DNS_TYPE_AXFR, DNS_TYPE_IXFR,
    MIN_CACHED_LEN, parse_clean_opt, parse_dns_question, patch_replayed_opt, write_cached_reply,
};
use crate::protocol::{COPY_CHUNK, MAX_UDP_DNS_LEN, UDP_HDR_LEN, mapped_v4, read_u16_be};
use crate::{DNS_CACHE, Outcome, VIEW_KEY_SCRATCH, VIEW_V4, VIEW_V6};
use aya_ebpf::{
    helpers::bpf_ktime_get_ns, helpers::bpf_xdp_adjust_tail, maps::lpm_trie::Key,
    programs::XdpContext,
};
use aya_log_ebpf::warn;
use doggy_dns_xdp_abi::{
    CACHE_SHAPE_EDNS, CacheKey, CacheValue, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, OPT_RR_LEN,
    REFRESH_MODE_STALE, XdpRuntimeConfig, cache_flags_have_opt,
};

/// A cache hit the caller must resize the frame for and replay.
pub(crate) struct Replay {
    pub entry: &'static CacheValue,
    pub resp_len: usize,
    pub question_len: usize,
    pub query_flags: u16,
    pub negative: bool,
    pub stale: bool,
    /// Offset of the stored reply's trailing OPT from the DNS header, when the
    /// entry is EDNS-shaped. The replay patches its CLASS at this offset.
    pub opt_offset: Option<usize>,
    /// The live query's advertised UDP payload size, copied into that OPT.
    pub client_payload: u16,
}

/// What the shared stage decided about one query.
pub(crate) enum Decision {
    /// Not something the fast path answers; pass it on, counting `outcome`.
    Pass(Option<Outcome>),
    /// RRL dropped the hit.
    RrlDropped,
    /// RRL already rewrote the frame into an empty `TC=1` reply of this length.
    RrlTruncated(usize),
    /// A hit the caller must replay.
    Replay(Replay),
}

/// The view id an IPv4 source selects, or `None` when the per-CPU scratch table
/// answered nothing usable. The caller then passes the packet to userspace
/// instead of guessing `default`, so a hit can never cross views.
///
/// `src` must already be proven readable for four bytes.
#[inline(always)]
fn view_id_v4(src: *const u8) -> Option<u32> {
    let scratch = VIEW_KEY_SCRATCH.get_ptr_mut(0)?;
    // Safety: the per-CPU scratch belongs to the current CPU, XDP runs with
    // bottom halves disabled, and `src` is proven readable for four bytes by
    // the IPv4 stage before it calls here.
    Some(unsafe { trie_v4(scratch, *(src as *const [u8; 4])) })
}

/// The IPv6 counterpart, or `None` when no usable scratch entry exists. `src`
/// must already be proven readable for sixteen bytes. An IPv4-mapped IPv6
/// source (`::ffff:a.b.c.d`) is looked up as its IPv4 form, exactly as the
/// userspace catalog normalizes it.
#[inline(always)]
fn view_id_v6(src: *const u8) -> Option<u32> {
    let scratch = VIEW_KEY_SCRATCH.get_ptr_mut(0)?;
    let dst = scratch.cast::<u8>();
    // Safety: as in `view_id_v4`; `src` is proven readable for sixteen bytes
    // by the IPv6 stage.
    unsafe {
        // Wide moves at constant offsets, like `rrl.rs`: byte-wise copies would
        // cost sixteen load/store pairs per address instead of two.
        let lo = *(src as *const u64);
        let hi = *(src.add(8) as *const u64);
        *(dst.add(4) as *mut u64) = lo;
        *(dst.add(12) as *mut u64) = hi;
        // Safety: the two writes above cover all sixteen address bytes.
        match mapped_v4(&*(dst.add(4) as *const [u8; 16])) {
            Some(v4) => Some(trie_v4(scratch, v4)),
            None => {
                core::ptr::addr_of_mut!((*scratch).prefix_len).write(128);
                Some(VIEW_V6.get(&*scratch).copied().unwrap_or(0))
            }
        }
    }
}

/// Look one IPv4 address up in `VIEW_V4`, sharing the scratch-table key
/// construction between a plain IPv4 source and a mapped IPv6 one.
///
/// The key lives in the per-CPU scratch, never on the BPF stack: the cache
/// programs' 512-byte frame is already tight, so a `[u8; 16]` address plus a
/// `Key<[u8; 16]>` local would crowd out the parse and replay code (see
/// `rrl.rs`, which keeps its key off the stack for the same reason).
///
/// # Safety
/// `scratch` must be this CPU's `VIEW_KEY_SCRATCH` entry, and `addr`'s bytes
/// must have been proven readable by the family stage.
#[inline(always)]
unsafe fn trie_v4(scratch: *mut Key<[u8; 16]>, addr: [u8; 4]) -> u32 {
    unsafe {
        let dst = scratch.cast::<u8>();
        core::ptr::addr_of_mut!((*scratch).prefix_len).write(32);
        *(dst.add(4) as *mut [u8; 4]) = addr;
        VIEW_V4
            .get(&*(scratch.cast::<Key<[u8; 4]>>()))
            .copied()
            .unwrap_or(0)
    }
}

/// The view id this packet selects, or `None` when it cannot be resolved. An
/// empty catalog keys the default view without touching the LPM tries, so a
/// deployment without `[[views]]` pays nothing.
#[inline(always)]
fn view_id(config: &XdpRuntimeConfig, family: u8, src: *const u8) -> Option<u32> {
    if config.views_enabled == 0 {
        return Some(0);
    }
    if family == 6 {
        view_id_v6(src)
    } else {
        view_id_v4(src)
    }
}

/// Run the DNS gates, look the question up and charge the hit against RRL.
///
/// `src` points at the query's source address and `end` is the frame end
/// before any resize; `old_dns_len` is the message length the UDP header
/// claims. `Err` means the frame was already rewritten and must be dropped.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup(
    ctx: &XdpContext,
    config: &XdpRuntimeConfig,
    family: u8,
    src: *const u8,
    end: usize,
    dns_offset: usize,
    old_dns_len: usize,
) -> Result<Decision, ()> {
    let data = ctx.data();
    let data_end = ctx.data_end();

    // The UDP header's claimed DNS length is the boundary of the message the
    // fast path parses. A claim shorter than the header or a claim past the
    // frame is malformed, and the question/OPT fit check below rejects a claim
    // that omits part of the query. All of them go to userspace, which applies
    // the same policy. The upper bound is what lets the verifier accept the
    // variable addend in the containment check.
    if old_dns_len < DNS_HDR_LEN {
        return Ok(Decision::Pass(None));
    }
    if old_dns_len > MAX_UDP_DNS_LEN - UDP_HDR_LEN {
        return Ok(Decision::Pass(None));
    }

    // Query must have QR=0 and QDCOUNT=1.
    if data + dns_offset + DNS_HDR_LEN > data_end {
        return Ok(Decision::Pass(None));
    }
    let dns_ptr = (data + dns_offset) as *const u8;
    let flags = read_u16_be(dns_ptr, 2);
    if flags & DNS_FLAG_QR != 0 || read_u16_be(dns_ptr, 4) != 1 {
        return Ok(Decision::Pass(None));
    }

    // Only the standard QUERY opcode may be replayed: userspace answers NOTIFY,
    // UPDATE, STATUS and reserved opcodes with NOTIMP, and a hit must not
    // bypass that verdict.
    if (flags >> DNS_OPCODE_SHIFT) & 0x0F != 0 {
        return Ok(Decision::Pass(None));
    }

    // A QUERY carries no answer or authority records. A non-zero ANCOUNT or
    // NSCOUNT is either malformed (userspace FORMERRs) or a non-standard
    // query; both sides must bypass it so a kernel hit cannot answer a packet
    // userspace would not have cached.
    if read_u16_be(dns_ptr, 6) != 0 || read_u16_be(dns_ptr, 8) != 0 {
        return Ok(Decision::Pass(None));
    }

    // A plain query has no additional section; one clean OPT RR (version 0, no
    // options, DO=0) is cacheable too. TSIG, extra additionals, EDNS options,
    // DO=1 and non-zero versions stay on the userspace path, because their
    // replies are client- or version-specific. Userspace admits exactly the
    // same set.
    let arcount = read_u16_be(dns_ptr, 10);
    if arcount > 1 {
        return Ok(Decision::Pass(None));
    }

    let Some((name_hash, qtype, qclass, question_len)) = parse_dns_question(ctx, dns_offset) else {
        return Ok(Decision::Pass(None));
    };
    let question_end = DNS_HDR_LEN + question_len;
    if question_end > old_dns_len {
        return Ok(Decision::Pass(None));
    }
    let required_len = if arcount == 0 {
        question_end
    } else {
        question_end + OPT_RR_LEN
    };
    if required_len != old_dns_len {
        return Ok(Decision::Pass(None));
    }

    // Only IN data exists here: pass other classes to userspace so it can
    // answer REFUSED. A pinned map may hold a non-IN entry from an older
    // build, which this keeps out of the replay path. Zone transfers are
    // refused before the authority chain, so they must bypass too.
    if qclass != DNS_CLASS_IN || qtype == DNS_TYPE_IXFR || qtype == DNS_TYPE_AXFR {
        return Ok(Decision::Pass(None));
    }

    // The shape is part of the key: a plain reply has no OPT, so serving it to
    // an EDNS client would drop the OPT it asked for, and serving an EDNS reply
    // to a plain client would add an unrequested one. `client_payload` is the
    // live OPT's CLASS, patched into the replay's trailing OPT.
    let (shape, client_payload) = if arcount == 0 {
        (0u32, 0u16)
    } else {
        let opt_offset = dns_offset + DNS_HDR_LEN + question_len;
        let Some(payload) = parse_clean_opt(ctx, opt_offset) else {
            return Ok(Decision::Pass(None));
        };
        (CACHE_SHAPE_EDNS, payload)
    };

    // Checked after the self-bounded parsers: an earlier check lets LLVM prove
    // their internal packet bounds redundant and delete them, while the
    // verifier cannot replay that scalar inequality chain.
    if data + dns_offset + old_dns_len > data_end {
        return Ok(Decision::Pass(None));
    }

    // The view keys the cache, so it is selected only for a query the fast
    // path could answer: a packet headed for userspace pays no LPM lookup.
    // Both sides read the same catalog; an id the kernel cannot resolve sends
    // the packet to userspace instead of guessing `default`.
    let Some(view_id) = view_id(config, family, src) else {
        return Ok(Decision::Pass(None));
    };

    // `question_len` is part of the key. The name hash is only 64 bits and is
    // not collision-resistant, so an entry whose question length differs from
    // this query's must never be replayed for it; keeping the length in the key
    // makes that a miss instead of a wrong answer.
    let key = CacheKey {
        name_hash,
        qtype_class: ((qtype as u32) << 16) | (qclass as u32),
        question_len: question_len as u32,
        shape,
        view_id,
    };

    let Some(entry) = (unsafe { DNS_CACHE.get(&key) }) else {
        return Ok(Decision::Pass(Some(Outcome::Miss)));
    };

    let now = unsafe { bpf_ktime_get_ns() };
    let mut stale = false;
    if entry.expires_at <= now {
        if config.refresh_mode != REFRESH_MODE_STALE {
            return Ok(Decision::Pass(Some(Outcome::Expired)));
        }
        // Serve-stale refresh election: the first expired query inside each
        // lease goes to userspace to refresh, the rest keep replaying the
        // stale entry. The lease write is deliberately not atomic: concurrent
        // CPUs can each elect one leader, but the rate stays bounded by the
        // lease instead of the query rate.
        let now_secs = (now / 1_000_000_000) as u32;
        if now_secs >= entry.refresh_until_secs {
            // Only a query that actually wrote the lease claims leadership.
            // A failed second lookup passes the query instead, without
            // counting `expired` or taking the lease.
            let Some(slot) = DNS_CACHE.get_ptr_mut(&key) else {
                return Ok(Decision::Pass(None));
            };
            // Safety: the pointer belongs to this CPU's map lookup result and
            // stays valid for the duration of the program.
            unsafe {
                let slot = &mut *slot;
                // Userspace may have replaced the entry or another CPU may
                // have taken the lease since the first lookup. Do not stamp a
                // lease onto the refreshed entry or elect a second leader; let
                // userspace answer this rare race instead.
                if slot.expires_at != entry.expires_at || slot.refresh_until_secs > now_secs {
                    return Ok(Decision::Pass(None));
                }
                slot.refresh_until_secs = now_secs.saturating_add(config.refresh_lease_secs);
            }
            return Ok(Decision::Pass(Some(Outcome::Expired)));
        }
        // A refresh is already in flight: replay the stale entry until
        // userspace rewrites it (or the lease expires).
        stale = true;
    }

    let negative = entry.flags & FLAG_NEGATIVE != 0;
    let resp_len = entry.resp_len as usize;
    // A negative reply is replayed like a positive one: its header carries
    // AA/RA and its tail carries the SOA. The duplicate bound inside
    // `write_cached_reply` exists for the verifier and stays silent; this is
    // the diagnostic site for a poisoned entry.
    //
    // A hit means the entry was written for a question of exactly this wire
    // length, so a shorter reply can only come from a userspace bug. Copying it
    // would leave QDCOUNT=1 above a truncated question.
    if resp_len < MIN_CACHED_LEN
        || resp_len > MAX_RESPONSE_SIZE
        || resp_len < DNS_HDR_LEN + question_len
    {
        // The one cache-path log the contract keeps: a poisoned entry is a
        // durability signal worth surfacing. It runs before the rewrite path,
        // where the stack still has room for the log closure.
        //
        // Two arguments, not four: aya-log encodes each one as a bounds-checked
        // byte run worth roughly 140 instructions, and the length plus the name
        // hash are what identify the entry. The transaction id and the question
        // length add nothing a user cannot read off the entry.
        warn!(
            ctx,
            "poisoned cache entry len={} hash={:x}", resp_len as u64, name_hash
        );
        return Ok(Decision::Pass(None));
    }

    // The key already separates the shapes; this also keeps a collision from
    // serving an entry whose stored reply shape is the other one.
    let has_opt = cache_flags_have_opt(entry.flags);
    if has_opt != (shape != 0) {
        return Ok(Decision::Pass(None));
    }
    if has_opt
        && (resp_len < DNS_HDR_LEN + question_len + OPT_RR_LEN
            || resp_len > usize::from(client_payload))
    {
        // The client's advertised payload cannot hold the reply. Let userspace
        // answer (and truncate) instead of writing past its buffer.
        return Ok(Decision::Pass(None));
    }
    // The guard above proves the trailing OPT fits, so this subtraction cannot
    // underflow. Computing it here keeps the offset and its validity together
    // and leaves both family stages with a plain `Option` to act on.
    let opt_offset = if has_opt {
        Some(resp_len - OPT_RR_LEN)
    } else {
        None
    };

    // Charge the hit against the kernel RRL bucket its category names. The
    // shared stage handles drop/log_only/truncate; only the header rewrite
    // after it is family-specific.
    match apply_rrl(
        ctx,
        family,
        src,
        end,
        entry,
        dns_offset,
        old_dns_len,
        question_len,
        flags,
    )? {
        RrlStage::Fallback => return Ok(Decision::Pass(None)),
        RrlStage::Continue => {}
        RrlStage::Drop => return Ok(Decision::RrlDropped),
        RrlStage::Truncated(truncated_len) => {
            return Ok(Decision::RrlTruncated(truncated_len));
        }
    }

    Ok(Decision::Replay(Replay {
        entry,
        resp_len,
        question_len,
        query_flags: flags,
        negative,
        stale,
        opt_offset,
        client_payload,
    }))
}

/// The family-independent tail of a cache hit: resize the frame, replay the
/// stored reply, patch the echoed OPT and map the entry flags to an outcome.
/// Both L2/L3 stages call this inline so the verifier sees the same packet
/// ranges as before; only header finalization/checksum stays family-specific.
pub(crate) struct ReplayDone {
    pub(crate) resp_len: usize,
    pub(crate) outcome: Outcome,
}

#[inline(always)]
pub(crate) fn resize_and_replay(
    ctx: &XdpContext,
    replay: Replay,
    dns_offset: usize,
    old_dns_len: usize,
) -> Result<Option<ReplayDone>, ()> {
    let frame_dns_len = replay
        .resp_len
        .max(DNS_HDR_LEN + replay.question_len + COPY_CHUNK);
    let delta = frame_dns_len as i32 - old_dns_len as i32;
    if unsafe { bpf_xdp_adjust_tail(ctx.ctx, delta) } != 0 {
        return Ok(None);
    }

    // Past this point the frame has been resized, so every failure returns
    // `Err` and the packet is dropped instead of being passed on: the original
    // query no longer exists.
    let data = ctx.data();
    let end = ctx.data_end();
    let dns = data + dns_offset;

    write_cached_reply(
        dns,
        end,
        replay.entry,
        replay.resp_len,
        replay.question_len,
        replay.query_flags,
    )?;

    if dns + replay.resp_len > end {
        return Err(());
    }
    if let Some(opt_offset) = replay.opt_offset {
        patch_replayed_opt(dns, end, opt_offset, replay.client_payload)?;
    }

    // The copy loop writes whole COPY_CHUNK pieces, so the frame can hold up
    // to a chunk of bytes past the reply. Trim that padding so the transmitted
    // frame ends at the length its IP and UDP headers publish.
    let padding = frame_dns_len - replay.resp_len;
    if padding != 0 {
        if unsafe { bpf_xdp_adjust_tail(ctx.ctx, -(padding as i32)) } != 0 {
            return Err(());
        }
    }

    let outcome = match (replay.negative, replay.stale) {
        (true, true) => Outcome::StaleNegativeHit,
        (true, false) => Outcome::NegativeHit,
        (false, true) => Outcome::StaleHit,
        (false, false) => Outcome::Hit,
    };
    Ok(Some(ReplayDone {
        resp_len: replay.resp_len,
        outcome,
    }))
}
