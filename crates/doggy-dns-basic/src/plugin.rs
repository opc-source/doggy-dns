use serde::Deserialize;

/// Record TTL for a Nacos zone when `[[plugins]].max_ttl` is omitted. A
/// registry answer is synthesized, so there is no upstream TTL to clamp;
/// the resolver ceiling's much longer default would keep a removed instance
/// alive in downstream caches.
pub const PLUGIN_DEFAULT_NACOS_TTL: u32 = 6;
/// Resolver cache entry count when `cache_size` is omitted.
pub const PLUGIN_DEFAULT_CACHE_SIZE: u32 = 65_536;
/// Nacos names kept subscribed when `max_subscriptions` is omitted.
pub const PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS: usize = 65_536;
/// Resolver answer TTL floor when `min_ttl` is omitted.
pub const PLUGIN_DEFAULT_MIN_TTL: u32 = 10;
/// Resolver answer TTL ceiling when `max_ttl` is omitted.
pub const PLUGIN_DEFAULT_MAX_TTL: u32 = 300;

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

/// In-flight recursion limit when a `recursive` plugin omits
/// `max_inflight_lookups`. A recursion storm is load-shed here rather than
/// queued, so the cap is the whole back-pressure story for that kind.
pub const RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS: usize = 1024;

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

impl Default for SqlTuning {
    fn default() -> Self {
        Self {
            metadata_refresh_interval_secs: SQL_DEFAULT_METADATA_REFRESH_SECS,
            query_timeout_secs: SQL_DEFAULT_QUERY_TIMEOUT_SECS,
            max_connections: SQL_DEFAULT_MAX_CONNECTIONS,
            max_inflight_lookups: SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS,
            cache_size: PLUGIN_DEFAULT_CACHE_SIZE,
            max_cache_bytes: SQL_DEFAULT_MAX_CACHE_BYTES,
            max_stale_secs: SQL_DEFAULT_MAX_STALE_SECS,
            min_cache_ttl_secs: SQL_DEFAULT_MIN_CACHE_TTL_SECS,
            negative_cache_ttl_secs: None,
        }
    }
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

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Nacos,
    Native,
    Forward,
    Sql,
    Recursive,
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
            Self::Recursive => "recursive",
        }
    }
}

/// One `[[plugins]]` entry, tagged by `kind`. Each variant lists only the
/// fields that kind reads, so a field belonging to another kind fails
/// deserialisation instead of being silently ignored.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginConfig {
    Nacos(NacosPluginConfig),
    Native(NativePluginConfig),
    Forward(ForwardPluginConfig),
    Sql(SqlPluginConfig),
    Recursive(RecursivePluginConfig),
}

impl PluginConfig {
    /// Stable, case-sensitive identity across chain reordering.
    pub fn name(&self) -> &str {
        match self {
            Self::Nacos(config) => &config.name,
            Self::Native(config) => &config.name,
            Self::Forward(config) => &config.name,
            Self::Sql(config) => &config.name,
            Self::Recursive(config) => &config.name,
        }
    }

    pub fn kind(&self) -> PluginKind {
        match self {
            Self::Nacos(_) => PluginKind::Nacos,
            Self::Native(_) => PluginKind::Native,
            Self::Forward(_) => PluginKind::Forward,
            Self::Sql(_) => PluginKind::Sql,
            Self::Recursive(_) => PluginKind::Recursive,
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Nacos(config) => config.enabled,
            Self::Native(config) => config.enabled,
            Self::Forward(config) => config.enabled,
            Self::Sql(config) => config.enabled,
            Self::Recursive(config) => config.enabled,
        }
    }

    /// Whether this plugin's negative answer is final. For a zone owner,
    /// `false` makes it an overlay: it answers the names it knows (`AA=0`,
    /// `RA=1`) and lets every negative fall through. For a resolver, `false`
    /// hands `NXDOMAIN`/`NODATA` to the next plugin; the response class stays
    /// external (`AA=0`, `RA=1`) either way. Defaults to `true`; a chain no
    /// plugin answers still ends as `REFUSED`.
    pub fn authoritative(&self) -> bool {
        match self {
            Self::Nacos(config) => config.authoritative,
            Self::Native(config) => config.authoritative,
            Self::Forward(config) => config.authoritative,
            Self::Sql(config) => config.authoritative,
            Self::Recursive(config) => config.authoritative,
        }
    }

