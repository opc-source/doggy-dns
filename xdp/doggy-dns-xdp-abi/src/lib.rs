//! BPF map ABI shared by the XDP program and its userspace loader.
//!
//! `xdp/doggy-dns-xdp-ebpf` and `crates/doggy-dns-xdp` compile these
//! definitions from one source: the structs are raw byte images in BPF maps,
//! so a change here changes both sides at once.
//!
//! The crate must stay `no_std`, and the eBPF build (`bpfel-unknown-none`,
//! `-Z build-std=core,alloc`) must stay free of runtime dependencies. The
//! `aya::Pod` impls below are gated on the `aya` feature on Linux, enabled
//! only by the userspace loader, so the eBPF target and plain plugin builds
//! never pull `aya`.

#![no_std]

use core::mem::MaybeUninit;

/// Cache-value flag: the entry holds a negative answer (NXDOMAIN or NODATA).
pub mod admission;

pub const FLAG_NEGATIVE: u16 = 0x01;

/// Cache-value flag: the stored reply ends with a clean OPT RR (11 bytes, no
/// options). The kernel patches its CLASS from the live query before replaying,
/// because the requestor's payload size is client-specific.
pub const FLAG_HAS_OPT: u16 = 0x10;

/// Cache-key `shape` bit: the question came with one clean EDNS OPT RR
/// (version 0, no options, DO=0). Plain and EDNS requests never share an entry:
/// their replies differ in ARCOUNT and OPT presence.
pub const CACHE_SHAPE_EDNS: u32 = 0x01;

/// The OPT pseudo-RR's wire length with no options.
pub const OPT_RR_LEN: usize = 11;

/// The OPT pseudo-RR's TYPE (RFC 6891).
pub const OPT_TYPE: u16 = 41;

/// Fixed DNS message header length (RFC 1035).
pub const DNS_HDR_LEN: usize = 12;

/// Maximum wire length of a QNAME, including length bytes and the root label.
pub const MAX_QNAME_LEN: usize = 255;

/// Maximum length of one DNS label.
pub const MAX_QNAME_LABEL_LEN: usize = 63;

/// Shortest possible cached reply: header, root QNAME and QTYPE/QCLASS.
pub const MIN_CACHED_LEN: usize = DNS_HDR_LEN + 1 + 4;

/// Longest possible plain query: header, maximum QNAME and QTYPE/QCLASS.
pub const MAX_PLAIN_QUERY_LEN: usize = DNS_HDR_LEN + MAX_QNAME_LEN + 4;

/// Largest UDP/L4 length the fast path will touch. Only queries that carry a
/// single question ever match the cache, so anything above this is passed on.
pub const MAX_UDP_DNS_LEN: usize = 1500;

/// UDP header length in bytes.
pub const UDP_HDR_LEN: usize = 8;

/// Query/response bit in the DNS header flags.
pub const DNS_FLAG_QR: u16 = 0x8000;
/// Truncated response bit in the DNS header flags.
pub const DNS_FLAG_TC: u16 = 0x0200;
/// Recursion-desired bit in the DNS header flags.
pub const DNS_FLAG_RD: u16 = 0x0100;
/// Checking-disabled bit in the DNS header flags.
pub const DNS_FLAG_CD: u16 = 0x0010;
/// Position of the 4-bit opcode field in the DNS header flags.
pub const DNS_OPCODE_SHIFT: u16 = 11;
/// Mask of the 4-bit opcode field in the DNS header flags.
pub const DNS_OPCODE_MASK: u16 = 0x7800;

/// The only query class this server owns data for.
pub const DNS_CLASS_IN: u16 = 1;
/// Zone transfer query types, refused before the authority chain.
pub const DNS_TYPE_IXFR: u16 = 251;
/// Zone transfer query types, refused before the authority chain.
pub const DNS_TYPE_AXFR: u16 = 252;

/// Classify one OPT RR's [`OPT_RR_LEN`] wire bytes as clean and return its
/// advertised UDP payload size (the CLASS field).
///
/// A clean OPT has a root owner name, TYPE [`OPT_TYPE`], zero extended RCODE,
/// version and flags (DO and every Z bit clear) and zero RDLENGTH (no
/// options). The kernel parser, the host admission model and the userspace
/// reply guard all use this one predicate so their clean-OPT sets cannot
/// drift.
#[inline(always)]
pub const fn clean_opt_payload(opt: &[u8; OPT_RR_LEN]) -> Option<u16> {
    if opt[0] != 0 {
        return None;
    }
    if u16::from_be_bytes([opt[1], opt[2]]) != OPT_TYPE {
        return None;
    }
    if opt[5] != 0 || opt[6] != 0 || opt[7] != 0 || opt[8] != 0 || opt[9] != 0 || opt[10] != 0 {
        return None;
    }
    Some(u16::from_be_bytes([opt[3], opt[4]]))
}

