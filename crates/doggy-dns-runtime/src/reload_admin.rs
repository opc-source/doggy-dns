//! Shared reload status plus the MCP adapter that forwards reload requests to
//! the single management loop.

use crate::kernel::KernelPort;
use anyhow::Result;
use async_trait::async_trait;
use doggy_dns_basic::Source;
use doggy_dns_control::reload_control::{
    LoadedFrom, ReloadAdmin, ReloadAdminError, ReloadOutcome, ReloadStatus,
};
use doggy_dns_observability::{ConfigMetrics, ConfigState};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

type DeliveryProbe = Box<dyn Fn() -> (bool, bool, bool, bool) + Send + Sync>;

/// Upper bound on a synchronous policy/log override waiting for the mutation
/// writer held by a reload commit.
const OVERRIDE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// The mutation writer was still held by a reload commit when an override's
/// wait bound expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MutationLockTimeout;

pub(crate) struct ReloadState {
    inner: Mutex<ReloadStatus>,
    /// Serializes a commit's generation check and publication against runtime
    /// override changes, so `expected_generation` cannot go stale mid-commit.
    mutation: tokio::sync::Mutex<()>,
    kernel: Option<Arc<dyn KernelPort>>,
    persisted_probe: Mutex<Option<DeliveryProbe>>,
    metrics: Mutex<Option<Arc<ConfigMetrics>>>,
    started: Mutex<Option<tokio::time::Instant>>,
    lkg_since: Mutex<Option<u64>>,
}

impl ReloadState {
    pub(crate) fn new(
        source: Source,
        loaded_from: LoadedFrom,
        kernel: Option<Arc<dyn KernelPort>>,
        lkg_since: Option<u64>,
    ) -> Arc<Self> {
        let now = u64::try_from(doggy_dns_basic::time::unix_now_secs()).ok();
        Arc::new(Self {
            inner: Mutex::new(ReloadStatus {
                source,
                loaded_from,
                generation: 1,
                last_result: Some("applied".to_string()),
                last_applied: now,
                persisted: matches!(source, Source::Local),
                ..ReloadStatus::default()
            }),
            mutation: tokio::sync::Mutex::new(()),
            kernel,
            persisted_probe: Mutex::new(None),
            metrics: Mutex::new(None),
            started: Mutex::new(None),
            lkg_since: Mutex::new(match loaded_from {
                LoadedFrom::Lkg => Some(lkg_since.unwrap_or_else(|| now.unwrap_or(0))),
                LoadedFrom::File | LoadedFrom::Nacos => None,
            }),
        })
    }

    pub(crate) fn set_persisted_probe(&self, probe: DeliveryProbe) {
        *self
            .persisted_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(probe);
    }

    pub(crate) fn attach_metrics(self: &Arc<Self>, metrics: Arc<ConfigMetrics>) {
        *self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(metrics.clone());
        let weak = Arc::downgrade(self);
        metrics.set_state_source(Arc::new(move || {
            weak.upgrade()
                .map(|state| state.live_state())
                .unwrap_or_default()
        }));
        let status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.sync_metrics(None, &status);
    }

    fn live_state(&self) -> ConfigState {
        let status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let delivery = self.delivery();
        self.metric_values(&status, delivery)
    }

    fn metric_values(
        &self,
        status: &ReloadStatus,
        delivery: Option<(bool, bool, bool, bool)>,
    ) -> ConfigState {
        let remote_available = delivery.map(|delivery| delivery.1);
        let lkg_active = delivery
            .map(|delivery| delivery.2)
            .unwrap_or(matches!(status.loaded_from, LoadedFrom::Lkg));
        // Read-only: age is derived from the timestamp recorded when LKG
        // became active (startup or set_loaded_from), never mutated at scrape.
        let lkg_age_secs = if lkg_active {
            self.lkg_since
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map(|start| {
                    let now = u64::try_from(doggy_dns_basic::time::unix_now_secs()).unwrap_or(0);
                    now.saturating_sub(start) as f64
                })
        } else {
            None
        };
        ConfigState {
            generation: status.generation,
            remote_available,
            lkg_active,
            lkg_age_secs,
        }
    }

    fn delivery(&self) -> Option<(bool, bool, bool, bool)> {
        let guard = self
            .persisted_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().map(|probe| probe())
    }

