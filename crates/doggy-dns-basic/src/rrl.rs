//! Response Rate Limiting (RRL) policy: TOML form and its compiled matcher.
//!
//! RRL bounds the amplification a spoofed-source UDP response can
//! produce. It is deliberately not a client quota: the key is the masked source
//! address, so a whole `/24` (or `/56`) shares one bucket, exactly the way an
//! attacker's spoofed source range shares the victim's bandwidth.
//!
//! The runtime state (token buckets and the slip counter) lives in
//! `doggy-dns-core`; this crate only validates and parses the policy, so the
//! config stays usable without hickory or tokio.

use crate::acl::{Cidr, CidrIndex, normalize_ip};

/// The largest configured rate per category, in responses per second.
///
/// The kernel path silently clamps rates it cannot represent, so a higher
/// value would limit less than the operator asked for. Validation rejects
/// anything above it; `0` still means unlimited.
pub const MAX_RATE_PER_SECOND: u32 = 1_000_000;

/// The largest configured prefix-row table. Bounds memory for both the
/// userspace limiter and the kernel bucket map (which also caps its total
/// rows across CPUs).
pub const MAX_TABLE_SIZE: usize = 1_000_000;

// The JsonSchema derive generates internal unwrap calls that the workspace
// lint bans; a definitions-only module keeps the allow off hand-written code.
mod wire {
    #![cfg_attr(feature = "schema", allow(clippy::disallowed_methods))]

    use serde::{Deserialize, Serialize};

    /// The `[rrl]` table.
    ///
    /// Unknown keys are rejected, like `[acl]`: a misspelled `nxdomian_per_second`
    /// would otherwise leave the documented default in force and silently weaken
    /// the limiter. Every field defaults, so a partial table still parses.
    #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
    #[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct RrlConfig {
        /// Off by default: RRL changes what a client receives, so an operator opts
        /// in after deciding which rates suit the deployment.
        pub enabled: bool,
        /// Responses per second per client prefix for a positive answer. `0`
        /// means unlimited (the category is never limited); at most
        /// [`MAX_RATE_PER_SECOND`](super::MAX_RATE_PER_SECOND).
        pub positive_per_second: u32,
        /// Responses per second per client prefix for a NODATA (`NOERROR` with no
        /// answer). `0` means unlimited; at most [`MAX_RATE_PER_SECOND`](super::MAX_RATE_PER_SECOND).
        pub nodata_per_second: u32,
        /// Responses per second per client prefix for `NXDOMAIN`. `0` means
        /// unlimited; at most [`MAX_RATE_PER_SECOND`](super::MAX_RATE_PER_SECOND).
        pub nxdomain_per_second: u32,
        /// Responses per second per client prefix for a delegation referral. `0`
        /// means unlimited; at most [`MAX_RATE_PER_SECOND`](super::MAX_RATE_PER_SECOND).
        pub referral_per_second: u32,
        /// Other UDP errors, including early refusals.
        pub errors_per_second: u32,
        /// Aggregate responses per prefix, including slips. Zero disables this cap.
        pub all_per_second: u32,
        /// Aggregate DNS payload bytes per prefix. Zero disables this cap.
        pub bytes_per_second: u32,
        /// Bucket capacity in seconds: a prefix may burst `rate * window_secs`
        /// responses, then refills at `rate` per second. Must be greater than 0.
        pub window_secs: u32,
        /// `0` drops every over-limit response. `N` sends a truncated (`TC=1`)
        /// response for every Nth over-limit one and drops the rest, so a legitimate
        /// client retries over TCP while an attacker's spoofed victims get nothing.
        pub slip: u32,
        /// IPv4 aggregation prefix. Defaults to 24: a /24 is the smallest block an
        /// attacker can usually fill with spoofed sources.
        pub ipv4_prefix_len: u8,
        /// IPv6 aggregation prefix. Defaults to 56, one site's allocation.
        pub ipv6_prefix_len: u8,
        /// Count and expose over-limit responses without suppressing them. Use it
        /// to tune the rates against real traffic before enforcing them.
        pub log_only: bool,
        /// CIDRs that are never limited, for example a monitoring or secondary
        /// resolver address. Same syntax as `[acl]`; IPv4-mapped literals are
        /// rejected for the same reason.
        pub exempt_clients: Vec<String>,
        /// Maximum userspace prefix rows. At capacity, admitting a new prefix
        /// evicts the oldest admitted prefix (FIFO). Greater than 0 and at most
        /// [`MAX_TABLE_SIZE`](super::MAX_TABLE_SIZE).
        pub max_table_size: usize,
    }
}

pub use wire::RrlConfig;

impl Default for RrlConfig {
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

/// A validated `[rrl]` policy with its exempt CIDRs parsed.
#[derive(Debug, Clone)]
pub struct CompiledRrl {
    config: RrlConfig,
    exempt: Vec<Cidr>,
    exempt_index: CidrIndex<()>,
}

impl RrlConfig {
    /// Parse the exempt CIDRs and reject values the runtime cannot use.
    ///
    /// Called even when `enabled = false`, like `[acl]`, so a dormant table with
    /// a bad prefix or CIDR fails at startup instead of the day it is switched
    /// on.
    pub fn compile(&self) -> Result<CompiledRrl, String> {
        for (field, rate) in [
            ("positive_per_second", self.positive_per_second),
            ("nodata_per_second", self.nodata_per_second),
            ("nxdomain_per_second", self.nxdomain_per_second),
            ("referral_per_second", self.referral_per_second),
            ("errors_per_second", self.errors_per_second),
            ("all_per_second", self.all_per_second),
        ] {
            if rate > MAX_RATE_PER_SECOND {
                return Err(format!(
                    "rrl.{field} must be at most {MAX_RATE_PER_SECOND}, got {rate}"
                ));
            }
        }
        if self.ipv4_prefix_len > 32 {
            return Err(format!(
                "rrl.ipv4_prefix_len must be at most 32, got {}",
                self.ipv4_prefix_len
            ));
        }
        if self.ipv6_prefix_len > 128 {
            return Err(format!(
                "rrl.ipv6_prefix_len must be at most 128, got {}",
                self.ipv6_prefix_len
            ));
        }
        if self.window_secs == 0 {
            return Err("rrl.window_secs must be greater than 0".to_string());
        }
        if self.max_table_size == 0 {
            return Err("rrl.max_table_size must be greater than 0".to_string());
        }
        if self.max_table_size > MAX_TABLE_SIZE {
            return Err(format!(
                "rrl.max_table_size must be at most {MAX_TABLE_SIZE}, got {}",
                self.max_table_size
            ));
        }
        let exempt = self
            .exempt_clients
            .iter()
            .map(|value| {
                Cidr::parse(value)
                    .map_err(|error| format!("rrl.exempt_clients entry '{value}': {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let exempt_index = CidrIndex::from_rules(exempt.iter().map(|cidr| (*cidr, ())));
        Ok(CompiledRrl {
            config: self.clone(),
            exempt,
            exempt_index,
        })
    }
}

impl CompiledRrl {
    pub fn config(&self) -> &RrlConfig {
        &self.config
    }

    pub fn exempt(&self) -> &[Cidr] {
        &self.exempt
    }

    /// Whether `ip` matches an exempt CIDR. IPv4-mapped IPv6 addresses are
    /// normalized first, and the indexed lookup costs one probe per configured
    /// prefix length instead of a scan over every rule.
    pub fn is_exempt(&self, ip: std::net::IpAddr) -> bool {
        self.exempt_index
            .lookup_normalized(normalize_ip(ip))
            .is_some()
    }
}