    /// The zones this plugin is tried for. Empty means every name for a
    /// resolver; an owner has its own required-set rule.
    pub fn zones(&self) -> &[String] {
        match self {
            Self::Nacos(config) => &config.zones,
            Self::Native(config) => &config.zones,
            Self::Forward(config) => &config.zones,
            Self::Sql(config) => &config.zones,
            Self::Recursive(config) => &config.zones,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NacosPluginConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
    #[serde(default)]
    pub zones: Vec<String>,
    pub server_addr: Option<String>,
    pub namespace: Option<String>,
    pub group: Option<String>,
    /// Optional Nacos HTTP auth credentials; both must be set together.
    pub username: Option<String>,
    pub password: Option<String>,
    pub service_pattern: Option<String>,
    /// Cap on names kept subscribed; defaults to 65536.
    pub max_subscriptions: Option<usize>,
    /// Apex NS targets for the zone. Empty keeps the apex NS query at NODATA.
    #[serde(default)]
    pub nameservers: Vec<String>,
    /// Exact TTL for every synthesized record and the negative TTL, because
    /// the registry supplies no TTL to clamp.
    pub max_ttl: Option<u32>,
}

impl std::fmt::Debug for NacosPluginConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NacosPluginConfig")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("authoritative", &self.authoritative)
            .field("zones", &self.zones)
            .field("server_addr", &self.server_addr)
            .field("namespace", &self.namespace)
            .field("group", &self.group)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("service_pattern", &self.service_pattern)
            .field("max_subscriptions", &self.max_subscriptions)
            .field("nameservers", &self.nameservers)
            .field("max_ttl", &self.max_ttl)
            .finish()
    }
}

/// Validate an optional Nacos HTTP auth pair shared by `[[plugins]]` and
/// `[config.nacos]`: both or neither, with a non-blank username and password.
pub(crate) fn validate_nacos_credentials<'a>(
    label: &str,
    username: Option<&'a str>,
    password: Option<&'a str>,
) -> anyhow::Result<Option<(&'a str, &'a str)>> {
    match (username, password) {
        (None, None) => Ok(None),
        (Some(username), Some(password)) => {
            anyhow::ensure!(
                !username.trim().is_empty(),
                "{label}.username must not be blank"
            );
            anyhow::ensure!(
                !password.trim().is_empty(),
                "{label}.password must not be blank"
            );
            Ok(Some((username, password)))
        }
        _ => anyhow::bail!(
            "{label}.username and password must be set together (config values may reference \
             ${{NACOS_CLIENT_USERNAME}} and ${{NACOS_CLIENT_PASSWORD}})"
        ),
    }
}

