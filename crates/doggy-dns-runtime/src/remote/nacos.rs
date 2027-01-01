use super::Wake;
use super::lkg;
use crate::reload::{Deadline, ReloadError};
use anyhow::{Context, Result, anyhow};
use doggy_dns_basic::remote::MAX_RUNTIME_BYTES;
use doggy_dns_basic::{Bootstrap, LoadedConfig, Source};
use doggy_dns_control::live::{ConfigSignal, LiveState};
use doggy_dns_control::reload_control::LoadedFrom;
use doggy_dns_nacos::config_watcher::NacosConfigWatcher;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[derive(Clone, Copy)]
struct Status {
    revision: u64,
    lkg: bool,
    available: bool,
    rejected: bool,
}

/// Whether `start_watching` has been attempted. The SDK has no listener
/// removal API, so a failed or timed-out registration is not retried: a
/// second `add_listener` call could register the listener twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Subscription {
    #[default]
    Unregistered,
    Attempted,
    Subscribed,
}

impl Subscription {
    fn needs_registration(self) -> bool {
        matches!(self, Self::Unregistered)
    }

    fn begin_registration(self) -> Self {
        match self {
            Self::Unregistered => Self::Attempted,
            other => other,
        }
    }

    fn registered(self) -> Self {
        match self {
            Self::Attempted => Self::Subscribed,
            other => other,
        }
    }
}

pub(crate) struct Remote {
    bootstrap: Arc<Bootstrap>,
    client: NacosConfigWatcher,
    store: lkg::Store,
    writer: Option<lkg::Writer>,
    status: watch::Sender<Status>,
    updates_tx: watch::Sender<Option<Arc<str>>>,
    updates_rx: watch::Receiver<Option<Arc<str>>>,
    subscription: Subscription,
    accepted: Arc<str>,
    retry: u64,
    lkg_applied_at: Option<u64>,
}

fn retry_delay(seconds: u64) -> Duration {
    let base = Duration::from_secs(seconds);
    if seconds == 0 {
        return base;
    }
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let tick = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    let jitter_ms = x % (seconds.saturating_mul(250) + 1);
    base + Duration::from_millis(jitter_ms)
}

const READ_DEADLINE: Duration = Duration::from_secs(5);

/// Without a registered listener no notification will arrive, so keep polling
/// on the retry timer even after a successful read cleared `retry`.
fn wait_timeout_secs(subscription: Subscription, retry: u64) -> Option<u64> {
    if subscription == Subscription::Subscribed && retry == 0 {
        None
    } else {
        Some(if retry == 0 { 5 } else { retry })
    }
}

async fn read_config(client: &NacosConfigWatcher, timeout: Duration) -> Result<Arc<str>> {
    let content = tokio::time::timeout(timeout, client.get_current_config())
        .await
        .map_err(|_| anyhow!("Nacos config read timed out"))??;
    Ok(content.into())
}

async fn compose(
    bootstrap: Arc<Bootstrap>,
    raw: Arc<str>,
    timeout: Duration,
) -> Result<Option<LoadedConfig>> {
    if raw.len() > MAX_RUNTIME_BYTES || raw.trim().is_empty() {
        return Ok(None);
    }
    // Validation failures are recoverable. Propagate task failures separately.
    let validated = tokio::task::spawn_blocking(move || bootstrap.compose(&raw).ok());
    tokio::time::timeout(timeout, validated)
        .await
        .map_err(|_| anyhow!("Nacos runtime configuration validation timed out"))?
        .map_err(Into::into)
}

fn accept_composed(result: Result<Option<LoadedConfig>>) -> Result<LoadedConfig, ReloadError> {
    let loaded = result
        .map_err(|error| {
            ReloadError::failed(error.context("Nacos runtime configuration validation failed"))
        })?
        .context("invalid Nacos runtime configuration")
        .map_err(ReloadError::rejected)?;
    Ok(loaded)
}

pub(super) async fn connect(bootstrap: Arc<Bootstrap>) -> Result<super::Startup> {
    let config = &bootstrap.nacos;
    let store = lkg::Store::new(&config.cache_dir, lkg::source_id(config));
    let client = NacosConfigWatcher::new(config)
        .await
        .context("failed to start Nacos ConfigService")?;
    let response = read_config(&client, READ_DEADLINE).await;
    let available = response.is_ok();
    let (accepted, loaded, lkg, rejected, lkg_applied_at) = match response {
        Ok(raw) => match compose(bootstrap.clone(), raw.clone(), READ_DEADLINE).await {
            Ok(Some(loaded)) => (raw, loaded, false, false, None),
            Ok(None) => {
                let (raw, loaded, applied_at) = restore_lkg(&store, &bootstrap)
                    .await
                    .context("invalid Nacos runtime configuration and no valid LKG")?;
                (raw, loaded, true, true, Some(applied_at))
            }
            Err(error) => {
                let (raw, loaded, applied_at) =
                    restore_lkg(&store, &bootstrap).await.map_err(|_| {
                        error.context(
                            "Nacos runtime configuration validation failed and no valid LKG",
                        )
                    })?;
                (raw, loaded, true, false, Some(applied_at))
            }
        },
        Err(error) => {
            let (raw, loaded, applied_at) = restore_lkg(&store, &bootstrap)
                .await
                .map_err(|_| error.context("Nacos unavailable and no valid LKG"))?;
            (raw, loaded, true, false, Some(applied_at))
        }
    };
    let status = watch::channel(Status {
        revision: 0,
        lkg,
        available,
        rejected,
    })
    .0;
    let (updates_tx, updates_rx) = watch::channel(None);
    Ok(super::Startup {
        loaded,
        remote: Some(Remote {
            bootstrap,
            client,
            store,
            writer: None,
            status,
            updates_tx,
            updates_rx,
            subscription: Subscription::Unregistered,
            accepted,
            retry: 0,
            lkg_applied_at,
        }),
    })
}

