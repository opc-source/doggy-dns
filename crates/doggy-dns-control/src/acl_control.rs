//! Runtime ACL contract behind the MCP `set_acl` tool.

mod wire {
    // The `JsonSchema` derive's generated impl calls `unwrap`, which this
    // workspace bans; the allow covers that impl and nothing hand-written.
    #![allow(clippy::disallowed_methods)]

    use rmcp::schemars;
    use serde::{Deserialize, Serialize};

    /// Verdict for a client the allow and deny lists do not name.
    #[derive(
        Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
    )]
    #[serde(rename_all = "snake_case")]
    pub enum AclDefault {
        Allow,
        #[default]
        Deny,
    }

    /// What the server does with a query it refuses.
    #[derive(
        Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
    )]
    #[serde(rename_all = "snake_case")]
    pub enum AclAction {
        /// Answer `REFUSED`.
        #[default]
        Refuse,
        /// Drop the query without a response.
        Drop,
    }

    /// Whole policy the `set_acl` tool replaces in one step. `deny` wins over
    /// `allow`, both lists are CIDR blocks, and a disabled policy serves
    /// everyone.
    ///
    /// Every field is defaulted, so the struct is deserialised from partial
    /// objects; `deny_unknown_fields` keeps that tolerance from swallowing a
    /// misspelled key (`denny`) or enum value and applying a weaker policy than
    /// the client asked for.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    #[serde(default, deny_unknown_fields)]
    pub struct AclPolicy {
        pub enabled: bool,
        pub default: AclDefault,
        pub allow: Vec<String>,
        pub deny: Vec<String>,
        pub action: AclAction,
    }

    impl Default for AclPolicy {
        fn default() -> Self {
            Self {
                enabled: false,
                default: AclDefault::Deny,
                allow: Vec::new(),
                deny: Vec::new(),
                action: AclAction::Refuse,
            }
        }
    }
}

pub use wire::{AclAction, AclDefault, AclPolicy};

use serde::Serialize;

/// Current policy plus the counters it has produced since startup.
#[derive(Debug, Clone, Serialize)]
pub struct AclState {
    pub policy: AclPolicy,
    pub denied: u64,
    pub dropped: u64,
}

/// Why an ACL control call failed. `Invalid` is the caller's policy (a CIDR
/// that does not parse) and maps to `invalid_params`; `Internal` is the server
/// refusing for its own reasons and maps to `internal_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclAdminError {
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for AclAdminError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AclAdminError {}

/// Control surface the MCP `set_acl` tool operates on; the binary adapts its
/// `Acl` to it so the tool and the query path share one policy.
pub trait AclAdmin: Send + Sync {
    fn current(&self) -> AclState;
    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError>;
    /// Restoring the startup policy is infallible for the binary's adapter: that
    /// policy was compiled when the process started.
    fn reset(&self) -> Result<AclState, AclAdminError>;
}