/// Whether `bytes` ends with a clean OPT RR (see [`clean_opt_payload`]).
#[inline]
pub fn payload_ends_with_clean_opt(bytes: &[u8]) -> bool {
    let Some(start) = bytes.len().checked_sub(OPT_RR_LEN) else {
        return false;
    };
    let Some(tail) = bytes.get(start..) else {
        return false;
    };
    let Ok(opt) = <&[u8; OPT_RR_LEN]>::try_from(tail) else {
        return false;
    };
    clean_opt_payload(opt).is_some()
}

/// Outcome of one RFC 1035 label step in a QNAME label walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QnameLabel {
    /// The root label (zero length) was consumed; the value is the offset
    /// past the root byte.
    Root(usize),
    /// A regular label was validated; the value is the offset past its body.
    Label(usize),
    /// A compression pointer/reserved label type (length above [`MAX_QNAME_LABEL_LEN`])
    /// or a label that would carry the QNAME past the supplied limit.
    Invalid,
}

/// Advance one label in a wire QNAME.
///
/// `label_len` is the length byte read at offset `consumed`, and `limit` is
/// the maximum QNAME wire length allowed (255, or a previously parsed length).
/// The kernel parser and the ACL refusal shape check walk labels with this
/// predicate so they reject the same names.
#[inline(always)]
pub const fn qname_label_step(label_len: usize, consumed: usize, limit: usize) -> QnameLabel {
    if label_len > MAX_QNAME_LABEL_LEN {
        return QnameLabel::Invalid;
    }
    let next = consumed + 1 + label_len;
    if next > limit {
        return QnameLabel::Invalid;
    }
    if label_len == 0 {
        QnameLabel::Root(next)
    } else {
        QnameLabel::Label(next)
    }
}

/// The RRL bucket `CacheValue::flags` records for a kernel-served hit.
/// Unclassified entries use the positive rate as a conservative fallback.
pub const RRL_CATEGORY_NONE: u8 = 0;
pub const RRL_CATEGORY_POSITIVE: u8 = 1;
pub const RRL_CATEGORY_NODATA: u8 = 2;
pub const RRL_CATEGORY_NXDOMAIN: u8 = 3;
pub const RRL_CATEGORY_REFERRAL: u8 = 4;
pub const RRL_CATEGORY_ERROR: u8 = 5;
/// During policy replacement the userspace limiter handles the original packet.
pub const RRL_BYPASS: u8 = 2;

/// Bits 1..=3 of `CacheValue::flags`; kept private so callers use the helpers.
const RRL_CATEGORY_SHIFT: u16 = 1;
const RRL_CATEGORY_MASK: u16 = 0x0E;

/// Pack one RRL category into the `CacheValue::flags` bits.
#[inline]
pub const fn rrl_category_flag_bits(category: u8) -> u16 {
    ((category & 0x07) as u16) << RRL_CATEGORY_SHIFT
}

/// Read the RRL category back out of `CacheValue::flags`.
#[inline]
pub const fn rrl_category_from_cache_flags(flags: u16) -> u8 {
    ((flags & RRL_CATEGORY_MASK) >> RRL_CATEGORY_SHIFT) as u8
}

/// Whether a cache value's stored reply ends with a clean OPT RR.
#[inline]
pub const fn cache_flags_have_opt(flags: u16) -> bool {
    flags & FLAG_HAS_OPT != 0
}

/// Largest DNS response that fits in the cache value.
///
/// Responses exceeding this are not cached (served via userspace instead), and
/// the eBPF program refuses to copy a cached reply above it.
pub const MAX_RESPONSE_SIZE: usize = 512;

