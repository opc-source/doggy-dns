//! DNS question parsing and cached-reply writing.
//!
//! The cache stages share the parser and replay code; the ACL stage shares the
//! header length and flag constants. They stay here so no stage carries another
//! stage's verifier budget.

use crate::protocol::{COPY_CHUNK, copy_chunk, read_u16_be, write_u16_be};
use aya_ebpf::helpers::bpf_xdp_adjust_tail;
use aya_ebpf::programs::XdpContext;
use doggy_dns_xdp_abi::{
    BYTE_HIGHS, BYTE_ONES, CacheValue, FNV_OFFSET_BASIS, MAX_RESPONSE_SIZE, OPT_RR_LEN, OPT_TYPE,
    fnv1a_word, lower_word,
};

// A QNAME is at most 255 bytes on the wire, including the root label.
pub(crate) const MAX_QNAME_LEN: usize = 255;
pub(crate) const DNS_HDR_LEN: usize = 12;
// The only class this server owns data for; other classes are passed to
// userspace, which answers REFUSED.
pub(crate) const DNS_CLASS_IN: u16 = 1;
// Zone transfers are refused before the authority chain in userspace.
pub(crate) const DNS_TYPE_IXFR: u16 = 251;
pub(crate) const DNS_TYPE_AXFR: u16 = 252;
// The shortest possible cached reply: header, a one-byte QNAME (the root) and
// QTYPE/QCLASS. Entries below this are diagnosed as poisoned before the
// resize; the tail copy guards its whole-chunk writes on its own.
pub(crate) const MIN_CACHED_LEN: usize = DNS_HDR_LEN + 1 + 4;
// The longest a plain query can be: header, a maximum QNAME and QTYPE/QCLASS.
// A longer claimed payload carries sections a `TC=1` or `REFUSED` reply clears
// without accounting for their bytes.
pub(crate) const MAX_PLAIN_QUERY_LEN: usize = DNS_HDR_LEN + MAX_QNAME_LEN + 4;
// Client-owned header bits: recursion desired and checking disabled. Every hit
// echoes the live query's values; neither bit is part of the cache key.
pub(crate) const DNS_FLAG_RD: u16 = 0x0100;
pub(crate) const DNS_FLAG_CD: u16 = 0x0010;
pub(crate) const DNS_FLAG_TC: u16 = 0x0200;
// Query/response bit, and the opcode field's position and mask.
pub(crate) const DNS_FLAG_QR: u16 = 0x8000;
pub(crate) const DNS_OPCODE_SHIFT: u16 = 11;
pub(crate) const DNS_OPCODE_MASK: u16 = 0x7800;

/// Index of the first zero byte in the word `zeros` was computed from, or 8 if
/// there is none.
///
/// Only called for the block that holds the root label, so the scan runs once
/// per packet rather than once per word. `zeros` is the SWAR mask whose lowest
/// set bit is that byte's high bit; borrows only propagate upwards, so the
/// lowest flagged byte is always a true zero.
#[inline(always)]
fn zero_index(zeros: u64) -> usize {
    (zeros.trailing_zeros() / 8) as usize
}

