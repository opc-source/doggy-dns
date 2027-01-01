//! Runtime RRL contract behind the MCP `set_rrl` tool.

pub use doggy_dns_basic::RrlConfig as RrlPolicy;

use serde::Serialize;

/// Current policy plus the counters it has produced since startup.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RrlState {
    pub policy: RrlPolicy,
    /// Every over-limit verdict, `log_only` included.
    pub over_limit: u64,
    pub candidates: u64,
    pub exempt: u64,
    /// Enforcing drops.
    pub dropped: u64,
    /// Enforcing `TC=1` responses.
    pub truncated: u64,
    /// `log_only` verdicts.
    pub logged: u64,
}

/// Why an RRL control call failed: the caller's policy or the server refusing
/// for its own reasons.
pub use crate::admin::AdminError as RrlAdminError;

/// Control surface the MCP `set_rrl` tool operates on; the binary adapts its
/// `Rrl` to it so the tool and the query path share one policy.
pub trait RrlAdmin: Send + Sync {
    fn current(&self) -> RrlState;
    fn set(&self, policy: RrlPolicy) -> Result<RrlState, RrlAdminError>;
    /// Restoring the startup policy is infallible for the binary's adapter: that
    /// policy was compiled when the process started.
    fn reset(&self) -> Result<RrlState, RrlAdminError>;

    fn set_cancellable(
        &self,
        policy: RrlPolicy,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<RrlState, RrlAdminError> {
        if !cancel.begin_apply() {
            return Err(RrlAdminError::Internal(
                "RRL policy override was cancelled before it applied".to_string(),
            ));
        }
        self.set(policy)
    }

    fn reset_cancellable(
        &self,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<RrlState, RrlAdminError> {
        if !cancel.begin_apply() {
            return Err(RrlAdminError::Internal(
                "RRL policy override was cancelled before it applied".to_string(),
            ));
        }
        self.reset()
    }
}
