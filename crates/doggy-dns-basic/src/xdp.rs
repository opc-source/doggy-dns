use serde::Deserialize;
use std::fmt;

/// Whether the loaded XDP program attaches itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum XdpAttachMode {
    /// Attach to the configured interface at startup.
    #[default]
    Auto,
    /// Load only; leave attachment to an external tool.
    Manual,
}

impl fmt::Display for XdpAttachMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        })
    }
}

/// Which XDP hook the loader requests when it attaches to an interface.
///
/// Distinct from [`XdpAttachMode`], which decides whether the process attaches
/// at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum XdpHookMode {
    /// Let the kernel choose (generic or native when the driver supports it).
    #[default]
    Auto,
    /// Require native driver XDP.
    Native,
}

impl fmt::Display for XdpHookMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::Native => "native",
        })
    }
}

/// What an expired cache entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum XdpRefreshMode {
    /// Pass every expired query to userspace.
    Off,
    /// Replay the expired entry while one query per lease refreshes it.
    #[default]
    Stale,
}

impl fmt::Display for XdpRefreshMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::Stale => "stale",
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct XdpConfig {
    pub enabled: bool,
    pub interface: String,
    pub cache_size: u32,
    pub positive_ttl: u64,
    pub negative_ttl: u64,
    pub refresh_mode: XdpRefreshMode,
    pub refresh_lease_secs: u64,
    pub attach_mode: XdpAttachMode,
    pub hook_mode: XdpHookMode,
    pub pin_path: String,
}

impl Default for XdpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interface: String::new(),
            cache_size: 65536,
            positive_ttl: 30,
            negative_ttl: 30,
            // Nacos advertises a 6 s TTL; a 2 s lease bounds retries of an
            // expired hot entry to one leader per lease, not one per query.
            refresh_mode: XdpRefreshMode::Stale,
            refresh_lease_secs: 2,
            attach_mode: XdpAttachMode::Auto,
            hook_mode: XdpHookMode::Auto,
            pin_path: "/sys/fs/bpf/doggy-dns/dns_cache".to_string(),
        }
    }
}
