//! Bounded cache shared by every entry kind of one lazy zone.

use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RData, Record, RecordType};
use hickory_proto::serialize::binary::{BinEncodable, BinEncoder, NameEncoding};
use lru::LruCache;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheKey {
    Positive {
        view: u32,
        name: LowerName,
        qtype: RecordType,
    },
    NxDomain {
        view: u32,
        name: LowerName,
    },
    NoData {
        view: u32,
        name: LowerName,
        qtype: RecordType,
    },
    Referral {
        view: u32,
        cut: LowerName,
    },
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
}

impl CachedValue {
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
    /// The epoch captured when the serial was validated: `peek` drops entries
    /// left behind by an epoch bump, including one that raced the write.
    pub(crate) epoch: u64,
}

impl CachedEntry {
    pub(crate) fn new(value: CachedValue, ttl: Duration, now: Instant, epoch: u64) -> Self {
        let bytes = value.bytes();
        Self {
            revision: 0,
            value,
            bytes,
            expires_at: now + ttl,
            refresh_at: now + ttl * 4 / 5,
            next_attempt_at: now,
            failures: 0,
            epoch,
        }
    }

    pub(crate) fn stale_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.expires_at)
    }
}

pub(crate) struct BoundedCache {
    map: LruCache<CacheKey, CachedEntry>,
    revision: u64,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl BoundedCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: LruCache::unbounded(),
            revision: 0,
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn get(&mut self, key: &CacheKey) -> Option<CachedEntry> {
        self.map.get(key).cloned()
    }

    /// Read without promoting the key in the LRU: a retired entry served as a
    /// fallback must not crowd out the current generation.
    pub(crate) fn peek(&self, key: &CacheKey) -> Option<CachedEntry> {
        self.map.peek(key).cloned()
    }

    /// Drop every entry older than `min_epoch`, keeping the current generation
    /// and the one generation retired immediately before it.
    pub(crate) fn retain_epoch(&mut self, min_epoch: u64) {
        self.map.retain(|_, entry| entry.epoch >= min_epoch);
        self.bytes = self.map.iter().map(|(_, entry)| entry.bytes).sum();
    }

    pub(crate) fn current_mut(
        &mut self,
        key: &CacheKey,
        revision: u64,
    ) -> Option<&mut CachedEntry> {
        self.map
            .peek_mut(key)
            .filter(|entry| entry.revision == revision)
    }

    /// A sibling refresh may already have consumed the shared NXDOMAIN.
    /// Only discard typed verdicts that predate it, never a newer refresh.
    pub(crate) fn consume_nxdomain(
        &mut self,
        keys: &[CacheKey; 3],
        epoch: u64,
        revision: u64,
    ) -> bool {
        if keys.iter().any(|key| {
            self.map
                .peek(key)
                .is_some_and(|entry| entry.epoch == epoch && entry.revision > revision)
        }) {
            return false;
        }
        for key in keys {
            if self.map.peek(key).is_some_and(|entry| entry.epoch == epoch) {
                self.remove(key);
            }
        }
        true
    }

    pub(crate) fn remove_if_current(&mut self, key: &CacheKey, revision: u64) -> bool {
        if self.current_mut(key, revision).is_none() {
            return false;
        }
        self.remove(key);
        true
    }

    pub(crate) fn insert(&mut self, key: CacheKey, mut entry: CachedEntry) {
        if entry.bytes > self.max_bytes {
            self.remove(&key);
            return;
        }
        // Two refreshes can complete in the same clock tick and zone epoch.
        self.revision = self.revision.wrapping_add(1);
        entry.revision = self.revision;
        self.bytes += entry.bytes;
        if let Some((_, replaced)) = self.map.push(key, entry) {
            self.bytes = self.bytes.saturating_sub(replaced.bytes);
        }
        while self.map.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some((_, evicted)) = self.map.pop_lru() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.bytes);
        }
    }

    pub(crate) fn remove(&mut self, key: &CacheKey) {
        if let Some(removed) = self.map.pop(key) {
            self.bytes = self.bytes.saturating_sub(removed.bytes);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    pub(crate) fn clear_name(&mut self, name: &LowerName, types: &[RecordType]) {
        self.map.retain(|key, _| !key_matches(key, name, types));
        self.bytes = self.map.iter().map(|(_, entry)| entry.bytes).sum();
    }

    pub(crate) fn stats_for_epoch(&self, epoch: u64) -> (usize, usize) {
        self.map
            .iter()
            .filter(|(_, entry)| entry.epoch == epoch)
            .fold((0, 0), |(entries, bytes), (_, entry)| {
                (entries + 1, bytes + entry.bytes)
            })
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
/// view at once (spec §8.4).
fn key_matches(key: &CacheKey, name: &LowerName, types: &[RecordType]) -> bool {
    match key {
        // A name under a cut shares the cut's referral entry.
        CacheKey::Referral { cut, .. } => cut.zone_of(name),
        CacheKey::NxDomain { name: qname, .. } => qname == name,
        CacheKey::Positive {
            name: qname, qtype, ..
        }
        | CacheKey::NoData {
            name: qname, qtype, ..
        } => qname == name && (types.is_empty() || types.contains(qtype)),
    }
}

fn section_bytes(records: &[Record]) -> usize {
    records.iter().map(record_bytes).sum()
}

fn record_bytes(record: &Record) -> usize {
    // `Record::name` is a public field in hickory 0.26 and `Name::len` is its
    // encoded byte length, so the owner-name cost is counted without a lookup
    // table the record does not hold. RDATA is measured by encoding it: a
    // fixed estimate would let a 64 KiB TXT walk past `max_cache_bytes`.
    std::mem::size_of::<Record>() + record.name.len() + rdata_bytes(&record.data) + 16
}

fn rdata_bytes(data: &RData) -> usize {
    let mut bytes = Vec::new();
    let mut encoder = BinEncoder::new(&mut bytes);
    encoder.set_name_encoding(NameEncoding::Uncompressed);
    match data.emit(&mut encoder) {
        Ok(()) => bytes.len(),
        // An unencodable RDATA cannot have come from the source; charge a
        // conservative floor rather than undercount it.
        Err(_) => 512,
    }
}

pub(crate) fn min_ttl(records: &[Record]) -> Option<u32> {
    records.iter().map(|record| record.ttl).min()
}
