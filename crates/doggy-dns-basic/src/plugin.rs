use serde::Deserialize;

/// Defaults a Nacos plugin falls back to when a field is omitted. Validation
/// requires the fields for an enabled plugin, so these also fill the control
/// plane's read-only snapshot.
pub const NACOS_DEFAULT_SERVER_ADDR: &str = "127.0.0.1:8848";
pub const NACOS_DEFAULT_NAMESPACE: &str = "public";
pub const NACOS_DEFAULT_GROUP: &str = "DEFAULT_GROUP";
pub const NACOS_DEFAULT_DNS_ZONE: &str = "nacos.local";

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Nacos,
    Native,
    Forward,
}

impl PluginKind {
    /// The kind's config spelling — the serde `snake_case` name — shared by
    /// validation messages and the control plane's snapshot.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nacos => "nacos",
            Self::Native => "native",
            Self::Forward => "forward",
        }
    }

    /// Whether this kind owns a DNS zone and can therefore carry zone
    /// metadata such as apex NS records. Other registry-backed kinds will
    /// join this set; resolver-only kinds never will.
    pub fn owns_zone(&self) -> bool {
        matches!(self, Self::Nacos)
    }
}

/// Flat plugin config. Each field is optional; only the fields relevant
/// to the plugin's `kind` are used. Unknown fields for a given kind
/// are simply ignored at runtime.
#[derive(Debug, Clone, Deserialize)]
pub struct PluginConfig {
    pub kind: PluginKind,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    // Nacos-specific
    pub server_addr: Option<String>,
    pub namespace: Option<String>,
    pub group: Option<String>,
    pub dns_zone: Option<String>,
    pub service_pattern: Option<String>,
    /// Apex NS targets for the zone. Empty keeps the apex NS query at NODATA.
    #[serde(default)]
    pub nameservers: Vec<String>,
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    // Resolver-specific (native / forward)
    #[serde(default = "default_cache_size")]
    pub cache_size: u32,
    #[serde(default = "default_min_ttl")]
    pub min_ttl: u32,
    #[serde(default = "default_max_ttl")]
    pub max_ttl: u32,
    // Forward-specific
    pub upstream: Option<Vec<String>>,
}

fn default_enabled() -> bool {
    true
}

fn default_ttl() -> u32 {
    6
}

fn default_cache_size() -> u32 {
    4096
}

fn default_min_ttl() -> u32 {
    10
}

fn default_max_ttl() -> u32 {
    300
}
