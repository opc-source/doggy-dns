//! Error and cancellation shared by the runtime admin tools (`set_acl`,
//! `set_rrl`, `set_log_level`, `explain_query`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

const PENDING: u8 = 0;
const APPLYING: u8 = 1;
const CANCELLED: u8 = 2;

/// Cancellation signal for an override task that outlived its caller's wait.
/// `begin_apply` and `cancel` race through one atomic so a task that has not
/// started its mutation refuses to apply, while an apply already in flight is
/// reported as such instead of claiming it did not happen.
#[derive(Clone, Debug, Default)]
pub struct OverrideCancel(Arc<AtomicU8>);

impl OverrideCancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the caller already cancelled this override.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == CANCELLED
    }

    /// Whether `apply` may proceed. Clears a pending cancellation race by
    /// switching `PENDING` to `APPLYING`; returns false once cancelled first.
    pub fn begin_apply(&self) -> bool {
        match self
            .0
            .compare_exchange(PENDING, APPLYING, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(state) => state == APPLYING,
        }
    }

    /// Mark the task cancelled. Returns true only when an earlier
    /// `begin_apply` won the race and the override may still complete.
    pub fn cancel(&self) -> bool {
        match self
            .0
            .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => false,
            Err(state) => state == APPLYING,
        }
    }
}

/// Why a runtime admin call failed. `Invalid` is the caller's policy and maps
/// to `invalid_params`; `Internal` is the server refusing for its own reasons
/// and maps to `internal_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminError {
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AdminError {}