/// Inlined into each cache program: as a subprogram the compiler passes
/// `data_end` across the call and then truncates it, which the verifier
/// rejects as `pkt_end` arithmetic.
#[inline(always)]
pub(crate) fn parse_dns_question(
    ctx: &XdpContext,
    dns_offset: usize,
) -> Option<(u64, u16, u16, usize)> {
    let data = ctx.data();
    let end = ctx.data_end();
    // The QNAME is hashed as its wire bytes (length-prefixed labels,
    // lowercased, root label's zero included) zero-padded to a whole 8-byte
    // word and folded in one little-endian u64 at a time — the same shape as
    // `fnv1a_64` in the userspace key builder. Besides running one multiply
    // per eight bytes instead of one per byte, a word read needs a single
    // bounds check instead of one per byte.
    let mut hash = FNV_OFFSET_BASIS;
    let mut pos = dns_offset + DNS_HDR_LEN;
    let mut name_len = 0usize;

    loop {
        if name_len >= MAX_QNAME_LEN {
            return None;
        }
        let cur = data + pos;
        if cur + 8 <= end {
            // Safety: the comparison above proves eight readable bytes.
            // A plain deref, not `read_unaligned`: LLVM spills the latter
            // into eight byte loads, while the verifier accepts unaligned
            // packet accesses and emits one `ldxdw`.
            let word = unsafe { *(cur as *const u64) };
            let zeros = word.wrapping_sub(BYTE_ONES) & !word & BYTE_HIGHS;
            if zeros == 0 {
                hash = fnv1a_word(hash, lower_word(word));
                pos += 8;
                name_len += 8;
                continue;
            }
            // This block holds the root label: keep the bytes up to the
            // terminator and drop everything after it, which is the zero
            // padding the userspace side hashes.
            let consumed = zero_index(zeros) + 1;
            // The terminator can sit up to seven bytes past the top-of-loop
            // check, so the block path is the one place a name past the wire
            // limit would slip through: bound the post-block length here.
            if name_len + consumed > MAX_QNAME_LEN {
                return None;
            }
            let first = zeros & zeros.wrapping_neg();
            hash = fnv1a_word(hash, lower_word(word) & (first - 1));
            pos += consumed;
            name_len += consumed;
            break;
        }
        // Fewer than eight bytes remain in the frame: assemble the same
        // little-endian word one byte at a time.
        let mut word = 0u64;
        let mut i = 0usize;
        let mut terminated = false;
        while i < 8 {
            if name_len >= MAX_QNAME_LEN {
                return None;
            }
            let p = data + pos;
            if p + 2 > end {
                return None;
            }
            let byte = unsafe { *(p as *const u8) };
            word |= (byte.to_ascii_lowercase() as u64) << (i * 8);
            pos += 1;
            name_len += 1;
            i += 1;
            if byte == 0 {
                terminated = true;
                break;
            }
        }
        if !terminated {
            return None;
        }
        hash = fnv1a_word(hash, word);
        break;
    }

    // Validate the label structure the zero scan deliberately skipped: reject
    // compression pointers/reserved label types and labels that overrun the
    // scanned name. A label carrying an embedded zero was cut short by the
    // scan and fails `off + label_len > name_len`, so such binary names bypass
    // the cache too (userspace applies the same check before caching).
    let mut check_pos = dns_offset + DNS_HDR_LEN;
    let mut checked = 0usize;
    loop {
        if checked >= MAX_QNAME_LEN || checked >= name_len {
            return None;
        }
        let p = data + check_pos;
        if p + 2 > end {
            return None;
        }
        let label_len = unsafe { *(p as *const u8) } as usize;
        check_pos += 1;
        checked += 1;
        if label_len == 0 {
            if checked != name_len {
                return None;
            }
            break;
        }
        if label_len > 63 || checked + label_len > name_len {
            return None;
        }
        check_pos += label_len;
        checked += label_len;
    }

    // QTYPE follows the QNAME (pos is already past the root label). Read both
    // fields byte-by-byte to avoid misaligned reads.
    let q_ptr = data + pos;
    if q_ptr + 4 > end {
        return None;
    }
    let q_ptr = q_ptr as *const u8;
    let qtype = read_u16_be(q_ptr, 0);
    let qclass = read_u16_be(q_ptr, 2);

    // Length of the question section itself (QNAME + QTYPE + QCLASS), which
    // starts right after the DNS header. `name_len` counts the QNAME's wire
    // bytes, so this stays a bounded scalar instead of a pointer difference.
    let question_len = name_len + 4;

    Some((hash, qtype, qclass, question_len))
}

/// Parse the single OPT RR that follows the question and return its CLASS (the
/// requestor's UDP payload size).
///
/// Only a clean OPT is cacheable: root owner name, version 0, extended RCODE 0,
/// no flags (DO and every Z bit clear) and no options. Its echoed reply is then
/// the same 11 bytes for every client apart from the payload size, which the
/// replay patches from the live query. Anything else stays on the userspace
/// path.
#[inline(always)]
pub(crate) fn parse_clean_opt(ctx: &XdpContext, opt_offset: usize) -> Option<u16> {
    let data = ctx.data();
    let end = ctx.data_end();
    let p = data + opt_offset;
    if p + OPT_RR_LEN > end {
        return None;
    }
    let opt = p as *const u8;
    // Safety: the bound above proves eleven readable bytes.
    if unsafe { *(opt) } != 0 {
        return None;
    }
    if read_u16_be(opt, 1) != OPT_TYPE {
        return None;
    }
    let payload = read_u16_be(opt, 3);
    // TTL: extended RCODE (1 byte) and version (1 byte), then the flags.
    if read_u16_be(opt, 5) != 0 || read_u16_be(opt, 7) != 0 {
        return None;
    }
    // RDLEN: no options.
    if read_u16_be(opt, 9) != 0 {
        return None;
    }
    Some(payload)
}

