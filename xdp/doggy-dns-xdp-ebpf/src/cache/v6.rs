//! IPv6 cache stage and its checksum tail-call target.

use super::lookup::{Decision, lookup, view_id_v6};
use crate::dns::{DNS_HDR_LEN, patch_replayed_opt, write_cached_reply};
use crate::protocol::{
    COPY_CHUNK, ETH_HDR_LEN, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_DADDR_OFF, IPV6_HDR_LEN,
    IPV6_PAYLOAD_LEN_OFF, IPV6_SADDR_OFF, Ipv6Hdr, MAX_UDP_DNS_LEN, UDP_HDR_LEN, UdpHdr,
    read_u16_be, swap_addr16, swap_mac, swap_u16, write_u16_be,
};

use crate::{Outcome, PROGS, XDP_CONFIG};
use aya_ebpf::{bindings::xdp_action, helpers::bpf_xdp_adjust_tail, programs::XdpContext};
use doggy_dns_xdp_abi::{PROG_INDEX_CACHE_V6_FINISH, fold16};

/// IPv6 cache stage: the tail-call target selected for IPv6 traffic.
///
/// Lookup, TTL/lease handling, replay and the post-resize failure contract
/// mirror the IPv4 stage; only the L2/L3 parse and the header rewrite differ.
/// The two families share one cache map because a cached reply is DNS bytes:
/// the addresses and ports are rebuilt from the live query.
pub(crate) fn run_v6(ctx: &XdpContext) -> Result<(u32, Option<Outcome>), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    // 1. Parse Ethernet header
    if data + ETH_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    if u16::from_be(eth.h_proto) != ETH_P_IPV6 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 2. Parse IPv6 header. Extension headers and fragments carry a next
    // header other than UDP and reach userspace, which applies the same policy.
    let ip_offset = ETH_HDR_LEN;
    if data + ip_offset + IPV6_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let ip6 = unsafe { &*((data + ip_offset) as *const Ipv6Hdr) };
    if ip6.next_header != IPPROTO_UDP {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 3. Parse UDP header
    let udp_offset = ip_offset + IPV6_HDR_LEN;
    if data + udp_offset + UDP_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp = unsafe { &*((data + udp_offset) as *const UdpHdr) };
    let Some(config) = XDP_CONFIG.get(0) else {
        return Ok((xdp_action::XDP_PASS, None));
    };
    if u16::from_be(udp.dest) != config.dns_port {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp_len = read_u16_be((data + udp_offset) as *const u8, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let old_dns_len = udp_len - UDP_HDR_LEN;
    let dns_offset = udp_offset + UDP_HDR_LEN;

    // Source address for the kernel RRL bucket. The IPv6 header bound above
    // already proves these sixteen bytes.
    let src_ptr = (data + ip_offset + IPV6_SADDR_OFF) as *const u8;

    // An empty view catalog keys the default view without touching the LPM
    // tries, so a deployment without `[[views]]` pays nothing here.
    let view_id = if config.views_enabled == 0 {
        0
    } else {
        view_id_v6(src_ptr)
    };

    // 4-8a. DNS gates, cache lookup and RRL. `Err` means the frame was already
    // rewritten and must be dropped rather than passed on.
    let replay = match lookup(
        ctx,
        config,
        6,
        src_ptr,
        end,
        dns_offset,
        old_dns_len,
        view_id,
    )? {
        Decision::Pass(outcome) => return Ok((xdp_action::XDP_PASS, outcome)),
        Decision::RrlDropped => {
            return Ok((xdp_action::XDP_DROP, Some(Outcome::RrlDropped)));
        }
        Decision::RrlTruncated(truncated_len) => {
            // Finalize first: its constant header checks keep the packet range
            // provable before the variable-length containment check below.
            finalize_headers_v6(ctx, udp_offset, truncated_len)?;
            let data = ctx.data();
            let end = ctx.data_end();
            let dns = data + dns_offset;
            if dns + truncated_len > end {
                // Rare poisoned-frame path: drop silently. A log closure is the
                // largest thing this program can spill, and a path that must
                // never fire does not get one.
                return Err(());
            }
            crate::set_pending(Outcome::RrlTruncated);
            unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE_V6_FINISH) };
            return Ok((xdp_action::XDP_DROP, Some(Outcome::Drop)));
        }
        Decision::Replay(replay) => replay,
    };

    // 8. Resize the frame to the new DNS message length, with one `COPY_CHUNK`
    // of headroom past the question so the tail copy keeps its constant-sized
    // guard even for a short tail; the extra bytes stay past the published DNS
    // length and are only Ethernet padding.
    let frame_dns_len = replay
        .resp_len
        .max(DNS_HDR_LEN + replay.question_len + COPY_CHUNK);
    let delta = frame_dns_len as i32 - old_dns_len as i32;
    if unsafe { bpf_xdp_adjust_tail(ctx.ctx, delta) } != 0 {
        return Ok((xdp_action::XDP_PASS, None));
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

    // Publish no lengths until the whole rewritten message is in the frame:
    // a query whose claimed length overclaimed the frame resizes shorter than
    // `resp_len`, and a no-tail reply would otherwise expose a length past
    // the data.
    if dns + replay.resp_len > end {
        return Err(());
    }
    if let Some(opt_offset) = replay.opt_offset {
        patch_replayed_opt(dns, end, opt_offset, replay.client_payload)?;
    }

    // 9. Swap headers and fix lengths, then hand the frame to the checksum
    // stage. Its payload loop needs its own verifier budget: the replay loop
    // and a checksum loop in one program exceed the 1M processed-instruction
    // limit even with a folded accumulator.
    finalize_headers_v6(ctx, udp_offset, replay.resp_len)?;

    let outcome = match (replay.negative, replay.stale) {
        (true, true) => Outcome::StaleNegativeHit,
        (true, false) => Outcome::NegativeHit,
        (false, true) => Outcome::StaleHit,
        (false, false) => Outcome::Hit,
    };
    // The checksum stage records this after it transmits. A successful tail
    // call never returns; a failed one leaves a rewritten frame without a
    // checksum, so it is dropped and counted as such.
    crate::set_pending(outcome);
    unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE_V6_FINISH) };
    Ok((xdp_action::XDP_DROP, Some(Outcome::Drop)))
}