/// N in the bpffs pin path `<pin_path>_vN`.
///
/// Bump when the layout of a pinned key or value changes, or when existing
/// bytes would be interpreted differently (including category flags). The
/// previous pin stays available to older builds until explicitly removed.
pub const CACHE_FORMAT_VERSION: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheKey {
    pub name_hash: u64,
    pub qtype_class: u32,
    /// The question's wire length (QNAME plus QTYPE and QCLASS), which the
    /// eBPF parser already counts. Part of the key, not padding: the hash
    /// covers the QNAME stream only and is not collision-resistant, so an entry
    /// written for a question of a different length must never be replayed for
    /// this query — keeping the length in the key turns that into a miss
    /// instead of a wrong answer.
    pub question_len: u32,
    /// [`CACHE_SHAPE_EDNS`] when the question carried one clean OPT RR. A plain
    /// and an EDNS request for the same name must not share an entry: their
    /// replies differ in ARCOUNT and OPT presence.
    pub shape: u32,
    /// The view the client selected, or `0` for `default`. Two clients in
    /// different views must never replay each other's reply, so the view is part
    /// of the key. The field occupies the structure's former tail padding.
    pub view_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CacheValue {
    pub resp_data: [u8; MAX_RESPONSE_SIZE],
    pub resp_len: u16,
    pub flags: u16,
    /// Monotonic seconds before which no new refresh leader may be elected.
    /// Zero on a freshly written entry; the kernel moves it forward when it
    /// lets one expired query through to refresh the entry.
    pub refresh_until_secs: u32,
    pub expires_at: u64,
}

impl CacheValue {
    /// Pack a response into the map value, stamping the negative flag when
    /// requested and recording the RRL category the kernel charges a hit
    /// against. Returns `None` when the reply does not fit
    /// [`MAX_RESPONSE_SIZE`]: a truncated reply would corrupt the kernel's
    /// OPT rewrite and must never be stored.
    fn from_response(
        resp_data: &[u8],
        expires_at: u64,
        negative: bool,
        category: u8,
        has_opt: bool,
    ) -> Option<Self> {
        if resp_data.len() > MAX_RESPONSE_SIZE {
            return None;
        }
        let len = resp_data.len();
        // Copy the payload first and zero only the tail: 512 bytes written in
        // total, instead of a full zero fill plus a second pass over the payload.
        let mut data = MaybeUninit::<[u8; MAX_RESPONSE_SIZE]>::uninit();
        let ptr = data.as_mut_ptr().cast::<u8>();
        // Safety: `len <= MAX_RESPONSE_SIZE`, so the copy and the tail zeroing
        // together initialise every byte of `data` exactly once.
        Some(unsafe {
            core::ptr::copy_nonoverlapping(resp_data.as_ptr(), ptr, len);
            core::ptr::write_bytes(ptr.add(len), 0, MAX_RESPONSE_SIZE - len);
            Self {
                resp_data: data.assume_init(),
                resp_len: len as u16,
                flags: (if negative { FLAG_NEGATIVE } else { 0 })
                    | (if has_opt { FLAG_HAS_OPT } else { 0 })
                    | rrl_category_flag_bits(category),
                refresh_until_secs: 0,
                expires_at,
            }
        })
    }

    pub fn new_positive(
        resp_data: &[u8],
        expires_at: u64,
        category: u8,
        has_opt: bool,
    ) -> Option<Self> {
        Self::from_response(resp_data, expires_at, false, category, has_opt)
    }

    pub fn new_negative(
        resp_data: &[u8],
        expires_at: u64,
        category: u8,
        has_opt: bool,
    ) -> Option<Self> {
        Self::from_response(resp_data, expires_at, true, category, has_opt)
    }
}

/// FNV-1a 64-bit offset basis and prime. The userspace key builder and the
/// eBPF parser fold the same wire stream with the same constants, so they
/// live here once rather than mirrored by hand on each side.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
pub const FNV_PRIME: u64 = 0x100000001b3;

/// One FNV-1a step over a little-endian word.
#[inline(always)]
pub fn fnv1a_word(hash: u64, word: u64) -> u64 {
    (hash ^ word).wrapping_mul(FNV_PRIME)
}

/// SWAR byte masks: [`BYTE_ONES`] for zero-byte detection, [`BYTE_HIGHS`] for
/// keeping each byte's borrow to itself in padded subtraction.
pub const BYTE_ONES: u64 = 0x0101_0101_0101_0101;
pub const BYTE_HIGHS: u64 = 0x8080_8080_8080_8080;

/// Lowercase ASCII letters in every byte, branchlessly.
///
/// `b >= 0x41` and `b >= 0x5B` come from the padded-subtraction SWAR trick:
/// `word | BYTE_HIGHS` keeps each byte's borrow to itself, and `!word` drops
/// bytes that already have the high bit set (never ASCII letters).
#[inline(always)]
pub fn lower_word(word: u64) -> u64 {
    let ge_a = ((word | BYTE_HIGHS) - 0x4141_4141_4141_4141) & !word & BYTE_HIGHS;
    let gt_z = ((word | BYTE_HIGHS) - 0x5B5B_5B5B_5B5B_5B5B) & !word & BYTE_HIGHS;
    // `'A'..='Z'` leaves bit 7 set; moving it to bit 5 gives the +0x20 offset.
    word | ((ge_a & !gt_z) >> 2)
}

/// Expired entries are passed to userspace and never replayed.
pub const REFRESH_MODE_OFF: u8 = 0;
/// One expired query per lease is passed to userspace to refresh the entry;
/// the other queries keep replaying the expired entry until it is rewritten.
pub const REFRESH_MODE_STALE: u8 = 1;

/// `deny` hit or default deny answers `REFUSED`.
pub const ACL_DENY_ACTION_REFUSE: u8 = 1;
/// `deny` hit or default deny drops the packet without a reply.
pub const ACL_DENY_ACTION_DROP: u8 = 2;

/// Index of the IPv4 cache stage in `PROGS`.
pub const PROG_INDEX_CACHE: u32 = 0;

/// Index of the IPv6 cache stage in `PROGS`.
///
/// The two families share one cache map: a cached reply is DNS bytes, so the
/// only family-specific work is the packet rewrite and, for IPv6, the
/// mandatory UDP checksum. A separate tail-call target keeps each family's
/// verifier budget to itself.
pub const PROG_INDEX_CACHE_V6: u32 = 1;

/// Index of the IPv6 checksum stage in `PROGS`.
///
/// The checksum loops over the reply payload; keeping it out of the cache
/// stage gives it its own 1,000,000-instruction verifier budget.
pub const PROG_INDEX_CACHE_V6_FINISH: u32 = 2;

/// Per-trie entry cap; nodes are allocated as rules are inserted.
pub const ACL_TRIE_MAX_ENTRIES: u32 = 65536;

/// Per-trie entry cap of the view tables. Like the ACL tries, the nodes are
/// allocated as rules are inserted, and the configured rule cap (4096) does not
/// bound the node count: one IPv6 `/128` rule already needs more than a single
/// node, so an accepted catalogue can exhaust this cap. Seeding then fails
/// closed: the fast path is not attached and userspace serves.
pub const VIEW_TRIE_MAX_ENTRIES: u32 = 65536;

/// Kernel ACL switch and default action, written into `ACL_CONFIG`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclRuntimeConfig {
    /// 0 disables kernel enforcement, 1 enables it.
    pub enabled: u8,
    /// 1 when `default` is deny.
    pub default_deny: u8,
    /// `ACL_DENY_ACTION_REFUSE` or `ACL_DENY_ACTION_DROP`.
    pub deny_action: u8,
    /// 1 while the filter is being rebuilt (or after a sync failure): allowed
    /// IPv4 traffic must go to userspace, not the cache, so the userspace
    /// policy still gates it. 0 when the final header is written.
    pub bypass_cache: u8,
}