/// Patch the replayed reply's trailing OPT for the live client.
///
/// The stored OPT is the last [`OPT_RR_LEN`] bytes of the reply, and the cache
/// write admitted it only when it is clean (root owner, version 0, every TTL
/// and RDLEN byte zero), so its CLASS is the only client-specific field. Only
/// those two bytes are written here.
///
/// `opt_offset` is the OPT's offset from `dns`, passed in as its own scalar and
/// this function is deliberately not inlined: `opt_offset` is `resp_len - 11`, and
/// letting LLVM fold the caller's `dns + resp_len` expression into the writes
/// turns them into negative offsets from an upper-bounded packet pointer,
/// which the verifier rejects.
#[inline(never)]
pub(crate) fn patch_replayed_opt(
    dns: usize,
    end: usize,
    opt_offset: usize,
    payload: u16,
) -> Result<(), ()> {
    let opt = dns + opt_offset;
    if opt + OPT_RR_LEN > end {
        return Err(());
    }
    let opt = opt as *mut u8;
    write_u16_be(opt, 3, payload);
    Ok(())
}

/// Rewrite a cached reply as an empty `TC=1` answer for a `slip` verdict.
///
/// The frame has already been resized to header plus question, and the
/// question bytes are the live query's own. Only the header words change:
/// RD/CD come from the query, TC is set, and every section count except
/// QDCOUNT is cleared. AA/RA/RCODE stay with the cached reply, matching the
/// userspace `emit_truncated` shape.
#[inline(always)]
pub(crate) fn write_truncated_reply(
    dns: usize,
    end: usize,
    entry: &CacheValue,
    query_flags: u16,
    has_opt: bool,
) -> Result<(), ()> {
    if dns + DNS_HDR_LEN > end {
        return Err(());
    }
    let src = entry.resp_data.as_ptr();
    let client_bits = DNS_FLAG_RD | DNS_FLAG_CD;
    let flags = (read_u16_be(src, 2) & !client_bits) | (query_flags & client_bits) | DNS_FLAG_TC;
    let header = dns as *mut u8;
    write_u16_be(header, 2, flags);
    write_u16_be(header, 6, 0);
    write_u16_be(header, 8, 0);
    // The live query's clean OPT bytes stay after the question; only the count
    // has to publish them.
    write_u16_be(header, 10, if has_opt { 1 } else { 0 });
    Ok(())
}

/// Shrink the frame to header plus question and write the `TC=1` header.
///
/// Shared by the IPv4 and IPv6 cache stages: only the header swap and, for
/// IPv6, the checksum tail call after this differ. `Ok(None)` means the resize
/// to the truncated length failed, so the caller drops and counts an RRL drop;
/// `Err` means the header write failed after the resize, so the frame can no
/// longer be passed on and the caller propagates the drop.
///
/// Inlined because passing `data_end` into a real subprogram truncates it and
/// the verifier rejects the resulting `pkt_end` arithmetic.
#[inline(always)]
pub(crate) fn prepare_truncated_reply(
    ctx: &XdpContext,
    dns_offset: usize,
    current_dns_len: usize,
    question_len: usize,
    entry: &CacheValue,
    query_flags: u16,
    has_opt: bool,
) -> Result<Option<usize>, ()> {
    let opt_len = if has_opt { OPT_RR_LEN } else { 0 };
    let truncated_len = DNS_HDR_LEN + question_len + opt_len;
    let delta = truncated_len as i32 - current_dns_len as i32;
    if unsafe { bpf_xdp_adjust_tail(ctx.ctx, delta) } != 0 {
        return Ok(None);
    }
    let data = ctx.data();
    let end = ctx.data_end();
    let dns = data + dns_offset;
    write_truncated_reply(dns, end, entry, query_flags, has_opt)?;
    Ok(Some(truncated_len))
}

