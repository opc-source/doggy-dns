//! BPF map wrapper and kernel-monotonic clock helper (Linux only).
//!
//! This submodule is gated by `cache.rs`; everything here may use `aya` and
//! `libc` freely without per-item `cfg` attributes.

use anyhow::Result;
use aya::maps::{HashMap, IterableMap, Map, MapData, MapType};
use std::io;
use std::os::fd::AsFd;

use crate::cache::{InsertAttempt, InsertOutcome, PurgeFilter, insert_with_retry, matches_filter};
use crate::pin::PinnedCacheShape;
use crate::types::{CacheKey, CacheValue};

/// Wrapper around the BPF [`HashMap`] for DNS cache operations.
///
/// Provides a safe, typed interface for inserting and looking up cache entries
/// in the eBPF map shared with the XDP program.
pub struct DnsCacheMap {
    inner: HashMap<MapData, CacheKey, CacheValue>,
}

impl DnsCacheMap {
    /// Create a new cache map wrapper from a [`Map`].
    pub fn from_map(map: Map) -> Result<Self> {
        Ok(Self {
            inner: HashMap::try_from(map)?,
        })
    }

    /// Insert a cache entry without ever overwriting a live value in place.
    ///
    /// `bpf_map_update_elem` with `BPF_ANY` copies into an existing element
    /// while an XDP program can be reading it locklessly, which can expose a
    /// torn header/payload pair. `BPF_NOEXIST` is only atomic when the key is
    /// absent, so a concurrent loser retires the old element first and retries:
    /// the key is briefly absent, which passes queries to userspace instead of
    /// showing them a torn value. Retries are bounded (see
    /// [`crate::cache::INSERT_MAX_ATTEMPTS`]): a key that stays contested keeps
    /// the existing complete value and succeeds as a best-effort write instead
    /// of spinning a worker thread or replacing it with a possible torn copy.
    pub fn insert(&mut self, key: &CacheKey, value: &CacheValue) -> Result<()> {
        // BPF_NOEXIST
        const NOEXIST: u64 = 1;
        let inner = &mut self.inner;
        match insert_with_retry(
            inner,
            |inner| match inner.insert(key, value, NOEXIST) {
                Ok(()) => InsertAttempt::Written,
                Err(aya::maps::MapError::SyscallError(e))
                    if e.io_error.kind() == io::ErrorKind::AlreadyExists =>
                {
                    InsertAttempt::Exists
                }
                Err(error) => InsertAttempt::Failed(error),
            },
            |inner| match inner.remove(key) {
                Ok(()) | Err(aya::maps::MapError::KeyNotFound) => Ok(()),
                Err(aya::maps::MapError::SyscallError(e))
                    if e.io_error.kind() == io::ErrorKind::NotFound =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            },
            std::thread::yield_now,
        ) {
            InsertOutcome::Written | InsertOutcome::Contested => Ok(()),
            InsertOutcome::Map(error) => Err(error.into()),
        }
    }

    /// Duplicate the handle so a second thread can write through it.
    ///
    /// The duplicate is a second file descriptor on the same kernel map, not a
    /// second map: an entry written through it is visible through this handle
    /// and through the XDP program. `aya` exposes no `Map::try_clone`, so this
    /// goes through the descriptor it does expose: `MapData::fd()` returns a
    /// `MapFd`, duplicating that descriptor and wrapping it again yields an
    /// independent handle with no shared mutability.
    pub fn try_clone(&self) -> Result<Self> {
        let fd = self.inner.map().fd().as_fd().try_clone_to_owned()?;
        Self::from_map(Map::from_map_data(MapData::from_fd(fd)?)?)
    }

    /// Look up a cache entry by key. Returns `None` if not found.
    pub fn get(&mut self, key: &CacheKey) -> Result<Option<CacheValue>> {
        match self.inner.get(key, 0) {
            Ok(value) => Ok(Some(value)),
            Err(aya::maps::MapError::KeyNotFound) => Ok(None),
            Err(aya::maps::MapError::SyscallError(e))
                if e.io_error.kind() == io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Retire an expired answer that no longer fits the fast path. The
    /// middleware serializes this check with writes for the same key.
    pub(crate) fn retire_stale(&mut self, key: &CacheKey, now: u64) -> Result<()> {
        if self.get(key)?.is_some_and(|entry| entry.expires_at <= now) {
            match self.inner.remove(key) {
                Ok(()) => {}
                Err(aya::maps::MapError::SyscallError(e))
                    if e.io_error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Delete every entry, or only those matching `filter`.
    ///
    /// Keys are snapshotted first: `bpf_map_get_next_key` skips or repeats when
    /// the map mutates mid-iteration, so deleting while iterating would leave
    /// gaps. A key evicted between the snapshot and the delete is not an error.
    pub fn purge(&mut self, filter: Option<&PurgeFilter>) -> Result<u64> {
        let keys: Vec<_> = self.inner.keys().collect::<Result<_, _>>()?;
        let mut removed = 0;
        for key in keys {
            if filter.is_some_and(|f| !matches_filter(&key, f)) {
                continue;
            }
            match self.inner.remove(&key) {
                Ok(()) => removed += 1,
                Err(aya::maps::MapError::SyscallError(e))
                    if e.io_error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "{error}; {removed} entries were already deleted"
                    ));
                }
            }
        }
        Ok(removed)
    }

    /// Capacity the map was created with, as reported by the kernel.
    pub fn max_entries(&self) -> Result<u32> {
        Ok(self.inner.map().info()?.max_entries())
    }

    /// The kernel's own description of this map, shaped for the reuse check in
    /// the `pin` module. The map type comparison lives here because it needs
    /// `aya`, which only builds on Linux.
    pub fn shape(&self) -> Result<PinnedCacheShape> {
        let info = self.inner.map().info()?;
        Ok(PinnedCacheShape {
            is_lru_hash: info.map_type()? == MapType::LruHash,
            key_size: info.key_size(),
            value_size: info.value_size(),
            max_entries: info.max_entries(),
        })
    }
}

/// Return the current kernel monotonic clock time in nanoseconds.
///
/// Uses `clock_gettime(CLOCK_MONOTONIC)` which is compatible with the
/// `bpf_ktime_get_ns()` clock source used in the XDP eBPF program.
pub fn now_ktime_ns() -> u64 {
    // Safety: clock_gettime with CLOCK_MONOTONIC is always available on Linux
    // and writes to a valid timespec struct.
    unsafe {
        let mut ts = core::mem::zeroed::<libc::timespec>();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
    }
}