/// Configuration written into the eBPF program's config map before attach.
///
/// This is the channel for settings the program cannot know at compile time.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct XdpRuntimeConfig {
    /// UDP port the userspace DNS server listens on.
    pub dns_port: u16,
    /// One of [`REFRESH_MODE_OFF`] / [`REFRESH_MODE_STALE`].
    pub refresh_mode: u8,
    /// Non-zero when `[[views]]` declared at least one rule. The cache stages
    /// skip the view LPM lookup and key `default` when this is zero, so a
    /// deployment without views pays no extra map lookup.
    pub views_enabled: u8,
    /// How long one refresh leader owns the entry, in monotonic seconds.
    pub refresh_lease_secs: u32,
}

/// Token granularity of the kernel RRL buckets: one response is
/// [`RRL_TOKEN_SCALE`] tokens. Userspace divides each configured rate by the
/// CPU count and scales by this constant, so per-CPU buckets together enforce
/// the configured aggregate rate even when the rate is below the CPU count.
pub const RRL_TOKEN_SCALE: u64 = 1000;

/// Default per-CPU cap declared in the eBPF ELF. The loader overrides it at
/// load time from `rrl.max_table_size`, split across CPUs and also bounded by
/// the loader's total-row budget, so the kernel table tracks the configured
/// size without growing with CPU count.
pub const RRL_BUCKET_MAX_ENTRIES: u32 = 16_384;

/// Size of one kernel RRL prefix row. Userspace treats the row as opaque
/// bytes; only its key can be read and removed.
pub const RRL_ROW_LEN: usize = 184;

/// Kernel RRL switch and policy, written into `RRL_CONFIG`.
///
/// The rates are milli-tokens per second already divided by the CPU count;
/// the aggregate byte budget instead uses whole bytes per second.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RrlRuntimeConfig {
    pub positive_milli_per_second: u64,
    pub nodata_milli_per_second: u64,
    pub nxdomain_milli_per_second: u64,
    pub referral_milli_per_second: u64,
    pub errors_milli_per_second: u64,
    pub response_interval_ns: u64,
    /// Bytes per second per CPU, in whole bytes to keep refill in u64.
    pub bytes_per_second: u64,
    pub window_secs: u32,
    pub slip: u32,
    pub enabled: u8,
    pub log_only: u8,
    pub ipv4_prefix_len: u8,
    pub ipv6_prefix_len: u8,
    /// Skip the LPM lookup when both exemption tries are empty.
    pub has_exemptions: u16,
    /// Bit `1 << category` skips prefix allocation only when every budget
    /// for this category is unlimited, including both aggregate limits.
    pub unlimited_categories: u16,
    /// Separate generations keep changes to one budget from refilling the other.
    pub response_epoch: u32,
    pub byte_epoch: u32,
}

impl RrlRuntimeConfig {
    /// Shared by the policy writer and the kernel, including the positive
    /// fallback for unclassified cache entries.
    #[inline(always)]
    pub fn category_rate(&self, category: u8) -> (usize, u64) {
        match category {
            RRL_CATEGORY_NODATA => (1, self.nodata_milli_per_second),
            RRL_CATEGORY_NXDOMAIN => (2, self.nxdomain_milli_per_second),
            RRL_CATEGORY_REFERRAL => (3, self.referral_milli_per_second),
            RRL_CATEGORY_ERROR => (4, self.errors_milli_per_second),
            _ => (0, self.positive_milli_per_second),
        }
    }