async fn restore_lkg(
    store: &lkg::Store,
    bootstrap: &Arc<Bootstrap>,
) -> Result<(Arc<str>, LoadedConfig, u64)> {
    let (content, applied_at) = store.read_with_applied_at().await?;
    let raw: Arc<str> = content.into();
    let loaded = compose(bootstrap.clone(), raw.clone(), READ_DEADLINE)
        .await?
        .context("LKG failed validation")?;
    Ok((raw, loaded, applied_at))
}

impl Remote {
    pub(crate) fn loaded_from(&self) -> LoadedFrom {
        if self.status.borrow().lkg {
            LoadedFrom::Lkg
        } else {
            LoadedFrom::Nacos
        }
    }

    pub(crate) fn lkg_since(&self) -> Option<u64> {
        self.status
            .borrow()
            .lkg
            .then_some(self.lkg_applied_at)
            .flatten()
    }

    pub(crate) fn persisted_probe(
        &self,
    ) -> Option<Box<dyn Fn() -> (bool, bool, bool, bool) + Send + Sync>> {
        let writer = self.writer.as_ref()?;
        let persisted = writer.persisted.clone();
        let status = self.status.subscribe();
        Some(Box::new(move || {
            let status = *status.borrow();
            (
                persisted.load(Ordering::Acquire) == status.revision,
                status.available,
                status.lkg,
                status.rejected,
            )
        }))
    }

    pub(crate) async fn dry_run_candidate(&self) -> Result<LoadedConfig, ReloadError> {
        let observed = read_config(&self.client, READ_DEADLINE)
            .await
            .map_err(|error| ReloadError::failed(error.context("Nacos read failed")))?;
        compose(self.bootstrap.clone(), observed, READ_DEADLINE)
            .await
            .map_err(ReloadError::failed)?
            .context("invalid Nacos runtime configuration")
            .map_err(ReloadError::rejected)
    }

    /// Called only after the DNS sockets have bound. Never re-date a recovered LKG.
    pub fn start(
        &mut self,
        live: &mut LiveState,
        on_persist_failure: Option<super::PersistFailureRecorder>,
    ) -> JoinHandle<()> {
        let (writer, task) = lkg::Writer::start(self.store.clone(), on_persist_failure);
        let persisted = writer.persisted.clone();
        let status = self.status.subscribe();
        live.register_config(move || {
            let s = *status.borrow();
            ConfigSignal {
                source: Source::Nacos.as_str().to_string(),
                available: s.available,
                lkg_active: s.lkg,
                rejected: s.rejected,
                persisted: persisted.load(Ordering::Acquire) == s.revision,
            }
        });
        self.writer = Some(writer);
        let status = *self.status.borrow();
        if status.lkg {
            tracing::warn!(
                rejected = status.rejected,
                "serving last-known-good runtime configuration"
            );
        } else {
            self.persist();
        }
        task
    }

    fn persist(&mut self) {
        self.status.send_modify(|s| s.revision += 1);
        self.writer
            .as_ref()
            .expect("writer started after bind")
            .submit(self.status.borrow().revision, self.accepted.clone());
    }

    pub async fn wait(&mut self) -> Wake {
        let changed = match wait_timeout_secs(self.subscription, self.retry) {
            None => self.updates_rx.changed().await.is_ok(),
            Some(seconds) => matches!(
                tokio::time::timeout(retry_delay(seconds), self.updates_rx.changed()).await,
                Ok(Ok(()))
            ),
        };
        if changed {
            Wake::Notified(self.updates_rx.borrow_and_update().clone())
        } else {
            Wake::Poll
        }
    }

    async fn read(
        &mut self,
        deadline: Deadline,
        stage: &'static str,
    ) -> Result<Arc<str>, ReloadError> {
        let timeout = deadline.bounded(stage, READ_DEADLINE)?;
        match read_config(&self.client, timeout).await {
            Ok(text) => {
                self.retry = 0;
                self.status.send_modify(|s| s.available = true);
                Ok(text)
            }
            Err(error) => {
                self.retry = (self.retry * 2).clamp(1, 60);
                self.status.send_modify(|s| s.available = false);
                Err(ReloadError::failed(error.context("Nacos read failed")))
            }
        }
    }

