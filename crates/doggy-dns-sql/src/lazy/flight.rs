//! Per-key singleflight: one leader runs the fetch, followers wait for its result.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchError {
    Unavailable,
    InvalidReferral,
    Superseded,
}

pub(super) type FlightResult = Result<(super::cache::CachedValue, u32), FetchError>;

#[derive(Clone)]
enum FlightState {
    Queued,
    Running,
    Complete(FlightResult),
}

pub(crate) struct Flights<K> {
    map: Arc<Mutex<HashMap<K, watch::Sender<FlightState>>>>,
}

impl<K> Flights<K> {
    pub(crate) fn new() -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<K: Eq + Hash + Clone> Flights<K> {
    pub(crate) fn in_flight(&self, key: &K) -> bool {
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(key)
    }

    pub(crate) fn join(&self, key: K, queued: bool) -> Flight<K> {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = map.get(&key) {
            Flight {
                leader: false,
                key,
                map: Arc::clone(&self.map),
                receiver: sender.subscribe(),
                finished: false,
            }
        } else {
            let (sender, receiver) = watch::channel(if queued {
                FlightState::Queued
            } else {
                FlightState::Running
            });
            map.insert(key.clone(), sender);
            Flight {
                leader: true,
                key,
                map: Arc::clone(&self.map),
                receiver,
                finished: false,
            }
        }
    }
}

pub(crate) struct Flight<K: Eq + Hash> {
    leader: bool,
    key: K,
    map: Arc<Mutex<HashMap<K, watch::Sender<FlightState>>>>,
    receiver: watch::Receiver<FlightState>,
    finished: bool,
}

impl<K: Eq + Hash + Clone> Flight<K> {
    pub(super) fn key(&self) -> &K {
        &self.key
    }

    pub(crate) fn is_leader(&self) -> bool {
        self.leader
    }

    pub(crate) fn queued(&self) -> bool {
        matches!(*self.receiver.borrow(), FlightState::Queued)
    }

    pub(crate) fn admitted(&self) {
        let map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = map.get(&self.key) {
            sender.send_replace(FlightState::Running);
        }
    }

    pub(super) async fn wait(&mut self) -> FlightResult {
        // Admission wakes queued followers but only completion supplies a result.
        match self
            .receiver
            .wait_for(|state| matches!(state, FlightState::Complete(_)))
            .await
        {
            Ok(state) => match &*state {
                FlightState::Complete(result) => result.clone(),
                _ => unreachable!("wait_for only returns completed flights"),
            },
            Err(_) => Err(FetchError::Unavailable),
        }
    }

    pub(super) fn finish(mut self, result: FlightResult) {
        self.finished = true;
        self.remove_and_signal(FlightState::Complete(result));
    }

    fn remove_and_signal(&self, state: FlightState) {
        if !self.leader {
            return;
        }
        if let Some(sender) = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key)
        {
            let _ = sender.send(state);
        }
    }
}

impl<K: Eq + Hash> Drop for Flight<K> {
    fn drop(&mut self) {
        if self.leader && !self.finished {
            // A cancelled leader must not leave the key behind: followers see the
            // closed channel as a failure, and the next query starts a new flight.
            self.map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_flight_map_is_recovered() {
        let flights = Flights::<u32>::new();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = flights.map.lock().expect("fresh flight map lock");
            panic!("poison the flight map lock");
        }));
        assert!(poisoned.is_err());
        assert!(flights.map.is_poisoned());
        assert!(!flights.in_flight(&1));
        let flight = flights.join(1, false);
        assert!(flight.is_leader());
        assert!(flights.in_flight(&1));
        drop(flight);
        assert!(!flights.in_flight(&1));
    }
}