    fn sync_metrics(
        &self,
        result: Option<&'static str>,
        status: &ReloadStatus,
    ) -> Option<(bool, bool, bool, bool)> {
        let delivery = self.delivery();
        let metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(metrics) = metrics else {
            return delivery;
        };
        if let Some(result) = result {
            let elapsed_ms = self
                .started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .map(|started| started.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            metrics.record_reload(result, elapsed_ms);
        }
        // Persist failures are reported by the LKG writer hook directly, so
        // read endpoints (`snapshot`, `/readyz`) and metric scrape callbacks
        // stay side-effect free.
        let values = self.metric_values(status, delivery);
        metrics.update_state(
            values.generation,
            values.remote_available,
            values.lkg_active,
            values.lkg_age_secs,
        );
        delivery
    }

    /// Record a dry-run outcome in `dns.config.reload` without touching the
    /// last-result status or generation.
    pub(crate) fn record_dry_run(&self, result: &'static str, elapsed_ms: f64) {
        let metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(metrics) = metrics {
            metrics.record_reload(result, elapsed_ms);
        }
    }

    pub(crate) fn snapshot(&self) -> ReloadStatus {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(kernel) = &self.kernel {
            status.kernel_pending = kernel.pending();
        }
        if let Some((persisted, _, _, _)) = self.delivery() {
            status.persisted = persisted;
        }
        status
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    #[cfg(test)]
    pub(crate) fn timer_armed(&self) -> bool {
        self.started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn start_timer(&self) {
        *self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokio::time::Instant::now());
    }

    pub(crate) fn record_started(&self) {
        self.start_timer();
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = true;
        status.last_error = None;
    }

    /// Arm the duration timer for a periodic remote poll. An unchanged poll
    /// records no outcome, but one that applies or fails must still report how
    /// long it took.
    pub(crate) fn record_poll_started(&self) {
        self.start_timer();
    }

    /// Refresh gauges after an unchanged periodic remote poll without touching
    /// `lastResult`, `inProgress` or the reload outcome metric.
    pub(crate) fn record_poll_unchanged(&self) {
        let snapshot = {
            let mut started = self
                .started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *started = None;
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        self.sync_metrics(None, &snapshot);
    }

    /// Acquire the mutation writer from synchronous code, waiting at most
    /// `OVERRIDE_LOCK_TIMEOUT` so a long reload commit cannot pin a blocking
    /// thread indefinitely. Callers must already be on `spawn_blocking`.
    pub(crate) fn lock_mutation_blocking(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, MutationLockTimeout> {
        self.lock_mutation_blocking_timeout(OVERRIDE_LOCK_TIMEOUT)
    }

    pub(crate) fn lock_mutation_blocking_timeout(
        &self,
        timeout: Duration,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, MutationLockTimeout> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match self.mutation.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(_) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(MutationLockTimeout);
                    }
                    // `tokio::time::sleep` needs the async runtime; this is a
                    // blocking thread, so park for a short poll interval.
                    std::thread::park_timeout(
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(2)),
                    );
                }
            }
        }
    }

    pub(crate) async fn lock_mutation_async(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutation.lock().await
    }

    /// Serialize publication against override writes and recheck the caller's
    /// expected generation. Returns the current generation on conflict.
    #[cfg(test)]
    pub(crate) fn begin_commit(
        &self,
        expected_generation: Option<u64>,
    ) -> Result<CommitGuard<'_>, u64> {
        let guard = self.lock_mutation_blocking().expect("mutation writer");
        self.check_expected_generation(expected_generation, guard)
    }

    pub(crate) async fn begin_commit_async(
        &self,
        expected_generation: Option<u64>,
    ) -> Result<CommitGuard<'_>, u64> {
        let guard = self.lock_mutation_async().await;
        self.check_expected_generation(expected_generation, guard)
    }

    fn check_expected_generation<'a>(
        &self,
        expected_generation: Option<u64>,
        guard: tokio::sync::MutexGuard<'a, ()>,
    ) -> Result<CommitGuard<'a>, u64> {
        if let Some(expected) = expected_generation {
            let current = self.generation();
            if current != expected {
                return Err(current);
            }
        }
        Ok(CommitGuard { _guard: guard })
    }

    pub(crate) fn record_applied(&self) -> u64 {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = false;
        status.last_result = Some("applied".to_string());
        status.last_applied = u64::try_from(doggy_dns_basic::time::unix_now_secs()).ok();
        status.last_error = None;
        status.generation += 1;
        let generation = status.generation;
        let snapshot = status.clone();
        drop(status);
        self.sync_metrics(Some("applied"), &snapshot);
        generation
    }

    pub(crate) fn record_unchanged(&self) {
        let snapshot = {
            let mut status = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            status.in_progress = false;
            status.last_result = Some("unchanged".to_string());
            status.last_error = None;
            status.clone()
        };
        self.sync_metrics(Some("unchanged"), &snapshot);
    }

    pub(crate) fn record_error(&self, result: &str, message: String) {
        let snapshot = {
            let mut status = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            status.in_progress = false;
            status.last_result = Some(result.to_string());
            status.last_error = Some(doggy_dns_control::redact::sanitize_error_message(&message));
            status.clone()
        };
        let metric_result = match result {
            "applied" => "applied",
            "unchanged" => "unchanged",
            "restart_required" => "restart_required",
            "failed" => "failed",
            "superseded" => "superseded",
            _ => "rejected",
        };
        self.sync_metrics(Some(metric_result), &snapshot);
    }

    pub(crate) fn record_remote_success(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_remote_success = u64::try_from(doggy_dns_basic::time::unix_now_secs()).ok();
    }

    pub(crate) fn set_loaded_from(&self, loaded_from: LoadedFrom) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .loaded_from = loaded_from;
        let mut since = self
            .lkg_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match loaded_from {
            LoadedFrom::Lkg => {
                since.get_or_insert_with(|| {
                    u64::try_from(doggy_dns_basic::time::unix_now_secs()).unwrap_or(0)
                });
            }
            LoadedFrom::File | LoadedFrom::Nacos => *since = None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_override(&self, field: &str, active: bool) -> u64 {
        let guard = self.lock_mutation_blocking().expect("mutation writer");
        self.set_override_locked(&guard, field, active, false)
    }

    /// Apply an override while holding the mutation writer the policy change
    /// itself was made under, so generation and policy cannot drift apart.
    /// `changed` is true when an already-active override's effective policy was
    /// replaced with a different value.
    pub(crate) fn set_override_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        field: &str,
        active: bool,
        changed: bool,
    ) -> u64 {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let membership_changed = status.overrides.iter().any(|name| name == field) != active;
        if !membership_changed && !changed {
            return status.generation;
        }
        if membership_changed {
            status.overrides.retain(|name| name != field);
            if active {
                status.overrides.push(field.to_string());
                status.overrides.sort();
            }
        }
        status.generation += 1;
        let generation = status.generation;
        let snapshot = status.clone();
        drop(status);
        self.sync_metrics(None, &snapshot);
        generation
    }
}

