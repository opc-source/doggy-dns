//! Per-zone snapshot-build backoff state.

use hickory_proto::rr::LowerName;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

struct BuildRetry {
    /// The serial the failed attempt was building; a newer serial retries
    /// immediately instead of waiting out the backoff.
    serial: u32,
    failures: u8,
    next_attempt: Instant,
}

/// The build backoffs of every zone that failed to build. A lock, so it is its
/// own type rather than five methods on [`Inner`] reading one field.
///
/// [`Inner`]: super::Inner
pub(super) struct BuildRetries(Mutex<HashMap<LowerName, BuildRetry>>);

impl BuildRetries {
    pub(super) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    /// Whether any zone's build backoff has expired. The poll runs a round at
    /// that deadline even when the probe has not moved, so a build skipped
    /// while backing off is retried without waiting for an unrelated write.
    pub(super) fn retry_due(&self) -> bool {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|retry| retry.next_attempt <= now)
    }

    /// Whether a build for exactly this origin and serial failed and has not
    /// been cleared by a later success.
    pub(super) fn build_retry_pending(&self, origin: &LowerName, serial: u32) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(origin)
            .is_some_and(|retry| retry.serial == serial)
    }

    /// Whether a build for this origin and serial is due. A newer serial is
    /// always due; the same serial waits out its backoff.
    pub(super) fn build_allowed(&self, origin: &LowerName, serial: u32) -> bool {
        let retries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match retries.get(origin) {
            Some(retry) => retry.serial != serial || Instant::now() >= retry.next_attempt,
            None => true,
        }
    }

    /// Delay the next attempt at this serial: 30 s, then 60, 120, 240, capped
    /// at 300. A poll interval shorter than the delay therefore skips the zone
    /// for a few rounds, which lets the zones behind it build.
    pub(super) fn record_build_retry(&self, origin: &LowerName, serial: u32) {
        let mut retries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failures = match retries.get(origin) {
            Some(retry) if retry.serial == serial => retry.failures.saturating_add(1),
            _ => 1,
        };
        let exponent = failures.saturating_sub(1).min(4);
        let delay = Duration::from_secs((30u64 << exponent).min(300));
        retries.insert(
            origin.clone(),
            BuildRetry {
                serial,
                failures,
                next_attempt: Instant::now() + delay,
            },
        );
    }

    pub(super) fn clear_build_retry(&self, origin: &LowerName) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(origin);
    }
}