    pub async fn reload(
        &mut self,
        notified: Option<Arc<str>>,
        expected_generation: Option<u64>,
        coordinator: &mut crate::reload::Coordinator,
        dns: &tokio::runtime::Handle,
    ) -> Result<bool, ReloadError> {
        let deadline = Deadline::new();
        if self.subscription.needs_registration() {
            let budget = deadline.bounded("Nacos subscription", READ_DEADLINE)?;
            // Mark the attempt before awaiting so a timeout or error cannot
            // trigger a second `add_listener` on the next reload.
            self.subscription = self.subscription.begin_registration();
            let updates = self.updates_tx.clone();
            let watched = tokio::time::timeout(
                budget,
                self.client.start_watching(move |content| {
                    updates.send_replace(Some(Arc::from(content)));
                }),
            )
            .await;
            let failure = match watched {
                Ok(Ok(())) => {
                    self.subscription = self.subscription.registered();
                    None
                }
                Ok(Err(error)) => Some(error.context("Nacos subscription failed")),
                Err(_) => Some(anyhow!("Nacos subscription timed out")),
            };
            if let Some(error) = failure {
                tracing::warn!(
                    "Nacos subscription will not be retried; periodic reads and SIGHUP continue without listener notifications"
                );
                self.retry = (self.retry * 2).clamp(1, 60);
                self.status.send_modify(|s| s.available = false);
                return Err(ReloadError::failed(error));
            }
        }
        let mut notified = notified;
        let mut updated = false;
        loop {
            deadline.check("remote prepare")?;
            let observed = match notified.take() {
                Some(content) if content != self.accepted => content,
                _ => self.read(deadline, "remote read").await?,
            };
            if observed == self.accepted {
                break;
            }
            // Cheap precheck before compose/prepare: a stale notification must
            // not construct SQL/recursive pools or subscriptions for a
            // candidate the remote snapshot has already replaced.
            if self.read(deadline, "remote precheck").await? != observed {
                continue;
            }
            let validation_budget = deadline.bounded("remote validation", READ_DEADLINE)?;
            let prepared = async {
                let loaded = accept_composed(
                    compose(self.bootstrap.clone(), observed.clone(), validation_budget).await,
                )?;
                coordinator.prepare(loaded, dns, deadline).await
            }
            .await
            .inspect_err(|error| {
                if error.marks_rejected() {
                    self.status.send_modify(|s| s.rejected = true);
                }
            })?;

            if self.read(deadline, "remote recheck").await? != observed {
                continue;
            }
            deadline.check("remote commit")?;
            updated = coordinator
                .commit(prepared, expected_generation, deadline)
                .await?;
            self.accepted = observed;
            self.persist();
            break;
        }
        self.retry = 0;
        if self.status.borrow().lkg {
            tracing::info!("Nacos configuration source recovered");
        }
        self.status.send_modify(|s| {
            s.lkg = false;
            s.rejected = false;
        });
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_validation_failures_keep_rejected_and_failed_distinct() {
        let failed = accept_composed(Err(anyhow!("validation timed out")))
            .err()
            .expect("failed");
        assert_eq!(failed.kind(), "failed");
        assert!(!failed.marks_rejected());
        let rejected = accept_composed(Ok(None)).err().expect("rejected");
        assert_eq!(rejected.kind(), "rejected");
        assert!(rejected.marks_rejected());
    }

    #[test]
    fn subscription_registration_is_attempted_at_most_once() {
        let mut subscription = Subscription::Unregistered;
        assert!(subscription.needs_registration());
        subscription = subscription.begin_registration();
        assert_eq!(subscription, Subscription::Attempted);
        assert!(
            !subscription.needs_registration(),
            "a failed or timed-out attempt must not register again"
        );
        assert_eq!(
            subscription.begin_registration(),
            Subscription::Attempted,
            "repeated attempts keep the attempted state"
        );
        subscription = subscription.registered();
        assert_eq!(subscription, Subscription::Subscribed);
        assert!(!subscription.needs_registration());
        assert_eq!(subscription.begin_registration(), Subscription::Subscribed);
    }

    #[test]
    fn wait_polls_whenever_no_listener_is_registered() {
        assert_eq!(wait_timeout_secs(Subscription::Subscribed, 0), None);
        assert_eq!(wait_timeout_secs(Subscription::Subscribed, 7), Some(7));
        assert_eq!(wait_timeout_secs(Subscription::Attempted, 0), Some(5));
        assert_eq!(wait_timeout_secs(Subscription::Attempted, 7), Some(7));
        assert_eq!(wait_timeout_secs(Subscription::Unregistered, 0), Some(5));
    }

    #[test]
    fn retry_delay_keeps_the_exponential_window_and_adds_jitter() {
        assert_eq!(retry_delay(0), Duration::ZERO);
        for seconds in [1u64, 2, 4, 60] {
            let min = Duration::from_secs(seconds);
            let max = Duration::from_millis(seconds * 1250);
            let mut seen = std::collections::HashSet::new();
            for _ in 0..64 {
                let delay = retry_delay(seconds);
                assert!(delay >= min && delay <= max, "{seconds}: {delay:?}");
                seen.insert(delay);
            }
            assert!(seen.len() > 1, "retry delay must be jittered at {seconds}s");
        }
    }
}
