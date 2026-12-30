//! ACL stage: enforce the listener policy, refuse or drop in kernel, and hand
//! allowed queries to the cache program for their family. With no ACL enabled
//! it reads only the Ethernet type and dispatches; the cache stage validates
//! the packet.
//!
//! Deny-wins is set membership, not longest-prefix priority, so allow and deny
//! live in separate LPM tries and deny is looked up first. `set_acl` rebuilds
//! the maps with the kernel filter disabled (see `XdpAcl::apply`), so a policy
//! in flight never under-denies.

use crate::cache::{finalize_headers_v4, finalize_headers_v6};
use crate::dns::{
    DNS_FLAG_CD, DNS_FLAG_QR, DNS_FLAG_RD, DNS_HDR_LEN, DNS_OPCODE_MASK, MAX_PLAIN_QUERY_LEN,
    MAX_QNAME_LEN, MIN_CACHED_LEN,
};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_HDR_LEN, IpHdr, Ipv6Hdr,
    MAX_UDP_DNS_LEN, UDP_HDR_LEN, UdpHdr, mapped_v4, read_u16_be, write_u16_be,
};
use crate::{
    ACL_ALLOW_V4, ACL_ALLOW_V6, ACL_CONFIG, ACL_DENY_V4, ACL_DENY_V6, Outcome, PROGS, XDP_CONFIG,
};
use aya_ebpf::bindings::xdp_action;
use aya_ebpf::maps::lpm_trie::Key;
use aya_ebpf::programs::XdpContext;
use doggy_dns_xdp_abi::{
    ACL_DENY_ACTION_DROP, ACL_DENY_ACTION_REFUSE, AclRuntimeConfig, PROG_INDEX_CACHE,
    PROG_INDEX_CACHE_V6, PROG_INDEX_CACHE_V6_FINISH, QnameLabel, qname_label_step,
};

const DNS_RCODE_REFUSED: u16 = 0x0005;

pub(crate) fn run(ctx: &XdpContext) -> Result<(u32, Option<Outcome>), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    if data + ETH_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    let eth_proto = u16::from_be(eth.h_proto);

    let Some(acl) = ACL_CONFIG.get(0) else {
        // A missing switch means the loader never wrote one, so no policy is
        // in force: pass to userspace, which still applies its own.
        return Ok((xdp_action::XDP_PASS, None));
    };
    if acl.enabled == 0 {
        // Two different states share `enabled = 0`: the steady configuration
        // with no ACL (cache stays on) and the rebuild/failed-sync window
        // (`bypass_cache = 1`), where allowed traffic must reach userspace so
        // its policy still gates the query.
        if acl.bypass_cache != 0 {
            return Ok((xdp_action::XDP_PASS, None));
        }
        // Nothing to enforce: dispatch on the Ethernet type alone. The cache
        // stage repeats the L3/L4 gates (protocol, fragment, port, family), so
        // parsing here would only do that work twice.
        match eth_proto {
            ETH_P_IP => tail_call_cache(ctx, false),
            ETH_P_IPV6 => tail_call_cache(ctx, true),
            _ => {}
        }
        return Ok((xdp_action::XDP_PASS, None));
    }

    // Everything is fully initialised on both arms: `Option` payloads that are
    // never written leave uninitialised stack bytes, and spilling them trips
    // the verifier with `!read_ok`.
    let (ip_offset, ip_hdr_len, family, src4, src6) = match eth_proto {
        ETH_P_IP => {
            if data + ETH_HDR_LEN + core::mem::size_of::<IpHdr>() > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip = unsafe { &*((data + ETH_HDR_LEN) as *const IpHdr) };
            if ip.protocol != IPPROTO_UDP {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip_hdr_len = (ip.ihl() as usize) * 4;
            if ip_hdr_len < 20 || data + ETH_HDR_LEN + ip_hdr_len > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            if read_u16_be((data + ETH_HDR_LEN) as *const u8, 6) & 0x3FFF != 0 {
                return Ok((xdp_action::XDP_PASS, None));
            }
            // The header bound above proves all twenty bytes, source included.
            // A plain deref, not `read_unaligned`: LLVM lowers the latter into
            // four byte loads.
            let src = unsafe { *((data + ETH_HDR_LEN + 12) as *const [u8; 4]) };
            (ETH_HDR_LEN, ip_hdr_len, 0u8, src, [0u8; 16])
        }
        ETH_P_IPV6 => {
            if data + ETH_HDR_LEN + IPV6_HDR_LEN > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip6 = unsafe { &*((data + ETH_HDR_LEN) as *const Ipv6Hdr) };
            // Extension headers and fragments are not parsed; they reach
            // userspace, which applies the same policy.
            if ip6.next_header != IPPROTO_UDP {
                return Ok((xdp_action::XDP_PASS, None));
            }
            (ETH_HDR_LEN, IPV6_HDR_LEN, 1u8, [0u8; 4], ip6.saddr)
        }
        _ => return Ok((xdp_action::XDP_PASS, None)),
    };

    let ipv6 = family != 0;
    let udp_offset = ip_offset + ip_hdr_len;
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

    match decide(acl, family, src4, src6) {
        ACL_DENY_ACTION_REFUSE => refuse(ctx, ip_hdr_len, udp_offset, ipv6),
        ACL_DENY_ACTION_DROP => Ok((xdp_action::XDP_DROP, Some(Outcome::AclDropped))),
        _ => {
            // Allowed: hand the query to the cache program for its family.
            tail_call_cache(ctx, ipv6);
            Ok((xdp_action::XDP_PASS, None))
        }
    }
}

