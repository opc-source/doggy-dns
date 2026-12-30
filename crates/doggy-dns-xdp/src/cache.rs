use std::collections::HashSet;
use std::mem::MaybeUninit;
use std::slice;

use crate::types::CacheKey;
use doggy_dns_xdp_abi::{FNV_OFFSET_BASIS, fnv1a_word};
use hickory_proto::rr::Name;

/// FNV-1a 64-bit hash over zero-padded little-endian words.
///
/// The input is padded with zero bytes to a multiple of eight and hashed one
/// little-endian `u64` word at a time: `hash = (hash ^ word) * prime`. That is
/// one multiply per eight bytes instead of one per byte, and it is the only
/// shape the eBPF side can mirror with a fixed number of instructions.
///
/// `fnv1a_64(b"a")` still equals the classic byte-wise FNV-1a of `"a"`: a
/// single byte is a single word whose value is the byte.
pub fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    let (chunks, tail) = data.as_chunks::<8>();
    for chunk in chunks {
        hash = fnv1a_word(hash, u64::from_le_bytes(*chunk));
    }
    if !tail.is_empty() {
        let mut padded = [0u8; 8];
        padded[..tail.len()].copy_from_slice(tail);
        hash = fnv1a_word(hash, u64::from_le_bytes(padded));
    }
    hash
}

/// Hash of the lowercased wire form of `name` (FNV-1a 64).
///
/// The name is encoded in wire form — each label prefixed with its length and
/// terminated by the root label — with the label bytes lowercased for
/// case-insensitive matching. The eBPF parser hashes the packet's QNAME bytes
/// exactly the same way, eight at a time; the length prefixes keep the
/// encoding injective, so `ab.c` and `a.bc` hash differently.
pub fn name_hash(name: &Name) -> u64 {
    hash_wire_name(name).0
}

/// Hash and encoded length of the lowercased wire form of `name`.
///
/// The key needs both, and they have to come from the same encoding pass:
/// `Name::len()` counts one byte per label plus the label bytes but not the
/// root label's terminator, so it is not the wire length.
fn hash_wire_name(name: &Name) -> (u64, usize) {
    // hickory bounds the encoded length on both construction paths: appends go
    // through `extend_name`, which rejects anything past `Name::MAX_LENGTH`
    // (255, terminator included), and wire parsing rejects a name once its
    // encoded length reaches 255. The wire form below therefore always fits:
    // no allocation, no length check.
    //
    // Uninitialised on purpose: zeroing ~256 bytes costs more than the hash
    // itself on short names, and every byte below `pos` is written before
    // `fnv1a_64` reads the slice.
    let mut storage = MaybeUninit::<[u8; Name::MAX_LENGTH + 2]>::uninit();
    let wire = storage.as_mut_ptr().cast::<u8>();
    let mut pos = 0;
    for label in name.iter() {
        unsafe { *wire.add(pos) = label.len() as u8 };
        pos += 1;
        // Lowercase fused into the copy: one pass. A separate SWAR fold over
        // the assembled wire measured ~28% slower on short names (two passes
        // plus per-label memcpy), so the byte loop stays.
        for &byte in label {
            unsafe { *wire.add(pos) = byte.to_ascii_lowercase() };
            pos += 1;
        }
    }
    // Root label's zero byte, part of the hashed stream.
    unsafe { *wire.add(pos) = 0 };
    pos += 1;

    // Any break of the bound would be a hickory invariant change, not a bad
    // caller: fail loudly in tests instead of writing past `storage`.
    debug_assert!(pos <= Name::MAX_LENGTH, "wire name {pos} bytes");

    // Safety: bytes `0..pos` are all initialised above, `pos <= Name::MAX_LENGTH`
    // by the invariant just asserted, and `storage` outlives the borrow.
    let wire = unsafe { slice::from_raw_parts(wire, pos) };
    (fnv1a_64(wire), pos)
}

/// Build a [`CacheKey`] from DNS question name, type, class, shape and view.
///
/// The name goes through [`name_hash`], so keys hash the lowercased wire form
/// exactly as the eBPF parser does. `question_len` carries the question's wire
/// length, which the eBPF side counts while parsing; see [`CacheKey`] for why.
/// `shape` is `0` for a plain request or
/// [`CACHE_SHAPE_EDNS`](doggy_dns_xdp_abi::CACHE_SHAPE_EDNS) when the question
/// carried one clean OPT RR, so the two reply shapes never share an entry.
/// `view_id` is the selected view (`0` for `default`), so two clients in
/// different views never share an entry either.
pub fn make_cache_key(name: &Name, qtype: u16, qclass: u16, shape: u32, view_id: u32) -> CacheKey {
    let (name_hash, qname_len) = hash_wire_name(name);
    CacheKey {
        name_hash,
        qtype_class: ((qtype as u32) << 16) | (qclass as u32),
        // The question is the QNAME plus QTYPE and QCLASS.
        question_len: (qname_len + 4) as u32,
        shape,
        view_id,
    }
}

/// Name (all qtypes) plus requested qtypes for a per-name purge.
#[derive(Debug)]
pub struct PurgeFilter {
    pub name_hashes: HashSet<u64>,
    pub qtypes: HashSet<u16>,
}

/// Whether `key` names one of the filtered names with one of the filtered types.
///
/// The query class is deliberately ignored: a purge for `A IN` also drops a
/// stale `A CH` entry for the same name, since the class does not change what
/// the entry holds.
pub fn matches_filter(key: &CacheKey, filter: &PurgeFilter) -> bool {
    filter.name_hashes.contains(&key.name_hash)
        && filter.qtypes.contains(&((key.qtype_class >> 16) as u16))
}

