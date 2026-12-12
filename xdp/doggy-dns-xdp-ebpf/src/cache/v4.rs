//! IPv4 cache stage: parse, look up, replay, and rewrite the reply headers.

use super::lookup::{Decision, lookup, view_id_v4};
use crate::dns::{DNS_HDR_LEN, patch_replayed_opt, write_cached_reply};
use crate::protocol::{
    COPY_CHUNK, ETH_HDR_LEN, ETH_P_IP, EthHdr, IPPROTO_UDP, IPV4_SADDR_OFF, IpHdr, MAX_UDP_DNS_LEN,
    UDP_HDR_LEN, UdpHdr, read_u16_be, swap_mac, swap_u16, swap_u32, write_u16_be,
};

use crate::{Outcome, XDP_CONFIG};
use aya_ebpf::{bindings::xdp_action, helpers::bpf_xdp_adjust_tail, programs::XdpContext};

pub(crate) fn run_v4(ctx: &XdpContext) -> Result<(u32, Option<Outcome>), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    // 1. Parse Ethernet header
    if data + ETH_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    if u16::from_be(eth.h_proto) != ETH_P_IP {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 2. Parse IPv4 header
    let ip_offset = ETH_HDR_LEN;
    if data + ip_offset + core::mem::size_of::<IpHdr>() > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let ip = unsafe { &*((data + ip_offset) as *const IpHdr) };
    if ip.protocol != IPPROTO_UDP {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let ip_hdr_len = (ip.ihl() as usize) * 4;
    if ip_hdr_len < 20 || data + ip_offset + ip_hdr_len > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // A fragmented datagram is not a DNS query we can answer: non-first
    // fragments carry no UDP header, and a first fragment must not be
    // answered with the MF/offset bits still set. Pass the whole thing.
    let frag_off = read_u16_be((data + ip_offset) as *const u8, 6);
    if frag_off & 0x3FFF != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 3. Parse UDP header
    let udp_offset = ip_offset + ip_hdr_len;
    if data + udp_offset + UDP_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp = unsafe { &*((data + udp_offset) as *const UdpHdr) };
    // The userspace server may listen on any port, so it is read from the
    // configuration map the loader fills in before attaching. A missing entry
    // means the program was loaded without its runtime configuration, so the
    // fast path silently degrades to pass-through.
    let Some(config) = XDP_CONFIG.get(0) else {
        return Ok((xdp_action::XDP_PASS, None));
    };
    if u16::from_be(udp.dest) != config.dns_port {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // Compose the length with `u16::from_be` semantics. The value never
    // reaches packet-pointer arithmetic any more (the pre-resize containment
    // check was removed below), so the verifier only needs it as an `i32`
    // for `bpf_xdp_adjust_tail`.
    let udp_len = read_u16_be((data + udp_offset) as *const u8, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // Current DNS message length, taken from the UDP length field. The packet
    // length cannot be derived from `data_end - data`: the verifier rejects any
    // arithmetic involving a PTR_TO_PACKET_END register.
    let old_dns_len = udp_len - UDP_HDR_LEN;
    let dns_offset = udp_offset + UDP_HDR_LEN;

    // Source address for the kernel RRL bucket. The IPv4 header bound above
    // already proves these four bytes; `lookup` never does unproven
    // packet-pointer arithmetic.
    let src_ptr = (data + ip_offset + IPV4_SADDR_OFF) as *const u8;

    // An empty view catalog keys the default view without touching the LPM
    // tries, so a deployment without `[[views]]` pays nothing here.
    let view_id = if config.views_enabled == 0 {
        0
    } else {
        view_id_v4(src_ptr)
    };

    // 4-8a. DNS gates, cache lookup and RRL. `Err` means the frame was already
    // rewritten and must be dropped rather than passed on.
    let replay = match lookup(
        ctx,
        config,
        4,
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
            finalize_headers_v4(ctx, ip_hdr_len, udp_offset, truncated_len)?;
            let data = ctx.data();
            let end = ctx.data_end();
            let dns = data + dns_offset;
            if dns + truncated_len > end {
                // Rare poisoned-frame path: drop silently. A log closure is the
                // largest thing this program can spill, and a path that must
                // never fire does not get one.
                return Err(());
            }
            return Ok((xdp_action::XDP_TX, Some(Outcome::RrlTruncated)));
        }
        Decision::Replay(replay) => replay,
    };

    // 8. Resize the frame to the new DNS message length.
    //
    // The query's claimed length is deliberately not compared against
    // `data_end`: this kernel's verifier drops the scalar bound on both
    // `be16` and register `|`, and LLVM spills the length before the range
    // check, so a pointer addition with it is rejected as unbounded.
    // `bpf_xdp_adjust_tail` refuses a resize that leaves the frame invalid,
    // and the check below proves the write range from the constant-bounded
    // response length instead. One `COPY_CHUNK` of headroom past the question
    // lets the tail copy use a constant-sized guard even for a short tail; the
    // extra bytes stay past the published DNS length, so they are only
    // Ethernet padding.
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

    // The inbound UDP length is untrusted and may overclaim the frame, in
    // which case adjust_tail shrinks it below resp_len. The tail guards cover
    // a reply with a tail, but a no-tail reply writes only the header, so the
    // whole resized frame must be proven before finalize_headers publishes its
    // lengths.
    if dns + replay.resp_len > end {
        return Err(());
    }
    if let Some(opt_offset) = replay.opt_offset {
        patch_replayed_opt(dns, end, opt_offset, replay.client_payload)?;
    }

    // 9. Swap headers for reply, fix lengths, and recompute checksums.
    finalize_headers_v4(ctx, ip_hdr_len, udp_offset, replay.resp_len)?;

    let outcome = match (replay.negative, replay.stale) {
        (true, true) => Outcome::StaleNegativeHit,
        (true, false) => Outcome::NegativeHit,
        (false, true) => Outcome::StaleHit,
        (false, false) => Outcome::Hit,
    };

    Ok((xdp_action::XDP_TX, Some(outcome)))
}

// ---------------------------------------------------------------------------
// Header swap + length fixups + checksum recalculation
// ---------------------------------------------------------------------------

#[inline(always)]
pub(crate) fn finalize_headers_v4(
    ctx: &XdpContext,
    ip_hdr_len: usize,
    udp_offset: usize,
    new_dns_len: usize,
) -> Result<(), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    // Ethernet: swap source and destination MAC addresses. Every access below
    // has a constant offset, so this single check covers all of them.
    if data + ETH_HDR_LEN > end {
        return Err(());
    }
    let eth = data as *mut u8;
    swap_mac(eth);

    // IPv4: swap addresses, set DF, fix the total length and update the header
    // checksum. The checksum is updated incrementally (RFC 1624) rather than
    // recomputed over the whole header: a header walk needs a variable offset,
    // and the verifier only accepts variable offsets that are re-checked
    // against data_end on every iteration.
    if data + ETH_HDR_LEN + core::mem::size_of::<IpHdr>() > end {
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *mut u8;
    let old_tot_len = read_u16_be(ip, 2);
    let old_frag_off = read_u16_be(ip, 6);
    let old_check = read_u16_be(ip, 10);

    // Swapping the two addresses leaves the one's complement sum unchanged.
    swap_u32(ip, 12, 16);

    let new_tot_len = (ip_hdr_len + UDP_HDR_LEN + new_dns_len) as u16;
    let new_frag_off = old_frag_off | 0x4000; // Don't Fragment
    write_u16_be(ip, 2, new_tot_len);
    write_u16_be(ip, 6, new_frag_off);

    // HC' = ~(~HC + ~m + m') over the two words that changed (RFC 1624 §3).
    let mut sum = (!old_check) as u32
        + (!old_tot_len) as u32
        + new_tot_len as u32
        + (!old_frag_off) as u32
        + new_frag_off as u32;
    // Five addends of at most 16 bits each, so two folds are enough.
    sum = (sum & 0xFFFF) + (sum >> 16);
    sum = (sum & 0xFFFF) + (sum >> 16);
    write_u16_be(ip, 10, !(sum as u16));

    // UDP: swap ports, fix the datagram length, zero the checksum (optional
    // for IPv4, see RFC 768).
    if data + udp_offset + UDP_HDR_LEN > end {
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    swap_u16(udp, 0, 2);
    write_u16_be(udp, 4, (UDP_HDR_LEN + new_dns_len) as u16);
    write_u16_be(udp, 6, 0);

    Ok(())
}