/// Hand the frame to the cache program for its address family. A failed tail
/// call leaves the packet to userspace, which still answers it.
#[inline(always)]
fn tail_call_cache(ctx: &XdpContext, ipv6: bool) {
    let index = if ipv6 {
        PROG_INDEX_CACHE_V6
    } else {
        PROG_INDEX_CACHE
    };
    unsafe { PROGS.tail_call(ctx, index) };
}

fn decide(acl: &AclRuntimeConfig, family: u8, src4: [u8; 4], src6: [u8; 16]) -> u8 {
    let mut v4 = [0u8; 4];
    let mut v6 = [0u8; 16];
    let mut has_v4 = false;
    let mut has_v6 = false;
    if family == 0 {
        v4 = src4;
        has_v4 = true;
    } else if let Some(mapped) = mapped_v4(&src6) {
        v4 = mapped;
        has_v4 = true;
    } else {
        v6 = src6;
        has_v6 = true;
    }

    let denied = (has_v4 && hit4(&ACL_DENY_V4, v4)) || (has_v6 && hit6(&ACL_DENY_V6, v6));
    if denied {
        return deny_action(acl);
    }
    let allowed = (has_v4 && hit4(&ACL_ALLOW_V4, v4)) || (has_v6 && hit6(&ACL_ALLOW_V6, v6));
    if allowed {
        return 0;
    }
    if acl.default_deny != 0 {
        deny_action(acl)
    } else {
        0
    }
}

/// An unknown action fails closed: a policy the kernel cannot interpret is
/// treated as `refuse`, never as allow.
fn deny_action(acl: &AclRuntimeConfig) -> u8 {
    match acl.deny_action {
        ACL_DENY_ACTION_REFUSE | ACL_DENY_ACTION_DROP => acl.deny_action,
        _ => ACL_DENY_ACTION_REFUSE,
    }
}

#[inline(always)]
fn hit4(trie: &aya_ebpf::maps::LpmTrie<[u8; 4], u32>, addr: [u8; 4]) -> bool {
    trie.get(&Key::new(32, addr)).is_some()
}

#[inline(always)]
fn hit6(trie: &aya_ebpf::maps::LpmTrie<[u8; 16], u32>, addr: [u8; 16]) -> bool {
    trie.get(&Key::new(128, addr)).is_some()
}

/// Whether the single question carried by a plain query is structurally valid:
/// RFC 1035 labels without compression pointers or reserved types, a root
/// terminator within 255 bytes and QTYPE/QCLASS inside the UDP header's claimed
/// payload. Mirrors `parse_dns_question`'s label walk so the verifier accepts
/// the same bounded loop shape.
#[inline(always)]
fn question_is_well_formed(ctx: &XdpContext, dns_offset: usize, old_dns_len: usize) -> bool {
    let data = ctx.data();
    let end = ctx.data_end();
    let mut consumed = 0usize;
    let mut terminated = false;
    while consumed < MAX_QNAME_LEN {
        let p = data + dns_offset + DNS_HDR_LEN + consumed;
        if p + 2 > end {
            return false;
        }
        let label = unsafe { *(p as *const u8) } as usize;
        match qname_label_step(label, consumed, MAX_QNAME_LEN) {
            QnameLabel::Root(next) => {
                consumed = next;
                terminated = true;
                break;
            }
            QnameLabel::Label(next) => consumed = next,
            QnameLabel::Invalid => return false,
        }
    }
    if !terminated {
        return false;
    }
    let question_len = consumed + 4;
    if DNS_HDR_LEN + question_len != old_dns_len {
        return false;
    }
    data + dns_offset + DNS_HDR_LEN + question_len <= end
}