pub(crate) struct CommitGuard<'a> {
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

pub(crate) struct ReloadRequest {
    pub(crate) dry_run: bool,
    pub(crate) expected_generation: Option<u64>,
    pub(crate) reply: oneshot::Sender<Result<ReloadOutcome, ReloadAdminError>>,
}

pub(crate) struct ReloadAdminHandle {
    state: Arc<ReloadState>,
    requests: mpsc::Sender<ReloadRequest>,
    timeout: std::time::Duration,
}

impl ReloadAdminHandle {
    pub(crate) fn new(state: Arc<ReloadState>, requests: mpsc::Sender<ReloadRequest>) -> Self {
        Self::with_timeout(state, requests, crate::reload::MCP_RELOAD_TIMEOUT)
    }

    fn with_timeout(
        state: Arc<ReloadState>,
        requests: mpsc::Sender<ReloadRequest>,
        timeout: std::time::Duration,
    ) -> Self {
        Self {
            state,
            requests,
            timeout,
        }
    }
}

#[async_trait]
impl ReloadAdmin for ReloadAdminHandle {
    async fn reload_config(
        &self,
        dry_run: bool,
        expected_generation: Option<u64>,
    ) -> Result<ReloadOutcome, ReloadAdminError> {
        let (reply, response) = oneshot::channel();
        let request = ReloadRequest {
            dry_run,
            expected_generation,
            reply,
        };
        // Queue admission and the driver reply share one bound, so a full
        // request queue cannot block the MCP caller indefinitely.
        tokio::time::timeout(self.timeout, async {
            self.requests.send(request).await.map_err(|_| {
                ReloadAdminError::Internal("reload loop is not running".to_string())
            })?;
            response.await.map_err(|_| {
                ReloadAdminError::Internal("reload request was cancelled".to_string())
            })?
        })
        .await
        .map_err(|_| ReloadAdminError::Internal("reload request timed out".to_string()))?
    }

