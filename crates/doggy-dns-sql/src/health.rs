//! Plugin-level source availability flag.

use std::sync::atomic::{AtomicBool, Ordering};

/// Availability signal shared by every zone of one SQL plugin. The refresh task
/// marks it down when a database round fails and up when one succeeds; lookup
/// failures alone do not move it, so one bad name cannot mark the whole source
/// unavailable.
#[derive(Debug, Default)]
pub struct SourceHealth {
    down: AtomicBool,
}

impl SourceHealth {
    /// Returns whether this call changed the state, so callers log transitions
    /// only once instead of on every failed poll.
    pub fn mark_down(&self) -> bool {
        !self.down.swap(true, Ordering::Relaxed)
    }

    pub fn mark_up(&self) -> bool {
        self.down.swap(false, Ordering::Relaxed)
    }

    pub fn is_down(&self) -> bool {
        self.down.load(Ordering::Relaxed)
    }
}
