//! Runtime ACL contract behind the MCP `set_acl` tool.

pub use doggy_dns_basic::{AclAction, AclConfig as AclPolicy, AclDefault};

use serde::Serialize;

/// Current policy plus the counters it has produced since startup.
#[derive(Debug, Clone, Serialize)]
pub struct AclState {
    pub policy: AclPolicy,
    pub denied: u64,
    pub dropped: u64,
}

/// Why an ACL control call failed: the caller's policy (a CIDR that does not
/// parse) or the server refusing for its own reasons.
pub use crate::admin::AdminError as AclAdminError;

/// Control surface the MCP `set_acl` tool operates on; the binary adapts its
/// `Acl` to it so the tool and the query path share one policy.
pub trait AclAdmin: Send + Sync {
    fn current(&self) -> AclState;
    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError>;
    /// Restoring the startup policy is infallible for the binary's adapter: that
    /// policy was compiled when the process started.
    fn reset(&self) -> Result<AclState, AclAdminError>;

    fn set_cancellable(
        &self,
        policy: AclPolicy,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<AclState, AclAdminError> {
        if !cancel.begin_apply() {
            return Err(AclAdminError::Internal(
                "ACL policy override was cancelled before it applied".to_string(),
            ));
        }
        self.set(policy)
    }

    fn reset_cancellable(
        &self,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<AclState, AclAdminError> {
        if !cancel.begin_apply() {
            return Err(AclAdminError::Internal(
                "ACL policy override was cancelled before it applied".to_string(),
            ));
        }
        self.reset()
    }
}
