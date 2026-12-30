use super::*;

fn key(slot: Slot) -> CacheKey {
    CacheKey {
        owner: Owner {
            view: 1,
            epoch: 3,
            name: LowerName::from(
                hickory_proto::rr::Name::from_ascii("host.test.").expect("valid name"),
            ),
        },
        slot,
    }
}

fn entry() -> CachedEntry {
    CachedEntry::new(
        CachedValue::Positive {
            answers: Arc::from([]),
            additionals: Arc::from([]),
        },
        Duration::from_secs(60),
        Instant::now(),
    )
}

const A: Slot = Slot::Typed(RecordType::A);
const AAAA: Slot = Slot::Typed(RecordType::AAAA);
const NX: Slot = Slot::NxDomain;

fn check_index(cache: &BoundedCache) {
    let mut bytes = 0;
    let mut slots = 0;
    for (owner, state) in &cache.owners {
        assert!(state.readers > 0 || !state.slots.is_empty());
        for (&slot, &revision) in &state.slots {
            let entry = cache
                .peek(&CacheKey {
                    owner: owner.clone(),
                    slot,
                })
                .expect("indexed entry");
            assert_eq!(entry.revision, revision);
            bytes += entry.bytes;
            slots += 1;
        }
    }
    assert_eq!(cache.len(), slots);
    assert_eq!(cache.bytes(), bytes);
    assert!(slots <= cache.max_entries && bytes <= cache.max_bytes);
    let mut per_epoch = HashMap::new();
    for (key, entry) in cache.map.iter() {
        epoch_add(&mut per_epoch, key.owner.epoch, entry.bytes);
    }
    assert_eq!(cache.epoch_stats, per_epoch);
}

#[test]
fn newest_serial_wins_in_every_completion_order() {
    for capacity in [1, 4] {
        for start in [7_u32, u32::MAX - 1] {
            for results in [[A, NX, AAAA], [NX, A, NX], [A, AAAA, NX], [NX, NX, A]] {
                for order in [
                    [0, 1, 2],
                    [0, 2, 1],
                    [1, 0, 2],
                    [1, 2, 0],
                    [2, 0, 1],
                    [2, 1, 0],
                ] {
                    let mut cache = BoundedCache::new(capacity, usize::MAX);
                    for index in order {
                        cache.commit(
                            key(results[index]),
                            start.wrapping_add(index as u32),
                            None,
                            Some(entry()),
                        );
                        check_index(&cache);
                    }
                    assert_eq!(cache.len(), 1);
                    assert!(cache.peek(&key(results[2])).is_some());
                    assert_eq!(
                        cache.owners[&key(A).owner].serial,
                        Some(SerialNumber::new(start.wrapping_add(2)))
                    );
                }
            }
        }
    }
}

#[test]
fn cold_nxdomain_misses_for_two_types_replace_each_other() {
    let mut cache = BoundedCache::new(4, usize::MAX);
    assert_eq!(
        cache.commit(key(NX), 1, None, Some(entry())),
        Commit::Accepted
    );
    let first = cache.peek(&key(NX)).expect("first nxdomain").revision;
    assert_eq!(
        cache.commit(key(NX), 1, None, Some(entry())),
        Commit::Accepted,
        "two cold misses for different types both observe no entry"
    );
    let second = cache.peek(&key(NX)).expect("second nxdomain").revision;
    assert_ne!(first, second);
    assert_eq!(cache.len(), 1);
    check_index(&cache);
    assert_eq!(
        cache.commit(key(NX), 1, Some(first), Some(entry())),
        Commit::Superseded,
        "a conflicting refresh still has to match the observed revision"
    );
    assert_eq!(
        cache.commit(key(NX), 1, None, Some(entry())),
        Commit::Accepted
    );
    check_index(&cache);
}

#[test]
fn cold_nxdomain_still_conflicts_with_a_typed_entry() {
    let mut cache = BoundedCache::new(4, usize::MAX);
    assert_eq!(
        cache.commit(key(A), 1, None, Some(entry())),
        Commit::Accepted
    );
    assert_eq!(
        cache.commit(key(NX), 1, None, Some(entry())),
        Commit::Superseded
    );
    assert!(cache.peek(&key(NX)).is_none());
}

#[test]
fn revision_conflicts_are_scoped_to_the_question() {
    let mut cache = BoundedCache::new(4, usize::MAX);
    cache.commit(key(A), 1, None, Some(entry()));
    let old = cache.revision;
    cache.commit(key(A), 1, Some(old), Some(entry()));
    let fresh = cache.revision;
    cache.commit(key(AAAA), 1, None, Some(entry()));
    cache.commit(key(A), 1, Some(old), Some(entry()));
    cache.commit(key(NX), 1, Some(old), Some(entry()));
    cache.commit(key(NX), 1 + (1 << 31), None, Some(entry()));
    assert_eq!(cache.peek(&key(A)).expect("fresh A").revision, fresh);
    assert!(cache.peek(&key(AAAA)).is_some());
    assert_eq!(cache.len(), 2);
    cache.clear_name(&key(A).owner.name, &[RecordType::AAAA]);
    cache.commit(key(AAAA), 1, None, Some(entry()));
    assert_eq!(cache.len(), 2);
    check_index(&cache);
}