    fn reload_status(&self) -> ReloadStatus {
        self.state.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<ReloadState> {
        ReloadState::new(doggy_dns_basic::Source::Local, LoadedFrom::File, None, None)
    }

    #[test]
    fn a_periodic_poll_arms_the_duration_timer_without_touching_status() {
        let state = state();
        state.record_error("failed", "boom".to_string());
        state.record_poll_started();
        let status = state.snapshot();
        assert!(
            !status.in_progress,
            "a periodic poll must not show in progress"
        );
        assert_eq!(status.last_result.as_deref(), Some("failed"));
        assert!(status.last_error.is_some());
        assert!(
            state.timer_armed(),
            "a poll that applies or fails must still report how long it took"
        );
        state.record_poll_unchanged();
        assert!(!state.timer_armed(), "an unchanged poll records no outcome");
    }

    #[tokio::test]
    async fn a_full_request_queue_times_out_instead_of_blocking() {
        let (tx, _rx) = mpsc::channel(1);
        let (reply, _response) = oneshot::channel();
        tx.send(ReloadRequest {
            dry_run: true,
            expected_generation: None,
            reply,
        })
        .await
        .expect("prefill queue");
        let admin =
            ReloadAdminHandle::with_timeout(state(), tx, std::time::Duration::from_millis(50));
        let started = tokio::time::Instant::now();
        let error = admin
            .reload_config(false, None)
            .await
            .expect_err("a full queue must time out");
        assert_eq!(
            error,
            ReloadAdminError::Internal("reload request timed out".to_string())
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn an_unanswered_request_times_out_instead_of_blocking() {
        let (tx, _rx) = mpsc::channel(1);
        let admin =
            ReloadAdminHandle::with_timeout(state(), tx, std::time::Duration::from_millis(50));
        let error = admin
            .reload_config(false, None)
            .await
            .expect_err("an unprocessed request must time out");
        assert_eq!(
            error,
            ReloadAdminError::Internal("reload request timed out".to_string())
        );
    }

    #[test]
    fn read_callbacks_do_not_mutate_the_lkg_timestamp() {
        let state = state();
        *state
            .lkg_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(123);
        let values = state.live_state();
        assert_eq!(values.lkg_age_secs, None);
        assert_eq!(
            *state
                .lkg_since
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(123),
            "a metric scrape must not clear lkg_since"
        );

        let active = ReloadState::new(doggy_dns_basic::Source::Local, LoadedFrom::Lkg, None, None);
        *active
            .lkg_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let values = active.live_state();
        assert!(
            values.lkg_active,
            "loaded from LKG without a timestamp stays active"
        );
        assert_eq!(
            values.lkg_age_secs, None,
            "an unknown LKG start must not fabricate an age"
        );
        assert_eq!(
            *active
                .lkg_since
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            None,
            "a metric scrape must not insert lkg_since"
        );
    }

    #[test]
    fn set_loaded_from_manages_the_lkg_timestamp_on_record_paths() {
        let state = state();
        state.set_loaded_from(LoadedFrom::Lkg);
        assert!(state.live_state().lkg_active);
        assert!(state.live_state().lkg_age_secs.is_some());
        state.set_loaded_from(LoadedFrom::Nacos);
        assert!(!state.live_state().lkg_active);
        assert_eq!(state.live_state().lkg_age_secs, None);
    }

    #[tokio::test]
    async fn a_held_mutation_writer_bounds_the_blocking_override_wait() {
        let state = state();
        let _guard = state.lock_mutation_async().await;
        let waiter = Arc::clone(&state);
        let started = tokio::time::Instant::now();
        let timed_out = tokio::task::spawn_blocking(move || {
            waiter
                .lock_mutation_blocking_timeout(Duration::from_millis(30))
                .is_err()
        })
        .await
        .expect("join");
        assert!(
            timed_out,
            "a held mutation writer must time out instead of pinning the thread"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must be bounded"
        );
    }

    #[tokio::test]
    async fn a_closed_loop_and_dropped_reply_keep_their_error_messages() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let admin = ReloadAdminHandle::with_timeout(state(), tx, std::time::Duration::from_secs(1));
        let error = admin
            .reload_config(false, None)
            .await
            .expect_err("closed loop must fail");
        assert_eq!(
            error,
            ReloadAdminError::Internal("reload loop is not running".to_string())
        );

        let (tx, mut rx) = mpsc::channel(1);
        let admin = ReloadAdminHandle::with_timeout(state(), tx, std::time::Duration::from_secs(1));
        let caller = tokio::spawn(async move { admin.reload_config(true, None).await });
        let request = rx.recv().await.expect("queued request");
        drop(request.reply);
        let error = caller
            .await
            .expect("join")
            .expect_err("dropped reply must fail");
        assert_eq!(
            error,
            ReloadAdminError::Internal("reload request was cancelled".to_string())
        );
    }
}