/// Swap the IPv6 addresses and fix the payload/UDP lengths. The UDP checksum
/// is left to [`finish_v6`], which runs as a separate tail-call program.
#[inline(always)]
pub(crate) fn finalize_headers_v6(
    ctx: &XdpContext,
    udp_offset: usize,
    new_dns_len: usize,
) -> Result<(), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    if data + ETH_HDR_LEN > end {
        return Err(());
    }
    let eth = data as *mut u8;
    swap_mac(eth);

    if data + ETH_HDR_LEN + IPV6_HDR_LEN > end {
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *mut u8;
    swap_addr16(ip, IPV6_SADDR_OFF, IPV6_DADDR_OFF);

    let udp_len = (UDP_HDR_LEN + new_dns_len) as u16;
    write_u16_be(ip, IPV6_PAYLOAD_LEN_OFF, udp_len);

    if data + udp_offset + UDP_HDR_LEN > end {
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    swap_u16(udp, 0, 2);
    write_u16_be(udp, 4, udp_len);
    // The finish stage overwrites this; zero it so the frame never carries the
    // query's stale checksum in between.
    write_u16_be(udp, 6, 0);

    Ok(())
}

/// Compute the replayed reply's UDP checksum and transmit it.
///
/// This runs as its own tail-call program so the payload loop below has a
/// fresh verifier budget. The cache stage has already swapped the addresses
/// and ports and written the lengths, so only the headers are re-read here.
/// The ACL stage tail-calls in here too, to checksum a `REFUSED` reply.
pub(crate) fn finish_v6(ctx: &XdpContext) -> Result<u32, ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    let udp_offset = ETH_HDR_LEN + IPV6_HDR_LEN;
    if data + udp_offset + UDP_HDR_LEN > end {
        return Err(());
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    if u16::from_be(eth.h_proto) != ETH_P_IPV6 {
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *const u8;
    let ip6 = unsafe { &*(ip as *const Ipv6Hdr) };
    if ip6.next_header != IPPROTO_UDP {
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    let udp_len = read_u16_be(udp, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Err(());
    }
    let payload_len = udp_len - UDP_HDR_LEN;

    // Pseudo-header (addresses, upper-layer length, next header), UDP header
    // with a zero checksum slot, then the payload's one's-complement sum.
    let mut sum = address_sum(ip, IPV6_SADDR_OFF) + address_sum(ip, IPV6_DADDR_OFF);
    sum += udp_len as u32 + IPPROTO_UDP as u32;
    sum += read_u16_be(udp, 0) as u32 + read_u16_be(udp, 2) as u32 + udp_len as u32;
    sum += payload_sum(data + udp_offset + UDP_HDR_LEN, end, payload_len)?;
    write_u16_be(udp, 6, fold16(sum));

    Ok(xdp_action::XDP_TX)
}

/// One's-complement sum of the eight 16-bit words in a 16-byte address.
///
/// Unrolled: a loop with a variable packet offset makes the verifier re-prove
/// the header range on every iteration.
#[inline(always)]
fn address_sum(ptr: *const u8, offset: usize) -> u32 {
    read_u16_be(ptr, offset) as u32
        + read_u16_be(ptr, offset + 2) as u32
        + read_u16_be(ptr, offset + 4) as u32
        + read_u16_be(ptr, offset + 6) as u32
        + read_u16_be(ptr, offset + 8) as u32
        + read_u16_be(ptr, offset + 10) as u32
        + read_u16_be(ptr, offset + 12) as u32
        + read_u16_be(ptr, offset + 14) as u32
}

/// One's-complement sum of the reply payload, in `COPY_CHUNK`-sized pieces.
///
/// Each chunk proves its own range: the same shape the copy loop uses, because
/// the verifier derives a packet range from a constant-sized check and none
/// from a variable-length one.
#[inline(always)]
fn payload_sum(dns: usize, end: usize, len: usize) -> Result<u32, ()> {
    // Verifier bound only. The caller already checked the UDP length against
    // `MAX_UDP_DNS_LEN`, so `len` is at most that minus the UDP header. It is
    // not `MAX_RESPONSE_SIZE`: the ACL stage tail-calls in here to checksum a
    // `REFUSED` reply, whose payload is the query's own and can be longer than
    // any cached reply.
    if len > MAX_UDP_DNS_LEN {
        return Err(());
    }

    let mut sum = 0u32;
    let mut i = 0usize;
    while i + COPY_CHUNK <= len {
        if dns + i + COPY_CHUNK > end {
            return Err(());
        }
        // Safety: the check above proves sixteen readable bytes, which is both
        // halves of the chunk.
        let first = unsafe { *((dns + i) as *const u64) };
        let second = unsafe { *((dns + i + 8) as *const u64) };
        sum = add_u64(sum, first.swap_bytes());
        sum = add_u64(sum, second.swap_bytes());
        // Fold every iteration: an ever-growing accumulator multiplies the
        // verifier's per-iteration state space until the 1M budget is gone.
        sum = (sum & 0xFFFF) + (sum >> 16);
        i += COPY_CHUNK;
    }
    // 0..15 remaining bytes, paired as network-order words; an odd final byte
    // is the high half of a zero-padded word.
    while i < len {
        if dns + i + 1 > end {
            return Err(());
        }
        let hi = (unsafe { *((dns + i) as *const u8) }) as u32;
        let lo = if i + 1 < len {
            if dns + i + 2 > end {
                return Err(());
            }
            (unsafe { *((dns + i + 1) as *const u8) }) as u32
        } else {
            0
        };
        sum += (hi << 8) | lo;
        sum = (sum & 0xFFFF) + (sum >> 16);
        i += 2;
    }
    Ok(sum)
}

/// Add four 16-bit network-order words to a one's-complement sum. `swapped`
/// is a little-endian load of packet bytes with `swap_bytes` applied, so the
/// first wire word sits in its top half.
#[inline(always)]
fn add_u64(sum: u32, swapped: u64) -> u32 {
    sum + (swapped & 0xFFFF) as u32
        + ((swapped >> 16) & 0xFFFF) as u32
        + ((swapped >> 32) & 0xFFFF) as u32
        + (swapped >> 48) as u32
}
