//! Shared writer-serialized policy switch for ACL and RRL.
//!
//! Each policy keeps a configured baseline beside an optional runtime override.
//! Readers load one immutable effective policy through an `ArcSwap` plus an
//! enabled flag armed after publication; writers serialize on one mutex so two
//! concurrent changes cannot interleave their policy and flag stores.

use arc_swap::{ArcSwap, Guard};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

pub(super) struct PolicyState<T> {
    pub(super) baseline: Arc<T>,
    pub(super) override_policy: Option<Arc<T>>,
}

pub(super) struct PolicyCell<T> {
    enabled: AtomicBool,
    effective: ArcSwap<T>,
    writer: Mutex<PolicyState<T>>,
}

pub(super) struct PolicyWriter<'a, T> {
    pub(super) state: MutexGuard<'a, PolicyState<T>>,
}

impl<T> PolicyCell<T> {
    pub(super) fn new(initial: Arc<T>, enabled: bool) -> Self {
        let baseline = Arc::clone(&initial);
        Self {
            enabled: AtomicBool::new(enabled),
            effective: ArcSwap::from(initial),
            writer: Mutex::new(PolicyState {
                baseline,
                override_policy: None,
            }),
        }
    }

    pub(super) fn load(&self) -> Guard<Arc<T>> {
        self.effective.load()
    }

    pub(super) fn load_full(&self) -> Arc<T> {
        self.effective.load_full()
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(super) fn store_effective(&self, effective: &Arc<T>) {
        self.effective.store(Arc::clone(effective));
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    /// Publish one complete policy and arm the fast-path flag after it, so a
    /// query never observes the flag before the matching policy.
    pub(super) fn publish(&self, effective: &Arc<T>, enabled: bool) {
        self.store_effective(effective);
        self.set_enabled(enabled);
    }

    pub(super) fn writer(&self) -> PolicyWriter<'_, T> {
        PolicyWriter {
            state: self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }

    pub(super) fn try_writer(&self) -> Option<PolicyWriter<'_, T>> {
        match self.writer.try_lock() {
            Ok(state) => Some(PolicyWriter { state }),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(error)) => Some(PolicyWriter {
                state: error.into_inner(),
            }),
        }
    }
}

impl<T> PolicyWriter<'_, T> {
    pub(super) fn active(&self) -> Arc<T> {
        self.state
            .override_policy
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.state.baseline))
    }

    pub(super) fn set_override(&mut self, policy: Option<Arc<T>>) {
        self.state.override_policy = policy;
    }

    /// Install a new baseline and return the policy now in force.
    pub(super) fn install_baseline(&mut self, baseline: Arc<T>) -> Arc<T> {
        self.state.baseline = baseline;
        self.active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_writer_returns_none_while_held() {
        let cell = PolicyCell::new(Arc::new(()), true);
        assert!(cell.try_writer().is_some());
        let held = cell.writer();
        assert!(cell.try_writer().is_none());
        drop(held);
        assert!(cell.try_writer().is_some());
    }

    #[test]
    fn a_poisoned_writer_lock_is_recovered() {
        let cell = PolicyCell::new(Arc::new(1u32), true);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cell.writer.lock().expect("fresh policy writer lock");
            panic!("poison the policy writer lock");
        }));
        assert!(poisoned.is_err());
        assert!(cell.writer.is_poisoned());

        let mut writer = cell.writer();
        writer.set_override(Some(Arc::new(2u32)));
        assert_eq!(*writer.active(), 2);
        drop(writer);
        let writer = cell.try_writer().expect("poisoned try_lock recovers");
        assert_eq!(*writer.active(), 2);
    }
}
