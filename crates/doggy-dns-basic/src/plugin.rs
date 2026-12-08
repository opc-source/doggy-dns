use serde::Deserialize;

/// Defaults a Nacos plugin falls back to when a field is omitted. Validation
/// requires the fields for an enabled plugin, so these also fill the control
/// plane's read-only snapshot.
pub const NACOS_DEFAULT_SERVER_ADDR: &str = "127.0.0.1:8848";
pub const NACOS_DEFAULT_NAMESPACE: &str = "public";
pub const NACOS_DEFAULT_GROUP: &str = "DEFAULT_GROUP";
pub const NACOS_DEFAULT_DNS_ZONE: &str = "nacos.local";

/// Defaults a SQL plugin falls back to when a field is omitted. They stay out of
/// the config file so a deployment that never sets them cannot drift from the
/// binary's own tuning.
pub const SQL_DEFAULT_METADATA_REFRESH_SECS: u64 = 5;
pub const SQL_DEFAULT_QUERY_TIMEOUT_SECS: u64 = 3;
pub const SQL_DEFAULT_MAX_CONNECTIONS: u32 = 4;
pub const SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS: usize = 256;
pub const SQL_DEFAULT_MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
pub const SQL_DEFAULT_MAX_STALE_SECS: u64 = 3_600;
pub const SQL_DEFAULT_MIN_CACHE_TTL_SECS: u64 = 0;

/// One SQL plugin's effective tuning: every knob `[[plugins]]` may override,
/// already resolved to the configured value or its default. The binary and the
/// control plane read the same struct, so neither restates a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlTuning {
    pub metadata_refresh_interval_secs: u64,
    pub query_timeout_secs: u64,
    pub max_connections: u32,
    pub max_inflight_lookups: usize,
    pub cache_size: u32,
    pub max_cache_bytes: u64,
    pub max_stale_secs: u64,
    pub min_cache_ttl_secs: u64,
    pub negative_cache_ttl_secs: Option<u32>,
}

/// The TTL on the RFC 8482 minimal `ANY` answer. RFC 8482 §4.2 leaves the value
/// to the operator: long enough that a resolver caches it and stops repeating
/// the query, short enough that a policy change is not pinned for long.
pub const MINIMAL_ANY_TTL: u32 = 300;

/// How a zone owner answers a `QTYPE=ANY` query. `Minimal` — the default —
/// returns one synthesized `HINFO` (`RFC8482`, empty OS) at the qname instead
/// of expanding every RRset, which removes the amplification lever RFC 8482
/// describes. `Full` expands every RRset at the name.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AnyPolicy {
    #[default]
    Minimal,
    Full,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Nacos,
    Native,
    Forward,
    Sql,
}

impl PluginKind {
    /// The kind's config spelling — the serde `snake_case` name — shared by
    /// validation messages and the control plane's snapshot.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nacos => "nacos",
            Self::Native => "native",
            Self::Forward => "forward",
            Self::Sql => "sql",
        }
    }

    /// Whether this kind owns a DNS zone and can therefore carry zone
    /// metadata such as apex NS records. Other registry-backed kinds will
    /// join this set; resolver-only kinds never will.
    pub fn owns_zone(&self) -> bool {
        matches!(self, Self::Nacos | Self::Sql)
    }

    /// Whether this kind reads `[[plugins]].any`. SQL is the only data source
    /// answering `ANY` from zone data today; a future one joins here rather
    /// than in the validator.
    pub fn supports_any_policy(&self) -> bool {
        matches!(self, Self::Sql)
    }
}

/// Flat plugin config. Each field is optional; only the fields relevant
/// to the plugin's `kind` are used. Unknown fields for a given kind
/// are simply ignored at runtime.
#[derive(Clone, Deserialize)]
pub struct PluginConfig {
    pub kind: PluginKind,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether this plugin's negative answer is final. For a zone owner,
    /// `false` makes it an overlay: it answers the names it knows (`AA=0`,
    /// `RA=1`) and lets every negative fall through. For a resolver, `false`
    /// hands `NXDOMAIN`/`NODATA` to the next plugin; the response class stays
    /// external (`AA=0`, `RA=1`) either way. Defaults to `true`; a chain no
    /// plugin answers still ends as `REFUSED`.
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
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
    /// SQL: an entry total split across the plugin's lazy zones.
    #[serde(default = "default_cache_size")]
    pub cache_size: u32,
    #[serde(default = "default_min_ttl")]
    pub min_ttl: u32,
    #[serde(default = "default_max_ttl")]
    pub max_ttl: u32,
    // Forward-specific
    pub upstream: Option<Vec<String>>,
    // SQL-specific
    pub database_url: Option<String>,
    /// SQL: how `QTYPE=ANY` is answered. `minimal` (the default) is one
    /// synthesized `HINFO`; `full` expands every RRset at the name.
    pub any: Option<AnyPolicy>,
    /// The zones this plugin serves. A SQL plugin owns all of them, so the
    /// apex NS and SOA come from the database, not from config.
    #[serde(default)]
    pub zones: Vec<String>,
    pub metadata_refresh_interval_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    /// The database pool size: the number of reads that can run at once.
    /// `max_inflight_lookups` bounds how many lookups may queue on the pool,
    /// so the pool, not the semaphore, is the real concurrency limit.
    pub max_connections: Option<u32>,
    /// SQL: a lookup-concurrency total split across the plugin's lazy zones.
    pub max_inflight_lookups: Option<usize>,
    /// SQL: a cache-byte total split across the plugin's lazy zones.
    pub max_cache_bytes: Option<u64>,
    pub max_stale_secs: Option<u64>,
    pub min_cache_ttl_secs: Option<u64>,
    pub negative_cache_ttl_secs: Option<u32>,
}

impl PluginConfig {
    /// Effective SQL tuning: the configured value or its default.
    pub fn sql_tuning(&self) -> SqlTuning {
        SqlTuning {
            metadata_refresh_interval_secs: self
                .metadata_refresh_interval_secs
                .unwrap_or(SQL_DEFAULT_METADATA_REFRESH_SECS),
            query_timeout_secs: self
                .query_timeout_secs
                .unwrap_or(SQL_DEFAULT_QUERY_TIMEOUT_SECS),
            max_connections: self.max_connections.unwrap_or(SQL_DEFAULT_MAX_CONNECTIONS),
            max_inflight_lookups: self
                .max_inflight_lookups
                .unwrap_or(SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS),
            cache_size: self.cache_size,
            max_cache_bytes: self.max_cache_bytes.unwrap_or(SQL_DEFAULT_MAX_CACHE_BYTES),
            max_stale_secs: self.max_stale_secs.unwrap_or(SQL_DEFAULT_MAX_STALE_SECS),
            min_cache_ttl_secs: self
                .min_cache_ttl_secs
                .unwrap_or(SQL_DEFAULT_MIN_CACHE_TTL_SECS),
            negative_cache_ttl_secs: self.negative_cache_ttl_secs,
        }
    }
}

/// `database_url` may carry credentials in a URL or a path an operator would
/// rather not see, so `Debug` redacts it. The field is still public and every
/// consumer reads it directly.
impl std::fmt::Debug for PluginConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginConfig")
            .field("kind", &self.kind)
            .field("enabled", &self.enabled)
            .field("authoritative", &self.authoritative)
            .field("dns_zone", &self.dns_zone)
            .field("zones", &self.zones)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

fn default_enabled() -> bool {
    true
}

/// Every kind owns its negative answer by default; `false` turns a zone owner
/// into an overlay or hands a resolver's negatives to the next plugin.
fn default_authoritative() -> bool {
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