// ---------------------------------------------------------------------------
// Bounded non-overwriting insert loop
//
// The retry policy is pure so the conflict path can be tested without a kernel
// map; `cache::bpf_map` supplies the aya-backed map operations.
// ---------------------------------------------------------------------------

/// Total `BPF_NOEXIST` attempts an insert makes before giving up.
#[cfg(any(target_os = "linux", test))]
pub(crate) const INSERT_MAX_ATTEMPTS: u32 = 3;

/// Outcome of one `BPF_NOEXIST` attempt in [`insert_with_retry`].
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InsertAttempt<E> {
    /// The key was written.
    Written,
    /// The key already existed (`EEXIST`).
    Exists,
    /// The map failed for another reason.
    Failed(E),
}

/// Outcome of [`insert_with_retry`].
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InsertOutcome<E> {
    /// The entry was written.
    Written,
    /// Every attempt found a live element; the last conflict was left in place
    /// so a concurrent writer's fresh value is not retired for nothing. The
    /// caller treats the write as best-effort and keeps the existing value.
    Contested,
    /// A map operation failed with an error other than an insert conflict or a
    /// benign absence.
    Map(E),
}

/// Run the bounded `BPF_NOEXIST -> retire -> yield -> retry` loop with injected
/// map operations.
///
/// A conflict retires the existing element and retries, so a live value is
/// never overwritten in place. Once [`INSERT_MAX_ATTEMPTS`] attempts have all
/// conflicted, the existing element is left alone and
/// [`InsertOutcome::Contested`] is returned: the loop always terminates.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn insert_with_retry<S, E>(
    state: &mut S,
    mut insert: impl FnMut(&mut S) -> InsertAttempt<E>,
    mut remove: impl FnMut(&mut S) -> Result<(), E>,
    mut yield_now: impl FnMut(),
) -> InsertOutcome<E> {
    let mut attempts = 1;
    loop {
        match insert(state) {
            InsertAttempt::Written => return InsertOutcome::Written,
            InsertAttempt::Failed(error) => return InsertOutcome::Map(error),
            InsertAttempt::Exists => {
                if attempts >= INSERT_MAX_ATTEMPTS {
                    return InsertOutcome::Contested;
                }
                attempts += 1;
                if let Err(error) = remove(state) {
                    return InsertOutcome::Map(error);
                }
                // Let the concurrent winner finish so one writer does not
                // keep retiring the other's fresh value.
                yield_now();
            }
        }
    }
}

#[cfg(test)]
mod insert_retry_tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TestError {
        Insert,
        Remove,
    }

    #[test]
    fn insert_success_writes_once_without_retiring() {
        let mut state = 0u32;
        let mut removals = 0u32;
        let result = insert_with_retry(
            &mut state,
            |attempts| {
                *attempts += 1;
                InsertAttempt::<TestError>::Written
            },
            |_| {
                removals += 1;
                Ok(())
            },
            || panic!("a successful insert must not yield"),
        );
        assert_eq!(result, InsertOutcome::<TestError>::Written);
        assert_eq!(removals, 0);
    }

    #[test]
    fn insert_retries_conflicts_then_succeeds() {
        let mut puts = 0u32;
        let mut removals = 0u32;
        let mut yields = 0u32;
        let result = insert_with_retry(
            &mut puts,
            |puts| {
                *puts += 1;
                if *puts < 3 {
                    InsertAttempt::Exists
                } else {
                    InsertAttempt::<TestError>::Written
                }
            },
            |_| {
                removals += 1;
                Ok(())
            },
            || yields += 1,
        );
        assert_eq!(result, InsertOutcome::<TestError>::Written);
        assert_eq!((puts, removals, yields), (3, 2, 2));
    }

    #[test]
    fn insert_gives_up_after_the_attempt_budget_and_keeps_the_last_value() {
        let mut puts = 0u32;
        let mut removals = 0u32;
        let mut yields = 0u32;
        let result = insert_with_retry(
            &mut puts,
            |puts| {
                *puts += 1;
                InsertAttempt::<TestError>::Exists
            },
            |_| {
                removals += 1;
                Ok(())
            },
            || yields += 1,
        );
        assert_eq!(result, InsertOutcome::<TestError>::Contested);
        // The final conflict is not retired: a live value stays in the map.
        assert_eq!(
            (puts, removals, yields),
            (
                INSERT_MAX_ATTEMPTS,
                INSERT_MAX_ATTEMPTS - 1,
                INSERT_MAX_ATTEMPTS - 1
            )
        );
    }

    #[test]
    fn insert_propagates_map_errors_without_retrying() {
        let mut puts = 0u32;
        let mut removals = 0u32;
        let mut yields = 0u32;
        let result = insert_with_retry(
            &mut puts,
            |puts| {
                *puts += 1;
                InsertAttempt::Failed(TestError::Insert)
            },
            |_| {
                removals += 1;
                Ok(())
            },
            || yields += 1,
        );
        assert_eq!(result, InsertOutcome::Map(TestError::Insert));
        assert_eq!((puts, removals, yields), (1, 0, 0));

        let mut puts = 0u32;
        let result = insert_with_retry(
            &mut puts,
            |puts| {
                *puts += 1;
                InsertAttempt::<TestError>::Exists
            },
            |_| Err(TestError::Remove),
            || yields += 1,
        );
        assert_eq!(result, InsertOutcome::Map(TestError::Remove));
        assert_eq!((puts, yields), (1, 0));
    }
}

// ---------------------------------------------------------------------------
// Linux-only: BPF map wrapper and kernel-monotonic clock helper
//
// Lives in a gated submodule so `aya` code never needs item-level cfg
// attributes, and the key-hashing code above builds on every platform.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub mod bpf_map;
#[cfg(target_os = "linux")]
pub use bpf_map::{DnsCacheMap, now_ktime_ns};