    /// Compute once per policy change, before publishing the map entry.
    pub fn unlimited_category_mask(&self) -> u16 {
        if self.response_interval_ns != 0 || self.bytes_per_second != 0 {
            return 0;
        }
        let mut mask = 0;
        for category in 0..=rrl_category_from_cache_flags(RRL_CATEGORY_MASK) {
            if self.category_rate(category).1 == 0 {
                mask |= 1 << category;
            }
        }
        mask
    }
}

/// One kernel RRL prefix key: the masked client address and family. IPv4 uses `addr[0..4]`; the rest stays zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RrlKey {
    pub addr: [u8; 16],
    /// Address family in bits 0..8. Packed into a scalar so
    /// the key has no byte-array padding for LLVM to outline as a `memset` in
    /// the packet path (a call there loses the verifier's packet ranges).
    pub tag: u32,
    pub _pad: u32,
}

/// One kernel RRL token bucket.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RrlBucket {
    /// Tokens in milli-responses ([`RRL_TOKEN_SCALE`] per response).
    pub tokens: u64,
    /// Kernel monotonic nanoseconds at the last refill.
    pub last_ns: u64,
    /// Over-limit hits since the bucket last served one, for `slip`.
    pub over_limit: u64,
    /// Fractional refill remainder in billionths of a milli-token. Consecutive
    /// hits keep the remainder instead of truncating it, so a rate below one
    /// response per millisecond still refills over time.
    pub carry: u64,
}

/// Nanoseconds in one second; refill splits idle time into whole seconds and
/// this-scale remainders.
const RRL_NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Refill one kernel RRL bucket after `idle_ns` nanoseconds.
///
/// A full window at sufficient rate refills to `capacity` and drops the
/// carried remainder. Otherwise the whole seconds and the sub-second remainder
/// are converted separately, and the numerator's remainder is carried in
/// billionths of a milli-token. A carried billionth overflows into one
/// milli-token, so no fractional refill is lost between hits.
///
/// Userspace caps a configured rate at 1_000_000 responses/s and the per-CPU
/// milli rate at 1_000_000_000; `window_ns` is at most `u32::MAX` seconds, so
/// every product below stays inside `u64`.
#[inline(always)]
pub fn rrl_refill(
    tokens: u64,
    carry: u64,
    idle_ns: u64,
    rate: u64,
    window_ns: u64,
    capacity: u64,
) -> (u64, u64) {
    // The minimum one-token burst can take several windows to refill.
    if idle_ns >= window_ns
        && (capacity > RRL_TOKEN_SCALE
            || idle_ns / RRL_NANOS_PER_SECOND >= RRL_TOKEN_SCALE
            || (window_ns / RRL_NANOS_PER_SECOND) * rate >= capacity)
    {
        return (capacity, 0);
    }
    let idle_secs = idle_ns / RRL_NANOS_PER_SECOND;
    let rem_ns = idle_ns - idle_secs * RRL_NANOS_PER_SECOND;
    let rem_scaled = rem_ns * rate;
    let rem_tokens = rem_scaled / RRL_NANOS_PER_SECOND;
    let mut added = idle_secs * rate + rem_tokens;
    let mut carry = carry + (rem_scaled - rem_tokens * RRL_NANOS_PER_SECOND);
    if carry >= RRL_NANOS_PER_SECOND {
        carry -= RRL_NANOS_PER_SECOND;
        added += 1;
    }
    (tokens.saturating_add(added).min(capacity), carry)
}

/// Per-CPU fast-path counters written by the XDP program.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XdpStats {
    /// Queries answered from the cache (`XDP_TX`, positive entry).
    pub hit: u64,
    /// Queries answered from the cache with a cached negative answer (NXDOMAIN or NODATA).
    pub negative_hit: u64,
    /// Stale replays; a subset of `hit` + `negative_hit`.
    pub stale_hit: u64,
    /// Queries whose key was absent from the cache.
    pub miss: u64,
    /// Queries passed because the entry was expired: every one in `off` mode, and
    /// only the elected refresh leader in `stale` mode.
    pub expired: u64,
    /// Packets dropped after a rewrite failed (a resize or a kernel refusal).
    pub drop: u64,
    /// Queries for which the kernel ACL built a `REFUSED` reply.
    pub acl_refused: u64,
    /// Queries the kernel ACL dropped without replying.
    pub acl_dropped: u64,
    /// Cache hits the kernel RRL dropped.
    pub rrl_dropped: u64,
    /// Cache hits the kernel RRL replayed with `TC=1`.
    pub rrl_truncated: u64,
    /// Kernel RRL over-limit verdicts recorded under `log_only` and replayed.
    pub rrl_logged: u64,
}

