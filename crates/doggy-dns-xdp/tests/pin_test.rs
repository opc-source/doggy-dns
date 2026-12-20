//! Rules for the pinned `DNS_CACHE` map path and for reusing a map that
//! already exists.
//!
//! These live in the cross-platform `pin` module rather than inside the
//! Linux-only `program` module so the rules themselves can be tested on any
//! host; `program.rs` only feeds them what `aya` reports about a real map.

#![allow(clippy::disallowed_methods)]

use doggy_dns_xdp::pin::{
    CACHE_FORMAT_VERSION, CacheShapeMismatch, PinnedCacheShape, cache_shape_mismatch,
    declared_cache_shape, stale_pin_paths, versioned_pin_path,
};
use doggy_dns_xdp::types::{CacheKey, CacheValue};

/// The pin path carries the cache format version, so a `CacheValue` layout or
/// flag-semantics change makes the next start create a fresh map instead of
/// handing the new program entries written under the old format.
///
/// The separator is an underscore, not a dot: bpffs refuses to pin an object
/// whose name contains a dot, and the loader would fail with `EPERM` at
/// startup (`BPF_OBJ_PIN failed: Operation not permitted`).
#[test]
fn pin_path_carries_the_cache_format_version() {
    assert_eq!(
        versioned_pin_path("/sys/fs/bpf/doggy-dns/dns_cache"),
        format!("/sys/fs/bpf/doggy-dns/dns_cache_v{CACHE_FORMAT_VERSION}")
    );
}

/// The version suffix is only safe while it adds no character bpffs rejects,
/// and the path it returns stays pinnable for a path that already is.
#[test]
fn pin_path_stays_pinnable() {
    let versioned = versioned_pin_path("/sys/fs/bpf/doggy-dns/dns_cache");
    assert!(
        !versioned.contains('.'),
        "bpffs will not pin a name containing a dot: {versioned}"
    );
    assert!(
        versioned.starts_with("/sys/fs/bpf/"),
        "the version suffix must not move the path out of bpffs: {versioned}"
    );
}

/// Keep this expectation independent of the ABI constant. Older pins can
/// contain unclassified resolver and overlay answers with the same layout.
#[test]
fn cache_format_version_matches_the_entry_layout() {
    assert_eq!(CACHE_FORMAT_VERSION, 4);
}

/// The shape a pinned map must have to be reusable is the shape this build's
/// own structs declare, with the configured capacity on top.
#[test]
fn declared_shape_comes_from_the_shared_structs() {
    let declared = declared_cache_shape(4096);
    assert_eq!(declared.key_size, size_of::<CacheKey>() as u32);
    assert_eq!(declared.value_size, size_of::<CacheValue>() as u32);
    assert_eq!(declared.max_entries, 4096);
}

/// A map that matches on every count is reusable, which is the ordinary
/// restart case.
#[test]
fn matching_shape_reports_no_mismatch() {
    let declared = declared_cache_shape(1024);
    let pinned = PinnedCacheShape {
        is_lru_hash: true,
        key_size: declared.key_size,
        value_size: declared.value_size,
        max_entries: declared.max_entries,
    };
    assert!(cache_shape_mismatch(&pinned, &declared).is_empty());
}

/// Every way a pinned map can fail to fit this build has to be named, because
/// the loader only warns: an operator reading the log must learn which number
/// stopped matching and that the configured capacity therefore did not take
/// effect.
#[test]
fn mismatches_name_the_field_that_stops_matching() {
    let declared = declared_cache_shape(1024);

    let wrong_type = PinnedCacheShape {
        is_lru_hash: false,
        key_size: declared.key_size,
        value_size: declared.value_size,
        max_entries: declared.max_entries,
    };
    assert_eq!(
        cache_shape_mismatch(&wrong_type, &declared),
        vec![CacheShapeMismatch::NotLruHash]
    );

    let wrong_key = PinnedCacheShape {
        is_lru_hash: true,
        key_size: declared.key_size + 8,
        value_size: declared.value_size,
        max_entries: declared.max_entries,
    };
    assert_eq!(
        cache_shape_mismatch(&wrong_key, &declared),
        vec![CacheShapeMismatch::KeySize {
            actual: declared.key_size + 8,
            expected: declared.key_size,
        }]
    );

    let wrong_value = PinnedCacheShape {
        is_lru_hash: true,
        key_size: declared.key_size,
        value_size: 999,
        max_entries: declared.max_entries,
    };
    assert_eq!(
        cache_shape_mismatch(&wrong_value, &declared),
        vec![CacheShapeMismatch::ValueSize {
            actual: 999,
            expected: declared.value_size,
        }]
    );

    let wrong_capacity = PinnedCacheShape {
        is_lru_hash: true,
        key_size: declared.key_size,
        value_size: declared.value_size,
        max_entries: 64,
    };
    assert_eq!(
        cache_shape_mismatch(&wrong_capacity, &declared),
        vec![CacheShapeMismatch::MaxEntries {
            actual: 64,
            expected: 1024,
        }]
    );
}

/// Several differences at once are all reported, in the fixed order
/// type, key size, value size, capacity, so the log is stable across runs
/// rather than depending on which check happened to be written first.
#[test]
fn every_mismatch_is_listed_in_a_fixed_order() {
    let declared = declared_cache_shape(1024);
    let pinned = PinnedCacheShape {
        is_lru_hash: false,
        key_size: declared.key_size + 1,
        value_size: declared.value_size + 1,
        max_entries: declared.max_entries - 1,
    };
    assert_eq!(
        cache_shape_mismatch(&pinned, &declared),
        vec![
            CacheShapeMismatch::NotLruHash,
            CacheShapeMismatch::KeySize {
                actual: declared.key_size + 1,
                expected: declared.key_size,
            },
            CacheShapeMismatch::ValueSize {
                actual: declared.value_size + 1,
                expected: declared.value_size,
            },
            CacheShapeMismatch::MaxEntries {
                actual: declared.max_entries - 1,
                expected: declared.max_entries,
            },
        ]
    );
}

#[test]
fn stale_pin_paths_lists_older_versions_only() {
    let dir = std::env::temp_dir().join(format!(
        "doggy-dns-pin-test-{}-{}",
        std::process::id(),
        CACHE_FORMAT_VERSION
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let base = dir.join("dns_cache");
    let current = dir.join(format!("dns_cache_v{CACHE_FORMAT_VERSION}"));
    let older = dir.join(format!(
        "dns_cache_v{}",
        CACHE_FORMAT_VERSION.saturating_sub(1)
    ));
    let unrelated = dir.join("other_map_v1");
    std::fs::write(&current, b"").expect("write current");
    std::fs::write(&older, b"").expect("write older");
    std::fs::write(&unrelated, b"").expect("write unrelated");

    assert_eq!(
        stale_pin_paths(&dir, base.to_str().expect("path"), &current),
        vec![older],
        "the configured pin path is a full path, not a bare file name"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
