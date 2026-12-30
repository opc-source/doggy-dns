use super::RecursiveAuthority;
use hickory_proto::op::Query;
use hickory_proto::rr::{Name, RecordType};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Root-reachability state behind `/readyz` and `get_runtime_status`. The
/// generation is checked under the same lock that applies an outcome, so a
/// probe answering for a replaced instance cannot mark its replacement primed;
/// one long-lived probe re-arms after `clear all` instead of being recreated.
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
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    /// Generation-guarded like [`mark_success`](Self::mark_success).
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
        // Borrow through `self`: `this` moves into the task.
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
                    // A full gate is not a probe failure: wait for a permit
                    // rather than report an unreachable root. The permit is
                    // scoped to the resolve call so it drops before any sleep.
                    let (probed, outcome) = {
                        let Some(_permit) = this.gate.clone().try_acquire_owned().ok() else {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        };
                        // `clear all` may swap the recursor while this probe is
                        // in flight; remember which instance it is answering for.
                        let probed = this.prime.generation();
                        let query = Query::query(Name::root(), RecordType::NS);
                        let now = Instant::now();
                        let deadline = now + this.deadline;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_prime_state_lock_is_recovered() {
        let state = PrimeState::default();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.lock();
            panic!("poison the prime state lock");
        }));
        assert!(poisoned.is_err());
        assert!(state.inner.is_poisoned());

        // `/readyz` and `get_runtime_status` read through this lock, so a
        // poisoned guard must not turn every later probe into a panic.
        assert!(!state.primed());
        assert!(state.mark_success(state.generation()));
        assert!(state.primed());
    }
}
