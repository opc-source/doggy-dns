//! Bounded cache shared by every entry kind of one lazy zone.

use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RData, Record, RecordType, SerialNumber};
use hickory_proto::serialize::binary::{BinEncodable, BinEncoder, NameEncoding};
use lru::LruCache;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Owner {
    pub epoch: u64,
    pub view: u32,
    pub name: LowerName,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Slot {
    Typed(RecordType),
    NxDomain,
    Referral,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct CacheKey {
    pub owner: Owner,
    pub slot: Slot,
}

#[derive(Default)]
struct OwnerState {
    readers: usize,
    serial: Option<SerialNumber>,
    slots: BTreeMap<Slot, u64>,
}

impl OwnerState {
    // Independent types at the same serial may arrive in either order.
    // A shared negative conflicts with every type for that name. Two cold
    // misses for different types both observe no entry and both return the
    // same NXDOMAIN, so the second one may replace an existing shared negative.
    fn can_replace(&self, slot: Slot, observed: Option<u64>) -> bool {
        if slot == Slot::NxDomain {
            if observed.is_none() && self.slots.keys().all(|slot| *slot == Slot::NxDomain) {
                return true;
            }
            return self
                .slots
                .values()
                .all(|revision| Some(*revision) == observed);
        }
        self.slots
            .get(&slot)
            .or_else(|| self.slots.get(&Slot::NxDomain))
            .is_none_or(|revision| Some(*revision) == observed)
    }
}

// Keep the version through eviction while another read can still publish.
// Cancellation and errors release the reservation without holding a lock across SQL.
pub(super) struct PendingRead<'a> {
    cache: &'a Mutex<BoundedCache>,
    pub(super) owner: Owner,
    pub(super) floor: Option<SerialNumber>,
}

impl Drop for PendingRead<'_> {
    fn drop(&mut self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = cache.owners.get_mut(&self.owner) {
            state.readers -= 1;
            if state.readers == 0 && state.slots.is_empty() {
                cache.owners.remove(&self.owner);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) enum CachedValue {
    Positive {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    Negative {
        response_code: ResponseCode,
        soa: Arc<Record>,
    },
    ChainedNegative {
        response_code: ResponseCode,
        answers: Arc<[Record]>,
        soa: Arc<Record>,
    },
    Referral {
        authorities: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    Weighted {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
        start: usize,
        weights: Arc<[u32]>,
    },
}

impl CachedValue {
    fn cut(&self) -> Option<LowerName> {
        match self {
            Self::Referral { authorities, .. } => {
                authorities.first().map(|ns| LowerName::new(&ns.name))
            }
            _ => None,
        }
    }

    pub(crate) fn to_response(&self) -> AuthorityResponse {
        match self {
            Self::Positive {
                answers,
                additionals,
            } => AuthorityResponse::Answer {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
            },
            Self::Negative { response_code, soa } => AuthorityResponse::Negative {
                response_code: *response_code,
                soa: Arc::clone(soa),
            },
            Self::ChainedNegative {
                response_code,
                answers,
                soa,
            } => AuthorityResponse::ChainedNegative {
                response_code: *response_code,
                answers: Arc::clone(answers),
                soa: Arc::clone(soa),
            },
            Self::Referral {
                authorities,
                additionals,
            } => AuthorityResponse::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            },
            Self::Weighted {
                answers,
                additionals,
                start,
                weights,
            } => AuthorityResponse::Weighted {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
                start: *start,
                weights: Arc::clone(weights),
                overlay: false,
            },
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        let sections = match self {
            Self::Positive {
                answers,
                additionals,
            }
            | Self::Referral {
                authorities: answers,
                additionals,
            } => section_bytes(answers) + section_bytes(additionals),
            Self::Negative { soa, .. } => record_bytes(soa),
            Self::ChainedNegative { answers, soa, .. } => {
                section_bytes(answers) + record_bytes(soa)
            }
            Self::Weighted {
                answers,
                additionals,
                weights,
                ..
            } => {
                section_bytes(answers)
                    + section_bytes(additionals)
                    + weights.len() * std::mem::size_of::<u32>()
            }
        };
        sections + std::mem::size_of::<Self>()
    }
}

#[derive(Clone)]
pub(crate) struct CachedEntry {
    pub(crate) revision: u64,
    pub(crate) value: CachedValue,
    /// `value.bytes()`, computed once: a purge or an eviction must not re-encode
    /// every cached record to learn its size.
    pub(crate) bytes: usize,
    pub(crate) expires_at: Instant,
    /// When a fresh entry becomes eligible for a background refresh: four fifths
    /// of its TTL after it was stored.
    pub(crate) refresh_at: Instant,
    /// Earliest time a failed entry may be retried; set by the backoff path.
    pub(crate) next_attempt_at: Instant,
    /// Consecutive refresh failures since the entry was last refreshed.
    pub(crate) failures: u8,
}

impl CachedEntry {
    pub(crate) fn new(value: CachedValue, ttl: Duration, now: Instant) -> Self {
        let bytes = value.bytes();
        Self {
            revision: 0,
            value,
            bytes,
            expires_at: now + ttl,
            refresh_at: now + ttl * 4 / 5,
            next_attempt_at: now,
            failures: 0,
        }
    }

    pub(crate) fn stale_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.expires_at)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Commit {
    /// The result may be used by the caller even when it is too large to store.
    Accepted,
    Superseded,
}

pub(crate) struct BoundedCache {
    map: LruCache<CacheKey, Arc<CachedEntry>>,
    revision: u64,
    owners: HashMap<Owner, OwnerState>,
    /// Resident entries and bytes per era epoch, maintained on every mutation
    /// so periodic stats never walk the LRU under its lock.
    epoch_stats: HashMap<u64, (usize, usize)>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

fn epoch_add(stats: &mut HashMap<u64, (usize, usize)>, epoch: u64, bytes: usize) {
    let entry = stats.entry(epoch).or_default();
    entry.0 += 1;
    entry.1 += bytes;
}

fn epoch_sub(stats: &mut HashMap<u64, (usize, usize)>, epoch: u64, bytes: usize) {
    if let Some(entry) = stats.get_mut(&epoch) {
        entry.0 -= 1;
        entry.1 -= bytes;
        if entry.0 == 0 {
            stats.remove(&epoch);
        }
    }
}

impl BoundedCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: LruCache::unbounded(),
            revision: 0,
            owners: HashMap::new(),
            epoch_stats: HashMap::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(super) fn question(&mut self, key: &CacheKey) -> Option<(Slot, Arc<CachedEntry>)> {
        if let Some(entry) = self.get(key) {
            return Some((key.slot, entry));
        }
        if !matches!(key.slot, Slot::Typed(_)) {
            return None;
        }
        let shared = CacheKey {
            owner: key.owner.clone(),
            slot: Slot::NxDomain,
        };
        self.get(&shared).map(|entry| (Slot::NxDomain, entry))
    }

    /// `question` for a caller that owns the key: tries the shared NXDOMAIN
    /// slot by rewriting and restoring `key.slot` instead of cloning `Owner`.
    pub(super) fn question_mut(&mut self, key: &mut CacheKey) -> Option<(Slot, Arc<CachedEntry>)> {
        if let Some(entry) = self.get(key) {
            return Some((key.slot, entry));
        }
        if !matches!(key.slot, Slot::Typed(_)) {
            return None;
        }
        let original = key.slot;
        key.slot = Slot::NxDomain;
        let entry = self.get(key);
        key.slot = original;
        entry.map(|entry| (Slot::NxDomain, entry))
    }

    pub(crate) fn get(&mut self, key: &CacheKey) -> Option<Arc<CachedEntry>> {
        self.map.get(key).cloned()
    }

    /// Non-promoting `question`: same slot fallback as `question`, but an
    /// LRU peek so diagnostics never change eviction order.
    pub(super) fn peek_question(&self, key: &CacheKey) -> Option<(Slot, Arc<CachedEntry>)> {
        if let Some(entry) = self.peek(key) {
            return Some((key.slot, entry));
        }
        if !matches!(key.slot, Slot::Typed(_)) {
            return None;
        }
        let shared = CacheKey {
            owner: key.owner.clone(),
            slot: Slot::NxDomain,
        };
        self.peek(&shared).map(|entry| (Slot::NxDomain, entry))
    }

    /// Read without promoting the key in the LRU: a retired entry served as a
    /// fallback must not crowd out the current generation.
    pub(crate) fn peek(&self, key: &CacheKey) -> Option<Arc<CachedEntry>> {
        self.map.peek(key).cloned()
    }

    pub(super) fn begin_read(cache: &Mutex<Self>, owner: Owner) -> PendingRead<'_> {
        let mut locked = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = locked.owners.entry(owner.clone()).or_default();
        state.readers += 1;
        PendingRead {
            cache,
            owner,
            floor: state.serial,
        }
    }

    /// Retired referrals are looked up by the NS owner, even if the old
    /// routing table still used a descendant's typed question.
    pub(super) fn retire(&mut self, epoch: u64) {
        let mut moves = Vec::new();
        self.retain(|key, value| {
            if key.owner.epoch == epoch
                && let Some(cut) = value.cut()
                && (key.slot != Slot::Referral || key.owner.name != cut)
            {
                moves.push((key.clone(), cut));
            }
            key.owner.epoch >= epoch
        });
        for (key, cut) in moves {
            // A newer move to the same owner can already have displaced this key.
            let Some(entry) = self.map.pop(&key) else {
                continue;
            };
            let serial = self.owners[&key.owner]
                .serial
                .expect("resident entry has a serial");
            self.bytes -= entry.bytes;
            epoch_sub(&mut self.epoch_stats, key.owner.epoch, entry.bytes);
            Self::forget(&mut self.owners, &key);
            let target = CacheKey {
                owner: Owner {
                    name: cut,
                    ..key.owner
                },
                slot: Slot::Referral,
            };
            let entry = Arc::try_unwrap(entry).unwrap_or_else(|entry| (*entry).clone());
            self.commit(target, serial.get(), None, Some(entry));
        }
    }

    pub(crate) fn current_mut(
        &mut self,
        key: &CacheKey,
        revision: u64,
    ) -> Option<&mut CachedEntry> {
        let entry = self
            .map
            .peek_mut(key)
            .filter(|entry| entry.revision == revision)?;
        Some(Arc::make_mut(entry))
    }

    /// The caller holds the routing epoch guard. All verdicts for this name
    /// share one SOA version, even when the observed LRU key has disappeared.
    pub(super) fn commit(
        &mut self,
        key: CacheKey,
        serial: u32,
        observed: Option<u64>,
        entry: Option<CachedEntry>,
    ) -> Commit {
        let version = SerialNumber::new(serial);
        let state = self.owners.entry(key.owner.clone()).or_default();
        if let Some(latest) = state.serial {
            let invalidate = match version.partial_cmp(&latest) {
                None | Some(Ordering::Less) => return Commit::Superseded,
                Some(Ordering::Greater) => true,
                Some(Ordering::Equal) => {
                    if !state.can_replace(key.slot, observed) {
                        return Commit::Superseded;
                    }
                    key.slot == Slot::NxDomain || state.slots.contains_key(&Slot::NxDomain)
                }
            };
            if invalidate {
                for slot in std::mem::take(&mut state.slots).into_keys() {
                    let old = CacheKey {
                        owner: key.owner.clone(),
                        slot,
                    };
                    if let Some(old) = self.map.pop(&old) {
                        self.bytes -= old.bytes;
                        epoch_sub(&mut self.epoch_stats, key.owner.epoch, old.bytes);
                    }
                }
            }
        }
        state.serial = Some(version);
        let Some(mut entry) = entry.filter(|e| e.bytes <= self.max_bytes) else {
            if let Some(old) = self.map.pop(&key) {
                self.bytes -= old.bytes;
                epoch_sub(&mut self.epoch_stats, key.owner.epoch, old.bytes);
            }
            Self::forget(&mut self.owners, &key);
            return Commit::Accepted;
        };
        self.revision = self.revision.wrapping_add(1);
        state.slots.insert(key.slot, self.revision);
        entry.revision = self.revision;
        self.bytes += entry.bytes;
        let epoch = key.owner.epoch;
        let entry_bytes = entry.bytes;
        if let Some((old_key, old)) = self.map.push(key, Arc::new(entry)) {
            self.bytes -= old.bytes;
            epoch_sub(&mut self.epoch_stats, old_key.owner.epoch, old.bytes);
        }
        epoch_add(&mut self.epoch_stats, epoch, entry_bytes);
        while self.map.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some((key, old)) = self.map.pop_lru() else {
                break;
            };
            self.bytes -= old.bytes;
            epoch_sub(&mut self.epoch_stats, key.owner.epoch, old.bytes);
            Self::forget(&mut self.owners, &key);
        }
        Commit::Accepted
    }

    pub(super) fn still_current(&self, owner: &Owner, serial: u32) -> bool {
        self.owners
            .get(owner)
            .and_then(|state| state.serial)
            .is_none_or(|latest| SerialNumber::new(serial) >= latest)
    }

    fn forget(owners: &mut HashMap<Owner, OwnerState>, key: &CacheKey) {
        if let Some(state) = owners.get_mut(&key.owner) {
            state.slots.remove(&key.slot);
            if state.readers == 0 && state.slots.is_empty() {
                owners.remove(&key.owner);
            }
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(&CacheKey, &CachedValue) -> bool) {
        let stats = &mut self.epoch_stats;
        self.map.retain(|key, entry| {
            if keep(key, &entry.value) {
                return true;
            }
            self.bytes -= entry.bytes;
            epoch_sub(stats, key.owner.epoch, entry.bytes);
            Self::forget(&mut self.owners, key);
            false
        });
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        // Old readers can still release their reservations after a purge.
        self.owners.retain(|_, state| {
            state.slots.clear();
            state.readers != 0
        });
        self.bytes = 0;
        self.epoch_stats.clear();
    }

    /// Drop every cached entry for views that are no longer declared.
    pub(crate) fn remove_views(&mut self, views: &HashSet<u32>) {
        self.retain(|key, _| !views.contains(&key.owner.view));
    }

    pub(crate) fn clear_name(&mut self, name: &LowerName, types: &[RecordType]) {
        self.retain(|key, value| {
            if key_matches(&key.owner, key.slot, name, types) {
                return false;
            }
            // A referral discovered before the next poll can be keyed by a
            // descendant. Purging the actual cut must reach it as well.
            value.cut().as_ref() != Some(name)
        });
    }

    pub(crate) fn stats_for_epoch(&self, epoch: u64) -> (usize, usize) {
        self.epoch_stats.get(&epoch).copied().unwrap_or((0, 0))
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Whether a purge of `name` for `types` covers `key`. A name under a cut
/// shares the cut's referral entry, so clearing the name must drop it too;
/// an empty `types` means every type at that name. The view is deliberately
/// ignored: a purge has no view dimension, so it clears the name in every
/// view at once (see `docs/views.md#control-plane`).
fn key_matches(owner: &Owner, slot: Slot, name: &LowerName, types: &[RecordType]) -> bool {
    match slot {
        Slot::Referral => owner.name.zone_of(name),
        Slot::NxDomain => &owner.name == name,
        Slot::Typed(ty) => &owner.name == name && (types.is_empty() || types.contains(&ty)),
    }
}

fn section_bytes(records: &[Record]) -> usize {
    let mut scratch = Vec::new();
    records
        .iter()
        .map(|record| record_bytes_with(&mut scratch, record))
        .sum()
}

fn record_bytes(record: &Record) -> usize {
    let mut scratch = Vec::new();
    record_bytes_with(&mut scratch, record)
}

fn record_bytes_with(scratch: &mut Vec<u8>, record: &Record) -> usize {
    // `Record::name` is a public field in hickory 0.26 and `Name::len` is its
    // encoded byte length, so the owner-name cost is counted without a lookup
    // table the record does not hold. RDATA is measured by encoding it: a
    // fixed estimate would let a 64 KiB TXT walk past `max_cache_bytes`.
    std::mem::size_of::<Record>() + record.name.len() + rdata_bytes(scratch, &record.data) + 16
}

fn rdata_bytes(scratch: &mut Vec<u8>, data: &RData) -> usize {
    scratch.clear();
    let mut encoder = BinEncoder::new(scratch);
    encoder.set_name_encoding(NameEncoding::Uncompressed);
    match data.emit(&mut encoder) {
        Ok(()) => scratch.len(),
        // An unencodable RDATA cannot have come from the source; charge a
        // conservative floor rather than undercount it.
        Err(_) => 512,
    }
}

pub(crate) fn min_ttl(records: &[Record]) -> Option<u32> {
    records.iter().map(|record| record.ttl).min()
}

#[cfg(test)]
mod tests;