// Safety: each layout is `#[repr(C)]` with no padding — the size and alignment
// assertions below pin that down at compile time — so every initialized byte
// sequence of the right size is a valid value, as `aya::Pod` requires.
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for CacheKey {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for CacheValue {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for XdpRuntimeConfig {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for RrlRuntimeConfig {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for RrlKey {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for RrlBucket {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for XdpStats {}
#[cfg(all(target_os = "linux", feature = "aya"))]
unsafe impl aya::Pod for AclRuntimeConfig {}

const _: () = {
    // Literal sizes, not expressions over the constants: a pinned map keeps
    // its `value_size`, so changing `MAX_RESPONSE_SIZE` must trip a compile
    // error here and force a `CACHE_FORMAT_VERSION` bump too.
    assert!(core::mem::size_of::<CacheKey>() == 24);
    assert!(core::mem::size_of::<CacheValue>() == 528);
    assert!(core::mem::size_of::<XdpRuntimeConfig>() == 8);
    assert!(core::mem::size_of::<XdpStats>() == 88);
    assert!(core::mem::size_of::<AclRuntimeConfig>() == 4);
    assert!(core::mem::size_of::<RrlRuntimeConfig>() == 80);
    assert!(core::mem::size_of::<RrlKey>() == 24);
    assert!(core::mem::align_of::<RrlKey>() == 4);
    assert!(core::mem::size_of::<RrlBucket>() == 32);
    assert!(core::mem::align_of::<CacheKey>() == 8);
    // Pinned `DNS_CACHE` entries are read back field by field, so the field
    // order is part of the on-disk layout: a transposed pair keeps the size
    // assertions above green while reinterpreting every hit.
    assert!(core::mem::offset_of!(CacheKey, name_hash) == 0);
    assert!(core::mem::offset_of!(CacheKey, qtype_class) == 8);
    assert!(core::mem::offset_of!(CacheKey, question_len) == 12);
    assert!(core::mem::offset_of!(CacheKey, shape) == 16);
    assert!(core::mem::offset_of!(CacheKey, view_id) == 20);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, positive_milli_per_second) == 0);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, nodata_milli_per_second) == 8);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, nxdomain_milli_per_second) == 16);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, referral_milli_per_second) == 24);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, errors_milli_per_second) == 32);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, response_interval_ns) == 40);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, bytes_per_second) == 48);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, window_secs) == 56);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, slip) == 60);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, enabled) == 64);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, log_only) == 65);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, ipv4_prefix_len) == 66);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, ipv6_prefix_len) == 67);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, has_exemptions) == 68);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, unlimited_categories) == 70);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, response_epoch) == 72);
    assert!(core::mem::offset_of!(RrlRuntimeConfig, byte_epoch) == 76);
    assert!(core::mem::offset_of!(CacheValue, resp_data) == 0);
    assert!(core::mem::offset_of!(CacheValue, resp_len) == 512);
    assert!(core::mem::offset_of!(CacheValue, flags) == 514);
    assert!(core::mem::offset_of!(CacheValue, refresh_until_secs) == 516);
    assert!(core::mem::offset_of!(CacheValue, expires_at) == 520);
    assert!(core::mem::offset_of!(XdpStats, hit) == 0);
    assert!(core::mem::offset_of!(XdpStats, negative_hit) == 8);
    assert!(core::mem::offset_of!(XdpStats, stale_hit) == 16);
    assert!(core::mem::offset_of!(XdpStats, miss) == 24);
    assert!(core::mem::offset_of!(XdpStats, expired) == 32);
    assert!(core::mem::offset_of!(XdpStats, drop) == 40);
    assert!(core::mem::offset_of!(XdpStats, acl_refused) == 48);
    assert!(core::mem::offset_of!(XdpStats, acl_dropped) == 56);
    assert!(core::mem::offset_of!(XdpStats, rrl_dropped) == 64);
    assert!(core::mem::offset_of!(XdpStats, rrl_truncated) == 72);
    assert!(core::mem::offset_of!(XdpStats, rrl_logged) == 80);
    assert!(core::mem::offset_of!(RrlBucket, tokens) == 0);
    assert!(core::mem::offset_of!(RrlBucket, last_ns) == 8);
    assert!(core::mem::offset_of!(RrlBucket, over_limit) == 16);
    assert!(core::mem::offset_of!(RrlBucket, carry) == 24);
    assert!(core::mem::align_of::<CacheValue>() == 8);
    assert!(core::mem::align_of::<XdpRuntimeConfig>() == 4);
    assert!(core::mem::align_of::<XdpStats>() == 8);
    assert!(core::mem::align_of::<AclRuntimeConfig>() == 1);
    assert!(core::mem::align_of::<RrlRuntimeConfig>() == 8);
    assert!(core::mem::align_of::<RrlBucket>() == 8);
};

/// Fingerprint of everything besides struct layout that changes how pinned
/// bytes are interpreted: flag bits, RRL categories, shape and refresh enums
/// and the fixed payload width. Update this literal together with
/// `CACHE_FORMAT_VERSION` when any of these values change.
const fn pin_fnv1a(values: &[u64]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut index = 0;
    while index < values.len() {
        let bytes = values[index].to_le_bytes();
        let mut byte = 0;
        while byte < 8 {
            hash ^= bytes[byte] as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3u64);
            byte += 1;
        }
        index += 1;
    }
    hash
}

