//! Per-key singleflight: one leader runs the fetch, followers wait for its result.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) enum FlightState {
    Queued,
    Running,
    Succeeded(super::cache::CachedValue, u64),
    Failed,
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
            .expect("flight map poisoned")
            .contains_key(key)
    }

    pub(crate) fn join(&self, key: K, queued: bool) -> Flight<K> {
        let mut map = self.map.lock().expect("flight map poisoned");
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
    pub(crate) fn is_leader(&self) -> bool {
        self.leader
    }

    pub(crate) fn queued(&self) -> bool {
        matches!(*self.receiver.borrow(), FlightState::Queued)
    }

    pub(crate) fn admitted(&self) {
        let map = self.map.lock().expect("flight map poisoned");
        if let Some(sender) = map.get(&self.key) {
            sender.send_replace(FlightState::Running);
        }
    }

    pub(crate) async fn wait(&mut self) -> FlightState {
        // Admission wakes queued followers but only completion supplies a result.
        self.receiver
            .wait_for(|state| matches!(state, FlightState::Succeeded(..) | FlightState::Failed))
            .await
            .map_or(FlightState::Failed, |state| state.clone())
    }

    pub(crate) fn finish(mut self, state: FlightState) {
        self.finished = true;
        self.remove_and_signal(state);
    }

    fn remove_and_signal(&self, state: FlightState) {
        if !self.leader {
            return;
        }
        if let Some(sender) = self
            .map
            .lock()
            .expect("flight map poisoned")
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
                .expect("flight map poisoned")
                .remove(&self.key);
        }
    }
}
