//! ACL stage: enforce the listener policy, refuse or drop in kernel, and hand
//! allowed queries to the cache program for their family. With no ACL enabled
//! it reads only the Ethernet type and dispatches; the cache stage validates
//! the packet.
//!
//! Deny-wins is set membership, not longest-prefix priority, so allow and deny
//! live in separate LPM tries and deny is looked up first. `set_acl` rebuilds
//! the maps with the kernel filter disabled (see `XdpAcl::apply`), so a policy
//! in flight never under-denies.

use crate::cache::finalize_headers_v4;
use crate::dns::{DNS_FLAG_CD, DNS_FLAG_RD, DNS_HDR_LEN, MIN_CACHED_LEN};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_DADDR_OFF, IPV6_HDR_LEN,
    IPV6_SADDR_OFF, IpHdr, Ipv6Hdr, MAX_UDP_DNS_LEN, UDP_HDR_LEN, UdpHdr, read_u16_be, swap_addr16,
    swap_mac, swap_u16, write_u16_be,
};
use crate::{
    ACL_ALLOW_V4, ACL_ALLOW_V6, ACL_CONFIG, ACL_DENY_V4, ACL_DENY_V6, Outcome, PROGS, XDP_CONFIG,
};
use aya_ebpf::bindings::xdp_action;
use aya_ebpf::maps::lpm_trie::Key;
use aya_ebpf::programs::XdpContext;
use aya_log_ebpf::{error, warn};
use doggy_dns_xdp_abi::{
    ACL_DENY_ACTION_DROP, ACL_DENY_ACTION_REFUSE, AclRuntimeConfig, PROG_INDEX_CACHE,
    PROG_INDEX_CACHE_V6, checksum_replace,
};

const DNS_FLAG_QR: u16 = 0x8000;
const DNS_OPCODE_MASK: u16 = 0x7800;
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
        warn!(ctx, "ACL_CONFIG entry 0 missing, passing to userspace");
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
            let src_ptr = (data + ETH_HDR_LEN + 12) as *const u8;
            let mut src = [0u8; 4];
            let mut i = 0usize;
            while i < 4 {
                src[i] = unsafe { *src_ptr.add(i) };
                i += 1;
            }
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
        warn!(ctx, "XDP_CONFIG entry 0 missing, passing packet");
        return Ok((xdp_action::XDP_PASS, None));
    };
    if u16::from_be(udp.dest) != config.dns_port {
        return Ok((xdp_action::XDP_PASS, None));
    }

    match decide(acl, family, src4, src6) {
        ACL_DENY_ACTION_REFUSE => refuse(ctx, data, end, ip_hdr_len, udp_offset, ipv6),
        ACL_DENY_ACTION_DROP => Ok((xdp_action::XDP_DROP, Some(Outcome::AclDropped))),
        _ => {
            // Allowed: hand the query to the cache program for its family.
            tail_call_cache(ctx, ipv6);
            Ok((xdp_action::XDP_PASS, None))
        }
    }
}

/// Hand the frame to the cache stage for its address family. A failed tail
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

/// `::ffff:a.b.c.d` is matched against the IPv4 tries, like the userspace
/// `normalize` does.
fn mapped_v4(addr: &[u8; 16]) -> Option<[u8; 4]> {
    let mut i = 0usize;
    while i < 10 {
        if addr[i] != 0 {
            return None;
        }
        i += 1;
    }
    if addr[10] != 0xFF || addr[11] != 0xFF {
        return None;
    }
    Some([addr[12], addr[13], addr[14], addr[15]])
}

fn refuse(
    ctx: &XdpContext,
    data: usize,
    end: usize,
    ip_hdr_len: usize,
    udp_offset: usize,
    ipv6: bool,
) -> Result<(u32, Option<Outcome>), ()> {
    let dns_offset = udp_offset + UDP_HDR_LEN;
    if data + dns_offset + DNS_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let dns = (data + dns_offset) as *const u8;
    let old_flags = read_u16_be(dns, 2);
    let qdcount = read_u16_be(dns, 4);
    let old_an = read_u16_be(dns, 6);
    let old_ns = read_u16_be(dns, 8);
    let arcount = read_u16_be(dns, 10);
    // A plain-query-shaped packet is refused in kernel, including non-`QUERY`
    // opcodes (userspace refuses them before its own opcode check too).
    // EDNS/TSIG and short headers are passed so userspace can answer them.
    if old_flags & DNS_FLAG_QR != 0 || qdcount != 1 || arcount != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    if data + udp_offset + UDP_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp_len = read_u16_be((data + udp_offset) as *const u8, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let old_dns_len = udp_len - UDP_HDR_LEN;
    if dns_offset + old_dns_len > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    // The refusal keeps the question; a header with no room for one would echo
    // a malformed reply, so pass it to userspace (which answers FORMERR).
    if old_dns_len < MIN_CACHED_LEN {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let query_checksum = read_u16_be((data + udp_offset) as *const u8, 6);
    let flags = DNS_FLAG_QR
        | (old_flags & (DNS_OPCODE_MASK | DNS_FLAG_RD | DNS_FLAG_CD))
        | DNS_RCODE_REFUSED;
    let dns_mut = dns as *mut u8;
    write_u16_be(dns_mut, 2, flags);
    write_u16_be(dns_mut, 6, 0);
    write_u16_be(dns_mut, 8, 0);
    // ARCOUNT is already zero (gate above); QDCOUNT and the question stay.

    if ipv6 {
        refuse_v6(
            ctx,
            data,
            end,
            udp_offset,
            query_checksum,
            [old_flags, old_an, old_ns],
            flags,
        )?;
    } else {
        finalize_headers_v4(ctx, ip_hdr_len, udp_offset, old_dns_len)?;
    }
    Ok((xdp_action::XDP_TX, Some(Outcome::AclRefused)))
}

/// Rewrite IPv6/UDP headers for the refusal. The datagram length is unchanged,
/// so the checksum only needs the three changed header words; swapping addresses and
/// ports does not change the one's-complement sum.
#[inline(always)]
fn refuse_v6(
    ctx: &XdpContext,
    data: usize,
    end: usize,
    udp_offset: usize,
    query_checksum: u16,
    old: [u16; 3],
    flags: u16,
) -> Result<(), ()> {
    if data + ETH_HDR_LEN > end {
        error!(ctx, "ethernet header missing while refusing");
        return Err(());
    }
    let eth = data as *mut u8;
    swap_mac(eth);

    if data + ETH_HDR_LEN + IPV6_HDR_LEN > end {
        error!(ctx, "ipv6 header missing while refusing");
        return Err(());
    }
    let ip = (data + ETH_HDR_LEN) as *mut u8;
    swap_addr16(ip, IPV6_SADDR_OFF, IPV6_DADDR_OFF);

    if data + udp_offset + UDP_HDR_LEN > end {
        error!(ctx, "udp header missing while refusing");
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    swap_u16(udp, 0, 2);

    let new = [flags, 0u16, 0u16];
    write_u16_be(udp, 6, checksum_replace(query_checksum, &old, &new));
    Ok(())
}