const PINNED_SEMANTICS: [u64; 22] = [
    FLAG_NEGATIVE as u64,
    FLAG_HAS_OPT as u64,
    CACHE_SHAPE_EDNS as u64,
    OPT_RR_LEN as u64,
    RRL_CATEGORY_NONE as u64,
    RRL_CATEGORY_POSITIVE as u64,
    RRL_CATEGORY_NODATA as u64,
    RRL_CATEGORY_NXDOMAIN as u64,
    RRL_CATEGORY_REFERRAL as u64,
    RRL_CATEGORY_ERROR as u64,
    RRL_BYPASS as u64,
    RRL_CATEGORY_SHIFT as u64,
    RRL_CATEGORY_MASK as u64,
    MAX_RESPONSE_SIZE as u64,
    REFRESH_MODE_OFF as u64,
    REFRESH_MODE_STALE as u64,
    ACL_DENY_ACTION_REFUSE as u64,
    ACL_DENY_ACTION_DROP as u64,
    RRL_ROW_LEN as u64,
    core::mem::size_of::<CacheKey>() as u64,
    core::mem::size_of::<CacheValue>() as u64,
    core::mem::size_of::<RrlRuntimeConfig>() as u64,
];
const _: () = assert!(
    pin_fnv1a(&PINNED_SEMANTICS) == 0xf1d7_6939_8eef_ef88,
    "pinned cache semantics changed: bump CACHE_FORMAT_VERSION and this literal"
);

/// Fold a 32-bit one's-complement sum to 16 bits and complement it.
#[inline]
pub fn fold16(mut sum: u32) -> u16 {
    sum = (sum & 0xFFFF) + (sum >> 16);
    sum = (sum & 0xFFFF) + (sum >> 16);
    let checksum = !(sum as u16);
    if checksum == 0 { 0xFFFF } else { checksum }
}

