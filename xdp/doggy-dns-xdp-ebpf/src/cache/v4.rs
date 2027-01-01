//! IPv4 cache stage: parse, look up, replay, and rewrite the reply headers.

use super::lookup::{Decision, lookup, resize_and_replay};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, EthHdr, IPPROTO_UDP, IPV4_SADDR_OFF, IpHdr, MAX_UDP_DNS_LEN,
    UDP_HDR_LEN, UdpHdr, read_u16_be, swap_mac, swap_u16, swap_u32, write_u16_be,
};

use crate::{Outcome, XDP_CONFIG};
use aya_ebpf::{bindings::xdp_action, programs::XdpContext};
use doggy_dns_xdp_abi::ipv4_header_checksum;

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

    // Source address for the kernel RRL bucket and the view lookup. The IPv4
    // header bound above already proves these four bytes; neither stage does
    // unproven packet-pointer arithmetic.
    let src_ptr = (data + ip_offset + IPV4_SADDR_OFF) as *const u8;

    // 4-8a. DNS gates, cache lookup and RRL. `Err` means the frame was already
    // rewritten and must be dropped rather than passed on.
    let replay = match lookup(ctx, config, 4, src_ptr, end, dns_offset, old_dns_len)? {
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

    // 8-9. Resize, replay the cached reply and rewrite the IPv4/UDP headers.
    let Some(done) = resize_and_replay(ctx, replay, dns_offset, old_dns_len)? else {
        return Ok((xdp_action::XDP_PASS, None));
    };
    finalize_headers_v4(ctx, ip_hdr_len, udp_offset, done.resp_len)?;
    Ok((xdp_action::XDP_TX, Some(done.outcome)))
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
    // The shared helper applies the one's-complement fold and the computed-zero
    // rule: a computed-zero checksum is written as 0xFFFF.
    write_u16_be(
        ip,
        10,
        ipv4_header_checksum(
            old_check,
            old_tot_len,
            new_tot_len,
            old_frag_off,
            new_frag_off,
        ),
    );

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
