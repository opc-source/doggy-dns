//! IPv4 cache stage: parse, look up, replay, and rewrite the reply headers.

use super::{RrlStage, apply_rrl};
use crate::dns::{
    DNS_CLASS_IN, DNS_HDR_LEN, MIN_CACHED_LEN, parse_dns_question, write_cached_reply,
};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, EthHdr, IPPROTO_UDP, IPV4_SADDR_OFF, IpHdr, MAX_UDP_DNS_LEN,
    UDP_HDR_LEN, UdpHdr, read_u16_be, swap_mac, swap_u16, swap_u32, write_u16_be,
};

use crate::{DNS_CACHE, Outcome, XDP_CONFIG};
use aya_ebpf::{
    bindings::xdp_action, helpers::bpf_ktime_get_ns, helpers::bpf_xdp_adjust_tail,
    programs::XdpContext,
};
use aya_log_ebpf::warn;
use doggy_dns_xdp_abi::{CacheKey, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, REFRESH_MODE_STALE};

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

    // Source address for the kernel RRL bucket. Copied by value so the RRL
    // helper never does unproven packet-pointer arithmetic.
    if data + ip_offset + IPV4_SADDR_OFF + 4 > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let src_ptr = (data + ip_offset + IPV4_SADDR_OFF) as *const u8;

    // 3. Parse UDP header
    let udp_offset = ip_offset + ip_hdr_len;
    if data + udp_offset + UDP_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp = unsafe { &*((data + udp_offset) as *const UdpHdr) };
    // The userspace server may listen on any port, so it is read from the
    // configuration map the loader fills in before attaching. A missing entry
    // means the program was loaded without its runtime configuration, so the
    // fast path silently degrades to pass-through — warn on every such packet.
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

    // 4. Parse DNS header
    let dns_offset = udp_offset + UDP_HDR_LEN;
    if data + dns_offset + DNS_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let dns_ptr = (data + dns_offset) as *const u8;

    // Query must have QR=0 and QDCOUNT=1
    let flags = read_u16_be(dns_ptr, 2);
    if flags & 0x8000 != 0 || read_u16_be(dns_ptr, 4) != 1 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // Only the standard QUERY opcode may be replayed: userspace answers NOTIFY,
    // UPDATE, STATUS and reserved opcodes with NOTIMP, and a hit must not
    // bypass that verdict.
    if (flags >> 11) & 0x0F != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // Queries with an additional section (EDNS, TSIG) bypass the cache: entries
    // are keyed by name/type only, and their replies carry no OPT, so replaying
    // one to such a client would drop a record it asked for. Userspace refuses
    // to store these entries for the same reason.
    if read_u16_be(dns_ptr, 10) != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // 5. Extract QNAME and compute hash
    let (name_hash, qtype, qclass, question_len) = match parse_dns_question(ctx, dns_offset) {
        Some(v) => v,
        None => return Ok((xdp_action::XDP_PASS, None)),
    };

    // Only IN data exists here: pass other classes to userspace so it can
    // answer REFUSED. A pinned map may hold a non-IN entry from an older
    // build, which this keeps out of the replay path.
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
        // Serve-stale refresh election: the first expired query inside each
        // lease goes to userspace to refresh, the rest keep replaying the
        // stale entry. The lease write is deliberately not atomic: concurrent
        // CPUs can each elect one leader, but the rate stays bounded by the
        // lease instead of the query rate.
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
        // A refresh is already in flight: replay the stale entry until
        // userspace rewrites it (or the lease expires).
        stale = true;
    }

    let txid = read_u16_be(dns_ptr, 0);
    let negative = entry.flags & FLAG_NEGATIVE != 0;
    let resp_len = entry.resp_len as usize;
    // A negative reply is replayed like a positive one: its header carries
    // AA/RA and its tail carries the SOA. The duplicate bound inside
    // `write_cached_reply` exists for the verifier and stays silent; this is
    // the diagnostic site for a poisoned entry.
    //
    // A cached reply shorter than this query's own question can only come
    // from another name's entry under a hash collision: copying it would
    // leave QDCOUNT=1 above a truncated question. Treat it like the other
    // poisoned lengths and let userspace answer.
    if resp_len < MIN_CACHED_LEN
        || resp_len > MAX_RESPONSE_SIZE
        || resp_len < DNS_HDR_LEN + question_len
    {
        // The one cache-path log the contract keeps: a poisoned entry is a
        // durability signal worth surfacing. It runs before the rewrite path,
        // where the stack still has room for the log closure.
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

    // RD and CD are not part of the cache key, so every hit echoes the live
    // query's bits rather than the bits the cached reply was built with.
    let query_flags = flags;

    // 8a. Charge the hit against the kernel RRL bucket its category names.
    // The shared stage handles drop/log_only/truncate; only the header rewrite
    // below is IPv4-specific.
    match apply_rrl(
        ctx,
        4,
        src_ptr,
        end,
        entry,
        dns_offset,
        old_dns_len,
        question_len,
        query_flags,
    )? {
        RrlStage::Continue => {}
        RrlStage::Drop => {
            return Ok((xdp_action::XDP_DROP, Some(Outcome::RrlDropped)));
        }
        RrlStage::Truncated(truncated_len) => {
            // Finalize first: its constant header checks keep the packet range
            // provable before the variable-length containment check below.
            finalize_headers_v4(ctx, ip_hdr_len, udp_offset, truncated_len)?;
            let data = ctx.data();
            let end = ctx.data_end();
            let dns = data + dns_offset;
            if dns + truncated_len > end {
                // Rare poisoned-frame path: drop without a log closure, whose
                // stack frame would push the cache program over 512 bytes.
                return Err(());
            }
            return Ok((xdp_action::XDP_TX, Some(Outcome::RrlTruncated)));
        }
    }

    // 8. Resize the frame to the new DNS message length.
    //
    // The query's claimed length is deliberately not compared against
    // `data_end`: this kernel's verifier drops the scalar bound on both
    // `be16` and register `|`, and LLVM spills the length before the range
    // check, so a pointer addition with it is rejected as unbounded.
    // `bpf_xdp_adjust_tail` refuses a resize that leaves the frame invalid,
    // and the check below proves the write range from the constant-bounded
    // response length instead.
    let delta = new_dns_len as i32 - old_dns_len as i32;
    if unsafe { bpf_xdp_adjust_tail(ctx.ctx, delta) } != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // Past this point the frame has been resized, so every failure returns
    // `Err` and the packet is dropped instead of being passed on: the original
    // query no longer exists.
    let data = ctx.data();
    let end = ctx.data_end();
    let dns = data + dns_offset;

    write_cached_reply(dns, end, entry, resp_len, question_len, query_flags)?;

    // The inbound UDP length is untrusted and may overclaim the frame, in
    // which case adjust_tail shrinks it below resp_len. The tail guards cover
    // a reply with a tail, but a no-tail reply writes only the header, so the
    // whole resized frame must be proven before finalize_headers publishes its
    // lengths.
    if dns + new_dns_len > end {
        return Err(());
    }

    // 9. Swap headers for reply, fix lengths, and recompute checksums.
    finalize_headers_v4(ctx, ip_hdr_len, udp_offset, new_dns_len)?;

    let outcome = match (negative, stale) {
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