/// Incremental IPv4 header checksum update for changed length and fragment
/// words (RFC 1624 §3); a computed-zero checksum is written as `0xFFFF`.
#[inline]
pub fn ipv4_header_checksum(
    old_checksum: u16,
    old_tot_len: u16,
    new_tot_len: u16,
    old_frag_off: u16,
    new_frag_off: u16,
) -> u16 {
    let sum = (!old_checksum) as u32
        + (!old_tot_len) as u32
        + new_tot_len as u32
        + (!old_frag_off) as u32
        + new_frag_off as u32;
    fold16(sum)
}

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests {
    use super::{
        FLAG_NEGATIVE, MAX_QNAME_LABEL_LEN, OPT_RR_LEN, OPT_TYPE, QnameLabel, RRL_CATEGORY_NODATA,
        RRL_CATEGORY_NONE, RRL_CATEGORY_NXDOMAIN, RRL_CATEGORY_POSITIVE, RRL_CATEGORY_REFERRAL,
        clean_opt_payload, fold16, ipv4_header_checksum, payload_ends_with_clean_opt,
        qname_label_step, rrl_category_flag_bits, rrl_category_from_cache_flags, rrl_refill,
    };

    fn clean_opt(payload: u16) -> [u8; OPT_RR_LEN] {
        let mut opt = [0u8; OPT_RR_LEN];
        opt[1..3].copy_from_slice(&OPT_TYPE.to_be_bytes());
        opt[3..5].copy_from_slice(&payload.to_be_bytes());
        opt
    }

    #[test]
    fn clean_opt_predicate_extracts_payload_and_rejects_dirty_fields() {
        let opt = clean_opt(1232);
        assert_eq!(clean_opt_payload(&opt), Some(1232));

        let dirty: [(usize, u8); 8] = [
            (0, 1),    // non-root owner
            (2, 42),   // not OPT
            (5, 1),    // extended RCODE
            (6, 1),    // version
            (7, 0x80), // DO bit
            (8, 1),    // Z bit
            (9, 1),    // RDLEN high byte
            (10, 1),   // RDLEN low byte
        ];
        for (offset, value) in dirty {
            let mut candidate = opt;
            candidate[offset] = value;
            assert_eq!(
                clean_opt_payload(&candidate),
                None,
                "dirty byte at offset {offset} must be rejected"
            );
        }
    }

    #[test]
    fn clean_opt_trailer_check_matches_the_byte_predicate() {
        let mut bytes = [0xAAu8; 17];
        let start = bytes.len() - OPT_RR_LEN;
        bytes[start..].copy_from_slice(&clean_opt(512));
        assert!(payload_ends_with_clean_opt(&bytes));
        assert!(!payload_ends_with_clean_opt(&bytes[..OPT_RR_LEN - 1]));

        let last = bytes.len() - 1;
        bytes[last] = 1;
        assert!(!payload_ends_with_clean_opt(&bytes));
    }

    #[test]
    fn qname_label_step_walks_rfc1035_labels_and_rejects_overruns() {
        // Root at the start, and a 3-byte label ending at offset 4.
        assert_eq!(qname_label_step(0, 0, 255), QnameLabel::Root(1));
        assert_eq!(qname_label_step(3, 0, 255), QnameLabel::Label(4));

        // A length byte above 63 is a compression pointer or reserved type.
        assert_eq!(
            qname_label_step(MAX_QNAME_LABEL_LEN + 1, 0, 255),
            QnameLabel::Invalid
        );
        // The precise 255-byte boundary is accepted; one more byte is not.
        assert_eq!(qname_label_step(0, 254, 255), QnameLabel::Root(255));
        assert_eq!(qname_label_step(2, 252, 255), QnameLabel::Label(255));
        assert_eq!(qname_label_step(2, 253, 255), QnameLabel::Invalid);
        assert_eq!(qname_label_step(0, 254, 254), QnameLabel::Invalid);
    }

    #[test]
    fn category_bits_round_trip_and_keep_the_negative_flag() {
        for category in [
            RRL_CATEGORY_NONE,
            RRL_CATEGORY_POSITIVE,
            RRL_CATEGORY_NODATA,
            RRL_CATEGORY_NXDOMAIN,
            RRL_CATEGORY_REFERRAL,
        ] {
            let flags = FLAG_NEGATIVE | rrl_category_flag_bits(category);
            assert_eq!(rrl_category_from_cache_flags(flags), category);
            assert_ne!(flags & FLAG_NEGATIVE, 0);
        }
    }

    #[test]
    fn a_zero_complement_is_written_as_all_ones() {
        // A checksum of 0xFFFF in the packet means the computed complement was
        // all ones, which UDP transmits as 0xFFFF rather than 0.
        assert_eq!(fold16(0), 0xFFFF);
        assert_eq!(fold16(0xFFFF), 0xFFFF);
    }

    #[test]
    fn computed_zero_ipv4_header_checksum_is_written_as_all_ones() {
        // The incremental sum is zero before complementing, so the v4 header
        // finalizer must still write 0xFFFF through this shared helper.
        assert_eq!(ipv4_header_checksum(0xFFFF, 0xFFFF, 0, 0xFFFF, 0), 0xFFFF);
    }

    #[test]
    fn low_rate_refills_one_millisecond_hits_without_starving() {
        // 0.625 responses/s: one 1 ms interval carries 625 million billionths
        // of a milli-token, which cannot be truncated away on every hit.
        let rate = 625u64;
        let window_ns = 15 * 1_000_000_000;
        let capacity = (rate * 15).max(1000);

        let (tokens, carry) = rrl_refill(0, 0, 1_000_000, rate, window_ns, capacity);
        assert_eq!((tokens, carry), (0, 625_000_000));
        let (tokens, carry) = rrl_refill(tokens, carry, 1_000_000, rate, window_ns, capacity);
        assert_eq!((tokens, carry), (1, 250_000_000));

        // 1600 hits one millisecond apart span 1.6 s and must produce exactly
        // the 1000 milli-tokens (one response) that elapsed time earned.
        let mut tokens = 0;
        let mut carry = 0;
        for _ in 0..1600 {
            (tokens, carry) = rrl_refill(tokens, carry, 1_000_000, rate, window_ns, capacity);
        }
        assert_eq!((tokens, carry), (1000, 0));
    }

    #[test]
    fn refill_keeps_fractional_tokens_across_seconds_and_remainders() {
        let rate = 625u64;
        let window_ns = 15 * 1_000_000_000;
        let capacity = (rate * 15).max(1000);

        // 1.5 s earns 937.5 milli-tokens: 937 whole, with the half carried.
        let (tokens, carry) = rrl_refill(0, 0, 1_500_000_000, rate, window_ns, capacity);
        assert_eq!((tokens, carry), (937, 500_000_000));
        // The next 0.5 s earns another 312.5: the carried half completes a
        // token, leaving no remainder.
        let (tokens, carry) = rrl_refill(tokens, carry, 500_000_000, rate, window_ns, capacity);
        assert_eq!((tokens, carry), (1250, 0));
    }

    #[test]
    fn full_window_refill_resets_carry() {
        let rate = 625u64;
        let window_ns = 15 * 1_000_000_000;
        let capacity = (rate * 15).max(1000);

        assert_eq!(
            rrl_refill(123, 999_999_999, window_ns, rate, window_ns, capacity),
            (capacity, 0)
        );
        assert_eq!(
            rrl_refill(0, 1, window_ns * 2, rate, window_ns, capacity),
            (capacity, 0)
        );
    }

    #[test]
    fn refill_at_the_configured_caps_fits_in_u64() {
        // The largest rate and window allowed by the configuration and ABI.
        let rate = 1_000_000_000u64;
        let window_secs = u64::from(u32::MAX);
        let window_ns = window_secs * 1_000_000_000;
        let capacity = rate * window_secs;

        let (tokens, carry) = rrl_refill(0, 0, window_ns - 1, rate, window_ns, capacity);
        assert_eq!(tokens, window_secs.saturating_sub(1) * rate + 999_999_999);
        assert_eq!(carry, 0);

        // A full bucket stays clamped to capacity even after another second.
        let (tokens, carry) = rrl_refill(capacity, 0, 1_000_000_000, rate, window_ns, capacity);
        assert_eq!((tokens, carry), (capacity, 0));
    }
}
