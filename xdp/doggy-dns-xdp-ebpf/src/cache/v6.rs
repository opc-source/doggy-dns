//! IPv6 cache stage and its checksum tail-call target.

use crate::dns::{
    DNS_CLASS_IN, DNS_HDR_LEN, MIN_CACHED_LEN, parse_dns_question, write_cached_reply,
};
use crate::protocol::{
    COPY_CHUNK, ETH_HDR_LEN, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_DADDR_OFF, IPV6_HDR_LEN,
    IPV6_PAYLOAD_LEN_OFF, IPV6_SADDR_OFF, Ipv6Hdr, MAX_UDP_DNS_LEN, UDP_HDR_LEN, UdpHdr,
    read_u16_be, swap_addr16, swap_mac, swap_u16, write_u16_be,
};
use crate::{DNS_CACHE, Outcome, PROGS, XDP_CONFIG};
use aya_ebpf::{
    bindings::xdp_action, helpers::bpf_ktime_get_ns, helpers::bpf_xdp_adjust_tail,
    programs::XdpContext,
};
use aya_log_ebpf::{error, warn};
use doggy_dns_xdp_abi::{
    CacheKey, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, PROG_INDEX_CACHE_V6_FINISH, REFRESH_MODE_STALE,
    fold16,
};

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
        warn!(ctx, "XDP_CONFIG entry 0 missing, passing packet");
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

    // 4. Parse DNS header
    let dns_offset = udp_offset + UDP_HDR_LEN;
    if data + dns_offset + DNS_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let dns_ptr = (data + dns_offset) as *const u8;

    let flags = read_u16_be(dns_ptr, 2);
    if flags & 0x8000 != 0 || read_u16_be(dns_ptr, 4) != 1 {
        return Ok((xdp_action::XDP_PASS, None));
    }
    if (flags >> 11) & 0x0F != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }
    if read_u16_be(dns_ptr, 10) != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 5. Extract QNAME and compute hash
    let (name_hash, qtype, qclass, question_len) = match parse_dns_question(ctx, dns_offset) {
        Some(v) => v,
        None => return Ok((xdp_action::XDP_PASS, None)),
    };
    if qclass != DNS_CLASS_IN {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let key = CacheKey {
        name_hash,
        qtype_class: ((qtype as u32) << 16) | (qclass as u32),
        _pad: 0,
    };

    // 6. Cache lookup
    let entry = match unsafe { DNS_CACHE.get(&key) } {
        Some(entry) => entry,
        None => return Ok((xdp_action::XDP_PASS, Some(Outcome::Miss))),
    };

    // 7. TTL check
    let now = unsafe { bpf_ktime_get_ns() };
    let mut stale = false;
    if entry.expires_at <= now {
        if config.refresh_mode != REFRESH_MODE_STALE {
            return Ok((xdp_action::XDP_PASS, Some(Outcome::Expired)));
        }
        let now_secs = (now / 1_000_000_000) as u32;
        if now_secs >= entry.refresh_until_secs {
            if let Some(entry) = DNS_CACHE.get_ptr_mut(&key) {
                // Safety: the pointer belongs to this CPU's map lookup result
                // and stays valid for the duration of the program.
                unsafe {
                    (*entry).refresh_until_secs =
                        now_secs.saturating_add(config.refresh_lease_secs);
                }
            }
            return Ok((xdp_action::XDP_PASS, Some(Outcome::Expired)));
        }
        stale = true;
    }

    let txid = read_u16_be(dns_ptr, 0);
    let negative = entry.flags & FLAG_NEGATIVE != 0;
    let resp_len = entry.resp_len as usize;
    if resp_len < MIN_CACHED_LEN
        || resp_len > MAX_RESPONSE_SIZE
        || resp_len < DNS_HDR_LEN + question_len
    {
        warn!(
            ctx,
            "cached response length out of range: {} for question length {} (txid {:x}, hash {:x})",
            resp_len as u64,
            question_len as u64,
            txid as u64,
            name_hash
        );
        return Ok((xdp_action::XDP_PASS, None));
    }
    let new_dns_len = resp_len;
    let query_flags = flags;

    // 8. Resize the frame to the new DNS message length.
    let delta = new_dns_len as i32 - old_dns_len as i32;
    if unsafe { bpf_xdp_adjust_tail(ctx.ctx, delta) } != 0 {
        warn!(
            ctx,
            "bpf_xdp_adjust_tail failed (old {}, new {}, txid {:x}, hash {:x}), passing packet",
            old_dns_len as u64,
            new_dns_len as u64,
            txid as u64,
            name_hash,
        );
        return Ok((xdp_action::XDP_PASS, None));
    }

    // Past this point the frame has been resized, so every failure returns
    // `Err` and the packet is dropped instead of being passed on.
    let data = ctx.data();
    let end = ctx.data_end();
    let dns = data + dns_offset;

    write_cached_reply(ctx, dns, end, entry, resp_len, question_len, query_flags)?;

    // Publish no lengths until the whole rewritten message is in the frame:
    // a query whose claimed length overclaimed the frame resizes shorter than
    // `new_dns_len`, and a no-tail reply would otherwise expose a length past
    // the data.
    if dns + new_dns_len > end {
        error!(
            ctx,
            "frame too small after resize (need {} bytes at offset {}, txid {:x}, hash {:x}, qtype {})",
            new_dns_len as u64,
            dns_offset as u64,
            txid as u64,
            name_hash,
            qtype as u64
        );
        return Err(());
    }

    // 9. Swap headers and fix lengths, then hand the frame to the checksum
    // stage. Its payload loop needs its own verifier budget: the replay loop
    // and a checksum loop in one program exceed the 1M processed-instruction
    // limit even with a folded accumulator.
    finalize_headers_v6(ctx, udp_offset, new_dns_len, txid)?;

    let outcome = match (negative, stale) {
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
fn finalize_headers_v6(
    ctx: &XdpContext,
    udp_offset: usize,
    new_dns_len: usize,
    txid: u16,
) -> Result<(), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    if data + ETH_HDR_LEN > end {
        error!(
            ctx,
            "ethernet header missing after resize (txid {:x})", txid as u64
        );
        return Err(());
    }
    let eth = data as *mut u8;
    swap_mac(eth);

    if data + ETH_HDR_LEN + IPV6_HDR_LEN > end {
        error!(
            ctx,
            "ipv6 header missing after resize (txid {:x})", txid as u64
        );
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *mut u8;
    swap_addr16(ip, IPV6_SADDR_OFF, IPV6_DADDR_OFF);

    let udp_len = (UDP_HDR_LEN + new_dns_len) as u16;
    write_u16_be(ip, IPV6_PAYLOAD_LEN_OFF, udp_len);

    if data + udp_offset + UDP_HDR_LEN > end {
        error!(
            ctx,
            "udp header missing after resize (txid {:x})", txid as u64
        );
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
pub(crate) fn finish_v6(ctx: &XdpContext) -> Result<u32, ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    let udp_offset = ETH_HDR_LEN + IPV6_HDR_LEN;
    if data + udp_offset + UDP_HDR_LEN > end {
        error!(
            ctx,
            "replayed frame too short for its headers before checksumming"
        );
        return Err(());
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    if u16::from_be(eth.h_proto) != ETH_P_IPV6 {
        error!(ctx, "replayed frame is not IPv6 before checksumming");
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *const u8;
    let ip6 = unsafe { &*(ip as *const Ipv6Hdr) };
    if ip6.next_header != IPPROTO_UDP {
        error!(
            ctx,
            "replayed frame's next header is not UDP before checksumming"
        );
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    let udp_len = read_u16_be(udp, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        error!(ctx, "replayed UDP length out of range before checksumming");
        return Err(());
    }
    let payload_len = udp_len - UDP_HDR_LEN;

    // Pseudo-header (addresses, upper-layer length, next header), UDP header
    // with a zero checksum slot, then the payload's one's-complement sum.
    let mut sum = address_sum(ip, IPV6_SADDR_OFF) + address_sum(ip, IPV6_DADDR_OFF);
    sum += udp_len as u32 + IPPROTO_UDP as u32;
    sum += read_u16_be(udp, 0) as u32 + read_u16_be(udp, 2) as u32 + udp_len as u32;
    sum += payload_sum(ctx, data + udp_offset + UDP_HDR_LEN, end, payload_len)?;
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
fn payload_sum(ctx: &XdpContext, dns: usize, end: usize, len: usize) -> Result<u32, ()> {
    // Verifier bound only: the caller already rejected a longer entry.
    if len > MAX_RESPONSE_SIZE {
        return Err(());
    }

    let mut sum = 0u32;
    let mut i = 0usize;
    while i + COPY_CHUNK <= len {
        if dns + i + COPY_CHUNK > end {
            error!(ctx, "truncated frame while checksumming the cached reply");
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
            error!(ctx, "truncated frame while checksumming the cached reply");
            return Err(());
        }
        let hi = (unsafe { *((dns + i) as *const u8) }) as u32;
        let lo = if i + 1 < len {
            if dns + i + 2 > end {
                error!(ctx, "truncated frame while checksumming the cached reply");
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