/// Copy a cached reply into the packet, keeping the query's transaction id
/// and question section intact.
///
/// The cache key hashes lowercased wire bytes, so a hit matches any 0x20 case
/// of the name — and hash equality means the cached question has exactly the
/// incoming `question_len` wire bytes. Only the cached header words (minus the
/// id at offset 0) and the tail after the question are copied; the question
/// itself is left as the query wrote it, so a case-validating client sees its
/// own case echoed back. `bpf_xdp_adjust_tail` preserves the front of the
/// frame, so the incoming question is still there after the resize.
///
/// The tail copy runs in [`COPY_CHUNK`]-sized pieces, each guarded by a
/// `p + COPY_CHUNK > end` comparison. The constant addend is what makes the
/// guard useful to the verifier: it derives a packet range from the pointer's
/// fixed offset, and a chunk larger than one byte keeps the compiler from
/// folding the comparison into the rangeless `p >= end` form. The caller must
/// therefore leave a `COPY_CHUNK` of headroom past the question, so a tail
/// shorter than one piece is still written by that same constant-sized copy.
#[inline(always)]
pub(crate) fn write_cached_reply(
    dns: usize,
    end: usize,
    entry: &CacheValue,
    resp_len: usize,
    question_len: usize,
    query_flags: u16,
) -> Result<(), ()> {
    // Verifier bound only: the poisoned-entry case is diagnosed and passed
    // before the resize, and reaching this point means the frame was resized
    // and must be answered or dropped.
    if resp_len < MIN_CACHED_LEN || resp_len > MAX_RESPONSE_SIZE {
        return Err(());
    }

    // A constant offset keeps the packet register's id, so the range proven
    // by this comparison also covers every header-word access below. The tail
    // copy proves its own range in constant-sized chunks: a variable-length
    // `dns + resp_len` check here would let LLVM delete those chunk guards
    // without giving the verifier a range it can use.
    if dns + DNS_HDR_LEN > end {
        return Err(());
    }

    let src = entry.resp_data.as_ptr();
    // Copy the cached header words, but not offset 0: the incoming query's
    // transaction id is already there and must survive the replay. RD and CD
    // are overlaid from the live query; AA/RA/AD/RCODE and the counts stay
    // with the cached reply.
    //
    // Byte-wise on purpose: wide moves here were tried and the verifier's
    // state exploration went over its 1,000,000-instruction budget (the tail
    // copy loop below is already near it), so the program failed to load.
    let client_bits = DNS_FLAG_RD | DNS_FLAG_CD;
    let flags = (read_u16_be(src, 2) & !client_bits) | (query_flags & client_bits);
    write_u16_be(dns as *mut u8, 2, flags);
    write_u16_be(dns as *mut u8, 4, read_u16_be(src, 4));
    write_u16_be(dns as *mut u8, 6, read_u16_be(src, 6));
    write_u16_be(dns as *mut u8, 8, read_u16_be(src, 8));
    write_u16_be(dns as *mut u8, 10, read_u16_be(src, 10));

    // [DNS_HDR_LEN, DNS_HDR_LEN + question_len) is the incoming question:
    // leave it untouched, case intact. A reply without a tail (a NODATA
    // without an SOA, or an NXDOMAIN that carried none) ends exactly there.
    let s = DNS_HDR_LEN + question_len;
    if resp_len <= s {
        return Ok(());
    }
    let tail_len = resp_len - s;

    // Copy the leading chunk so that the loop below is aligned to it and ends
    // exactly at resp_len. `tail_len >= 1` here, so a full chunk is always
    // available even when the tail is shorter than one: the caller resized the
    // frame with a `COPY_CHUNK` of headroom, and the bytes past `resp_len` land
    // in it as padding. One constant-sized write serves both the leading chunk
    // and every loop iteration. A per-byte loop would instead compare a packet
    // pointer against `data_end` with `>=`, which LLVM folds to the rangeless
    // `p >= end` form and some verifiers reject.
    let lead = tail_len & (COPY_CHUNK - 1);
    if lead != 0 {
        if dns + s + COPY_CHUNK > end {
            return Err(());
        }
        copy_chunk(dns + s, src, s);
    }
    let mut i = s + lead;
    while i < resp_len {
        let p = dns + i;
        if p + COPY_CHUNK > end {
            return Err(());
        }
        copy_chunk(p, src, i);
        i += COPY_CHUNK;
    }

    Ok(())
}