impl NacosPluginConfig {
    /// Required Nacos settings in the order accepted by the naming client.
    pub fn connection(&self, index: usize) -> anyhow::Result<(&str, &str, &str)> {
        fn required<'a>(
            index: usize,
            field: &str,
            value: Option<&'a str>,
        ) -> anyhow::Result<&'a str> {
            value.filter(|v| !v.trim().is_empty()).ok_or_else(|| {
                anyhow::anyhow!(
                    "plugins[{index}] (nacos).{field} is required and must not be blank"
                )
            })
        }
        Ok((
            required(index, "server_addr", self.server_addr.as_deref())?,
            required(index, "namespace", self.namespace.as_deref())?,
            required(index, "group", self.group.as_deref())?,
        ))
    }

    /// Optional Nacos credentials, validated as an all-or-nothing pair.
    pub fn credentials(&self, index: usize) -> anyhow::Result<Option<(&str, &str)>> {
        validate_nacos_credentials(
            &format!("plugins[{index}] (nacos)"),
            self.username.as_deref(),
            self.password.as_deref(),
        )
    }

    /// Effective record TTL: `max_ttl`, or the registry-friendly 6 s default.
    pub fn ttl(&self) -> u32 {
        self.max_ttl.unwrap_or(PLUGIN_DEFAULT_NACOS_TTL)
    }

    /// Effective subscription ledger cap.
    pub fn max_subscriptions(&self) -> usize {
        self.max_subscriptions
            .unwrap_or(PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativePluginConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
    #[serde(default)]
    pub zones: Vec<String>,
    pub cache_size: Option<u32>,
    pub min_ttl: Option<u32>,
    pub max_ttl: Option<u32>,
}

impl NativePluginConfig {
    /// Effective resolver cache entry count.
    pub fn cache_size(&self) -> u32 {
        self.cache_size.unwrap_or(PLUGIN_DEFAULT_CACHE_SIZE)
    }

    /// Effective resolver answer TTL floor.
    pub fn min_ttl(&self) -> u32 {
        self.min_ttl.unwrap_or(PLUGIN_DEFAULT_MIN_TTL)
    }

    /// Effective resolver answer TTL ceiling.
    pub fn max_ttl(&self) -> u32 {
        self.max_ttl.unwrap_or(PLUGIN_DEFAULT_MAX_TTL)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ForwardPluginConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
    #[serde(default)]
    pub zones: Vec<String>,
    /// Explicit upstream servers. Required on an enabled `forward` plugin;
    /// each entry is an IP or IP:port.
    pub upstream: Option<Vec<String>>,
    pub cache_size: Option<u32>,
    pub min_ttl: Option<u32>,
    pub max_ttl: Option<u32>,
}

impl ForwardPluginConfig {
    /// Effective resolver cache entry count.
    pub fn cache_size(&self) -> u32 {
        self.cache_size.unwrap_or(PLUGIN_DEFAULT_CACHE_SIZE)
    }

    /// Effective resolver answer TTL floor.
    pub fn min_ttl(&self) -> u32 {
        self.min_ttl.unwrap_or(PLUGIN_DEFAULT_MIN_TTL)
    }

    /// Effective resolver answer TTL ceiling.
    pub fn max_ttl(&self) -> u32 {
        self.max_ttl.unwrap_or(PLUGIN_DEFAULT_MAX_TTL)
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SqlPluginConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
    #[serde(default)]
    pub zones: Vec<String>,
    pub database_url: Option<String>,
    /// How `QTYPE=ANY` is answered. `minimal` (the default) is one
    /// synthesized `HINFO`; `full` expands every RRset at the name.
    pub any: Option<AnyPolicy>,
    pub metadata_refresh_interval_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    /// The database pool size: the number of reads that can run at once.
    /// `max_inflight_lookups` bounds how many lookups may queue on the pool,
    /// so the pool, not the semaphore, is the real concurrency limit.
    pub max_connections: Option<u32>,
    pub max_inflight_lookups: Option<usize>,
    /// A cache-byte total split across the plugin's lazy zones.
    pub max_cache_bytes: Option<u64>,
    pub max_stale_secs: Option<u64>,
    pub min_cache_ttl_secs: Option<u64>,
    pub negative_cache_ttl_secs: Option<u32>,
    /// An entry total split across the plugin's lazy zones.
    pub cache_size: Option<u32>,
}

impl SqlPluginConfig {
    /// Effective SQL tuning: the configured value or its default.
    pub fn tuning(&self) -> SqlTuning {
        let defaults = SqlTuning::default();
        SqlTuning {
            metadata_refresh_interval_secs: self
                .metadata_refresh_interval_secs
                .unwrap_or(defaults.metadata_refresh_interval_secs),
            query_timeout_secs: self
                .query_timeout_secs
                .unwrap_or(defaults.query_timeout_secs),
            max_connections: self.max_connections.unwrap_or(defaults.max_connections),
            max_inflight_lookups: self
                .max_inflight_lookups
                .unwrap_or(defaults.max_inflight_lookups),
            cache_size: self.cache_size.unwrap_or(defaults.cache_size),
            max_cache_bytes: self.max_cache_bytes.unwrap_or(defaults.max_cache_bytes),
            max_stale_secs: self.max_stale_secs.unwrap_or(defaults.max_stale_secs),
            min_cache_ttl_secs: self
                .min_cache_ttl_secs
                .unwrap_or(defaults.min_cache_ttl_secs),
            negative_cache_ttl_secs: self
                .negative_cache_ttl_secs
                .or(defaults.negative_cache_ttl_secs),
        }
    }
}

/// `database_url` may carry credentials in a URL or a path an operator would
/// rather not see, so `Debug` redacts it.
impl std::fmt::Debug for SqlPluginConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqlPluginConfig")
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("authoritative", &self.authoritative)
            .field("zones", &self.zones)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecursivePluginConfig {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_authoritative")]
    pub authoritative: bool,
    #[serde(default)]
    pub zones: Vec<String>,
    /// IANA root hints file; the bootstrap address list.
    pub roots: Option<String>,
    /// DNS 0x20 case randomization. This kind defaults to `true`.
    pub case_randomization: Option<bool>,
    /// Dedicated recursion pool size; unset shares the DNS runtime.
    pub worker_threads: Option<usize>,
    pub cache_size: Option<u32>,
    pub min_ttl: Option<u32>,
    pub max_ttl: Option<u32>,
    pub max_inflight_lookups: Option<usize>,
}

impl RecursivePluginConfig {
    /// Effective resolver cache entry count.
    pub fn cache_size(&self) -> u32 {
        self.cache_size.unwrap_or(PLUGIN_DEFAULT_CACHE_SIZE)
    }

    /// Effective resolver answer TTL floor.
    pub fn min_ttl(&self) -> u32 {
        self.min_ttl.unwrap_or(PLUGIN_DEFAULT_MIN_TTL)
    }

    /// Effective resolver answer TTL ceiling.
    pub fn max_ttl(&self) -> u32 {
        self.max_ttl.unwrap_or(PLUGIN_DEFAULT_MAX_TTL)
    }

    pub fn max_inflight_lookups(&self) -> usize {
        self.max_inflight_lookups
            .unwrap_or(RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS)
    }

    pub fn case_randomization(&self) -> bool {
        self.case_randomization.unwrap_or(true)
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
