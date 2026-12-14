use super::RecursiveAuthority;
use hickory_proto::op::Query;
use hickory_proto::rr::{Name, RecordType};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Root-reachability state behind `/readyz` and `get_runtime_status`.
/// `generation` lets one long-lived probe task re-arm after `clear all`
/// without cancelling and recreating it. The generation is checked inside the
/// same lock that applies an outcome, so a probe answering for a replaced
/// instance cannot mark the replacement primed.
#[derive(Default)]
pub struct PrimeState {
    inner: Mutex<PrimeInner>,
    notify: Notify,
}

#[derive(Default)]
struct PrimeInner {
    primed: bool,
    generation: u64,
    last_error: Option<String>,
    last_success: Option<Instant>,
}

pub struct PrimeSnapshot {
    pub primed: bool,
    pub last_error: Option<String>,
    pub last_success_age_secs: Option<u64>,
}

impl PrimeState {
    fn lock(&self) -> MutexGuard<'_, PrimeInner> {
        self.inner.lock().expect("prime state lock poisoned")
    }

    pub fn primed(&self) -> bool {
        self.lock().primed
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn last_error(&self) -> Option<String> {
        self.lock().last_error.clone()
    }

    pub fn last_success_age_secs(&self) -> Option<u64> {
        self.lock().last_success.map(|at| at.elapsed().as_secs())
    }

    pub fn snapshot(&self) -> PrimeSnapshot {
        let inner = self.lock();
        PrimeSnapshot {
            primed: inner.primed,
            last_error: inner.last_error.clone(),
            last_success_age_secs: inner.last_success.map(|at| at.elapsed().as_secs()),
        }
    }

    /// Record a success for generation `probed`; a no-op returning `false` if
    /// `clear all` installed a newer instance in the meantime.
    pub fn mark_success(&self, probed: u64) -> bool {
        let mut inner = self.lock();
        if inner.generation != probed {
            return false;
        }
        inner.last_error = None;
        inner.last_success = Some(Instant::now());
        inner.primed = true;
        true
    }

    /// `mark_success`'s counterpart; likewise generation-guarded.
    pub fn mark_error(&self, probed: u64, error: String) -> bool {
        let mut inner = self.lock();
        if inner.generation != probed {
            return false;
        }
        inner.last_error = Some(error);
        inner.primed = false;
        true
    }

    /// `clear all` swapped in a fresh recursor: mark it unprobed and wake the
    /// probe task. `notify_one` stores a permit, so a reset that lands before
    /// the waiter registers is not lost.
    pub fn reset_for_new_generation(&self) {
        let mut inner = self.lock();
        inner.last_error = None;
        inner.generation += 1;
        inner.primed = false;
        drop(inner);
        self.notify.notify_one();
    }

    pub async fn wait_for_generation_after(&self, seen: u64) {
        while self.generation() == seen {
            self.notify.notified().await;
        }
    }
}

impl RecursiveAuthority {
    /// Root-reachability probe: one `. NS` resolution, retried with backoff
    /// until it succeeds, then idle until `clear all` bumps the generation.
    /// Each attempt is bounded by the lookup deadline, so an unreachable root
    /// reports an error instead of parking the task with its permit held.
    pub fn spawn_prime(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let this = Arc::clone(self);
        // Spawn through `self` so the borrow does not clash with the `this`
        // move into the future.
        self.executor.spawn(async move {
            let mut seen = this.prime.generation();
            'generation: loop {
                if this.prime.primed() {
                    this.prime.wait_for_generation_after(seen).await;
                    seen = this.prime.generation();
                    continue;
                }
                let mut backoff = Duration::from_secs(1);
                loop {
                    // A full gate is not a probe failure: the probe waits for a
                    // free permit instead of reporting an unreachable root.
                    // The permit is scoped to the resolve call so it is released
                    // before any backoff sleep.
                    let (probed, outcome) = {
                        let Some(_permit) = this.gate.clone().try_acquire_owned().ok() else {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        };
                        // `clear all` may swap the recursor while this probe is
                        // in flight; remember which instance it is answering for.
                        let probed = this.prime.generation();
                        let query = Query::query(Name::root(), RecordType::NS);
                        let now = std::time::Instant::now();
                        let deadline = tokio::time::Instant::now() + this.deadline;
                        let outcome = match tokio::time::timeout_at(
                            deadline,
                            this.current.load_full().resolve(query, now),
                        )
                        .await
                        {
                            Ok(result) => result.map_err(|error| error.to_string()),
                            Err(_) => Err(String::from("root probe deadline exceeded")),
                        };
                        (probed, outcome)
                    };
                    match outcome {
                        Ok(_) => {
                            let recovered = this.prime.last_error().is_some();
                            // The outcome belongs to an instance that is no
                            // longer current: discard it and probe the new
                            // generation.
                            if !this.prime.mark_success(probed) {
                                continue 'generation;
                            }
                            // Transition-only: a repeating failure streak is
                            // reported once, not on every retry.
                            if recovered {
                                tracing::info!(plugin = %this.label, "root probe recovered");
                            }
                            seen = this.prime.generation();
                            continue 'generation;
                        }
                        Err(text) => {
                            let repeated =
                                this.prime.last_error().as_deref() == Some(text.as_str());
                            if !this.prime.mark_error(probed, text.clone()) {
                                continue 'generation;
                            }
                            if !repeated {
                                tracing::warn!(
                                    plugin = %this.label,
                                    error = %text,
                                    "root probe failed"
                                );
                            }
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(Duration::from_secs(60));
                        }
                    }
                }
            }
        })
    }
}