#[test]
fn a_poisoned_cache_lock_is_recovered() {
    let cache = Mutex::new(BoundedCache::new(8, usize::MAX));
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = cache.lock().expect("fresh cache lock");
        panic!("poison the cache lock");
    }));
    assert!(poisoned.is_err());
    assert!(cache.is_poisoned());
    let guard = BoundedCache::begin_read(&cache, key(A).owner);
    drop(guard);
    assert!(
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owners
            .is_empty()
    );
}

#[test]
fn pending_reads_keep_versions_through_eviction_and_release_on_drop() {
    let cache = Mutex::new(BoundedCache::new(1, entry().bytes));
    for oversized in [false, true] {
        let guard = BoundedCache::begin_read(&cache, key(A).owner);
        {
            let mut cache = cache.lock().expect("cache");
            let mut value = entry();
            if oversized {
                value.bytes += 1;
            }
            cache.commit(key(A), 9, None, Some(value));
            let mut other = key(AAAA);
            other.owner.view = 2;
            cache.commit(other.clone(), 1, None, Some(entry()));
            cache.commit(key(NX), 8, None, Some(entry()));
            assert!(cache.peek(&other).is_some());
            assert_eq!(cache.owners.len(), 2);
            check_index(&cache);
        }
        drop(guard);
        let mut cache = cache.lock().expect("cache");
        assert_eq!(cache.owners.len(), 1);
        cache.clear();
        check_index(&cache);
    }
}

#[test]
fn purge_and_retirement_keep_pending_guards_isolated() {
    let cache = Mutex::new(BoundedCache::new(8, usize::MAX));
    let first = BoundedCache::begin_read(&cache, key(A).owner);
    cache.lock().expect("cache").clear();
    let second = BoundedCache::begin_read(&cache, key(A).owner);
    drop(first);
    {
        let mut cache = cache.lock().expect("cache");
        for (epoch, view, serial) in [(4, 1, 11), (4, 2, 7), (5, 1, 8)] {
            let mut k = key(A);
            k.owner.epoch = epoch;
            k.owner.view = view;
            cache.commit(k, serial, None, Some(entry()));
        }
        assert_eq!(cache.len(), 3);
        cache.retire(5);
        assert_eq!(cache.len(), 1);
        cache.clear_name(&key(A).owner.name, &[]);
        check_index(&cache);
        assert_eq!(cache.owners.len(), 1);
    }
    drop(second);
    assert!(cache.lock().expect("cache").owners.is_empty());
}

#[test]
fn retirement_merges_referrals_by_cut_and_view_without_renewing_them() {
    use hickory_proto::rr::{Name, rdata::NS};

    let cut = Name::from_ascii("test.").expect("cut");
    let mut cache = BoundedCache::new(4, usize::MAX);
    let now = Instant::now();
    for (view, label, serial, ttl) in [
        (1, "first.test.", 0, 40),
        (1, "second.test.", u32::MAX, 60),
        (2, "first.test.", 7, 20),
    ] {
        let mut question = key(A);
        question.owner.name = LowerName::from(Name::from_ascii(label).expect("name"));
        question.owner.view = view;
        let referral = CachedValue::Referral {
            authorities: vec![Record::from_rdata(
                cut.clone(),
                ttl,
                RData::NS(NS(Name::from_ascii("ns.test.").expect("NS"))),
            )]
            .into(),
            additionals: Arc::from([]),
        };
        cache.commit(
            question,
            serial,
            None,
            Some(CachedEntry::new(
                referral,
                Duration::from_secs(ttl.into()),
                now,
            )),
        );
    }
    cache.retire(3);
    check_index(&cache);
    assert_eq!(cache.len(), 2);
    for (view, ttl) in [(1, 40), (2, 20)] {
        let mut target = key(Slot::Referral);
        target.owner.view = view;
        target.owner.name = LowerName::new(&cut);
        assert_eq!(
            cache.peek(&target).expect("retired referral").expires_at,
            now + Duration::from_secs(ttl)
        );
    }
    cache.clear_name(&LowerName::new(&cut), &[RecordType::NS]);
    check_index(&cache);
    assert_eq!(cache.len(), 0);
}

#[test]
fn epoch_stats_follow_view_removal_and_clear() {
    let mut cache = BoundedCache::new(4, usize::MAX);
    let bytes = entry().bytes;
    cache.commit(key(A), 1, None, Some(entry()));
    let mut other_view = key(AAAA);
    other_view.owner.view = 2;
    cache.commit(other_view, 1, None, Some(entry()));
    assert_eq!(cache.stats_for_epoch(3), (2, bytes * 2));
    check_index(&cache);

    cache.remove_views(&std::collections::HashSet::from([1]));
    assert_eq!(cache.stats_for_epoch(3), (1, bytes));
    check_index(&cache);

    cache.clear();
    assert_eq!(cache.stats_for_epoch(3), (0, 0));
    check_index(&cache);
}
