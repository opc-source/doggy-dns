//! Runtime RRL contract behind the MCP `set_rrl` tool.

mod wire {
    // The `JsonSchema` derive's generated impl calls `unwrap`, which this
    // workspace bans; the allow covers that impl and nothing hand-written.
    #![allow(clippy::disallowed_methods)]

    use rmcp::schemars;
    use serde::{Deserialize, Serialize};

    /// Whole RRL policy the `set_rrl` tool replaces in one step. Field names
    /// match `[rrl]` in the config file.
    ///
    /// `max_table_size` bounds the userspace table only: the kernel bucket map
    /// has a fixed capacity, because a BPF map cannot be resized at runtime.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    #[serde(default, deny_unknown_fields)]
    pub struct RrlPolicy {
        pub enabled: bool,
        pub positive_per_second: u32,
        pub nodata_per_second: u32,
        pub nxdomain_per_second: u32,
        pub referral_per_second: u32,
        /// Other UDP errors, including early refusals.
        pub errors_per_second: u32,
        /// Aggregate responses per prefix, including slips. Zero disables this cap.
        pub all_per_second: u32,
        /// Aggregate DNS payload bytes per prefix. Zero disables this cap.
        pub bytes_per_second: u32,
        pub window_secs: u32,
        pub slip: u32,
        pub ipv4_prefix_len: u8,
        pub ipv6_prefix_len: u8,
        pub log_only: bool,
        pub exempt_clients: Vec<String>,
        pub max_table_size: usize,
    }

    impl Default for RrlPolicy {
        fn default() -> Self {
            Self {
                enabled: false,
                positive_per_second: 5,
                nodata_per_second: 5,
                nxdomain_per_second: 5,
                referral_per_second: 5,
                errors_per_second: 5,
                all_per_second: 0,
                bytes_per_second: 0,
                window_secs: 15,
                slip: 2,
                ipv4_prefix_len: 24,
                ipv6_prefix_len: 56,
                log_only: false,
                exempt_clients: Vec::new(),
                max_table_size: 200_000,
            }
        }
    }
}

pub use wire::RrlPolicy;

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
}