/// Answer `REFUSED` in kernel, keeping the query's question.
///
/// A plain-query-shaped packet is refused here, including non-`QUERY` opcodes
/// (userspace refuses them before its own opcode check too). EDNS/TSIG and
/// short headers are passed so userspace can answer them.
fn refuse(
    ctx: &XdpContext,
    ip_hdr_len: usize,
    udp_offset: usize,
    ipv6: bool,
) -> Result<(u32, Option<Outcome>), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    let dns_offset = udp_offset + UDP_HDR_LEN;
    if data + dns_offset + DNS_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let dns = (data + dns_offset) as *const u8;
    let old_flags = read_u16_be(dns, 2);
    if old_flags & DNS_FLAG_QR != 0
        || read_u16_be(dns, 4) != 1
        || read_u16_be(dns, 6) != 0
        || read_u16_be(dns, 8) != 0
        || read_u16_be(dns, 10) != 0
    {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let udp_len = read_u16_be((data + udp_offset) as *const u8, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let old_dns_len = udp_len - UDP_HDR_LEN;
    // The refusal keeps the query's whole payload and publishes its length, so
    // that length has to be both plausible and inside the frame. A plain query
    // (QDCOUNT=1, ARCOUNT=0) cannot be longer than a maximum QNAME, so a longer
    // claim carries sections this reply clears without accounting for their
    // bytes; it goes to userspace, which refuses it under the same policy. A
    // frame that under-delivers on its claim goes there too, where the IP stack
    // drops it.
    if old_dns_len > MAX_PLAIN_QUERY_LEN {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // `data` is a packet address and `dns_offset` an offset, so the sum is the
    // absolute end of the claimed payload. The bound above is what lets the
    // verifier accept a variable addend in this comparison.
    if data + dns_offset + old_dns_len > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // The refusal keeps the question; a malformed one would echo a malformed
    // reply, so pass it to userspace (which answers FORMERR).
    if old_dns_len < MIN_CACHED_LEN || !question_is_well_formed(ctx, dns_offset, old_dns_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }

    // All pass-through gates precede accounting, before any packet rewrite.
    let (family, src) = if ipv6 {
        (6, data + ETH_HDR_LEN + 8)
    } else {
        (4, data + ETH_HDR_LEN + 12)
    };
    use crate::rrl::Verdict;
    match crate::rrl::charge(
        family,
        src as *const u8,
        end,
        doggy_dns_xdp_abi::RRL_CATEGORY_ERROR,
        old_dns_len as u16,
    ) {
        Verdict::Fallback => return Ok((xdp_action::XDP_PASS, None)),
        Verdict::Drop | Verdict::Truncate => {
            return Ok((xdp_action::XDP_DROP, Some(Outcome::RrlDropped)));
        }
        Verdict::Logged => crate::record(Outcome::RrlLogged),
        Verdict::Pass => {}
    }
    let flags = DNS_FLAG_QR
        | (old_flags & (DNS_OPCODE_MASK | DNS_FLAG_RD | DNS_FLAG_CD))
        | DNS_RCODE_REFUSED;
    let dns_mut = dns as *mut u8;
    write_u16_be(dns_mut, 2, flags);
    write_u16_be(dns_mut, 6, 0);
    write_u16_be(dns_mut, 8, 0);
    // ARCOUNT is already zero (gate above); QDCOUNT and the question stay.

    // Past this point the frame is a reply, so a failure drops it rather than
    // passing a rewritten query on.
    if ipv6 {
        // The checksum stage recomputes over the whole datagram, so a query
        // that arrived with a wrong UDP checksum still gets a valid reply.
        // `finish_v6` counts the outcome from the per-CPU pending slot.
        finalize_headers_v6(ctx, udp_offset, old_dns_len)?;
        crate::set_pending(Outcome::AclRefused);
        unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE_V6_FINISH) };
        return Ok((xdp_action::XDP_DROP, Some(Outcome::Drop)));
    }

    finalize_headers_v4(ctx, ip_hdr_len, udp_offset, old_dns_len)?;
    Ok((xdp_action::XDP_TX, Some(Outcome::AclRefused)))
}
