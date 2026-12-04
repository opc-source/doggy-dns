//! Per-key singleflight: one leader runs the fetch, followers wait for its result.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FlightState {
    Running,
    Succeeded,
    Failed,
}

pub(crate) struct Flights<K> {
    map: Arc<Mutex<HashMap<K, watch::Sender<FlightState>>>>,
}

impl<K> Default for Flights<K> {
    fn default() -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<K: Eq + Hash + Clone> Flights<K> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn in_flight(&self, key: &K) -> bool {
        self.map
            .lock()
            .expect("flight map poisoned")
            .contains_key(key)
    }

    pub(crate) fn join(&self, key: K) -> Flight<K> {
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
            let (sender, receiver) = watch::channel(FlightState::Running);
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

    /// Wait for the leader to settle. A leader that was dropped without
    /// finishing closes the channel, leaving `Running` behind, so the caller
    /// must treat any state but `Succeeded` as a failure.
    pub(crate) async fn wait(&mut self) -> FlightState {
        let _ = self.receiver.changed().await;
        *self.receiver.borrow()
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
