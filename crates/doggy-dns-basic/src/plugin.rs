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

/// The in-flight lookup cap a kind falls back to when `max_inflight_lookups`
/// is omitted. SQL queues on its zone's pool; recursion sheds instead.
fn default_lookup_cap(kind: &PluginKind) -> usize {
    match kind {
        PluginKind::Recursive => RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS,
        _ => SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS,
    }
}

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

/// Flat plugin config. Every entry requires a name and kind. Only fields relevant
/// to the plugin's `kind` are used. Unknown keys fail deserialisation, and a
/// field that belongs to another kind is rejected by validation.
#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    /// Stable, case-sensitive identity across chain reordering.
    pub name: String,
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
    pub service_pattern: Option<String>,
    /// Nacos: cap on names kept subscribed; defaults to 65536.
    pub max_subscriptions: Option<usize>,
    /// Apex NS targets for the zone. Empty keeps the apex NS query at NODATA.
    #[serde(default)]
    pub nameservers: Vec<String>,
    /// SQL: an entry total split across the plugin's lazy zones.
    pub cache_size: Option<u32>,
    /// Resolver answer TTL floor; `native`/`forward` only.
    pub min_ttl: Option<u32>,
    /// Answer TTL ceiling for `native`/`forward`; for `nacos` every
    /// synthesized record (and the negative TTL) carries this value instead,
    /// because the registry supplies no TTL to clamp.
    pub max_ttl: Option<u32>,
    /// Forward: explicit upstream servers. Required on an enabled `forward`
    /// plugin; each entry is an IP or IP:port.
    pub upstream: Option<Vec<String>>,
    // Recursive-specific
    /// Recursive: IANA root hints file; the bootstrap address list.
    pub roots: Option<String>,
    /// Recursive: DNS 0x20 case randomization. This kind defaults to `true`.
    pub case_randomization: Option<bool>,
    /// Recursive: dedicated recursion pool size; unset shares the DNS runtime.
    pub worker_threads: Option<usize>,
    // SQL-specific
    pub database_url: Option<String>,
    /// SQL: how `QTYPE=ANY` is answered. `minimal` (the default) is one
    /// synthesized `HINFO`; `full` expands every RRset at the name.
    pub any: Option<AnyPolicy>,
    /// The zones this plugin is tried for. Empty means every name for a
    /// resolver; an owner has its own required-set rule.
    #[serde(default)]
    pub zones: Vec<String>,
    pub metadata_refresh_interval_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    /// The database pool size: the number of reads that can run at once.
    /// `max_inflight_lookups` bounds how many lookups may queue on the pool,
    /// so the pool, not the semaphore, is the real concurrency limit.
    pub max_connections: Option<u32>,
    /// SQL/recursive: how many lookups may be in flight at once. SQL splits the
    /// total across its lazy zones and reads the default through
    /// `sql_tuning`; a recursive plugin keeps no lookup queue.
    pub max_inflight_lookups: Option<usize>,
    /// SQL: a cache-byte total split across the plugin's lazy zones.
    pub max_cache_bytes: Option<u64>,
    pub max_stale_secs: Option<u64>,
    pub min_cache_ttl_secs: Option<u64>,
    pub negative_cache_ttl_secs: Option<u32>,
}

impl PluginConfig {
    /// Required Nacos settings in the order accepted by the naming client.
    pub fn nacos_connection(&self, index: usize) -> anyhow::Result<(&str, &str, &str)> {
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
                .unwrap_or_else(|| default_lookup_cap(&self.kind)),
            cache_size: self.cache_size(),
            max_cache_bytes: self.max_cache_bytes.unwrap_or(SQL_DEFAULT_MAX_CACHE_BYTES),
            max_stale_secs: self.max_stale_secs.unwrap_or(SQL_DEFAULT_MAX_STALE_SECS),
            min_cache_ttl_secs: self
                .min_cache_ttl_secs
                .unwrap_or(SQL_DEFAULT_MIN_CACHE_TTL_SECS),
            negative_cache_ttl_secs: self.negative_cache_ttl_secs,
        }
    }

    /// Effective Nacos record TTL: `max_ttl`, or the registry-friendly 6 s
    /// default. Nacos supplies no TTL to clamp, so this is the value each
    /// synthesized record carries rather than a ceiling applied to one.
    pub fn nacos_ttl(&self) -> u32 {
        self.max_ttl.unwrap_or(PLUGIN_DEFAULT_NACOS_TTL)
    }

    /// Effective resolver cache entry count (and SQL's plugin-level total).
    pub fn cache_size(&self) -> u32 {
        self.cache_size.unwrap_or(PLUGIN_DEFAULT_CACHE_SIZE)
    }

    /// Effective Nacos subscription ledger cap.
    pub fn max_subscriptions(&self) -> usize {
        self.max_subscriptions
            .unwrap_or(PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS)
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
            .unwrap_or_else(|| default_lookup_cap(&self.kind))
    }

    pub fn case_randomization(&self) -> bool {
        self.case_randomization.unwrap_or(true)
    }
}

/// `database_url` may carry credentials in a URL or a path an operator would
/// rather not see, so `Debug` redacts it. The field is still public and every
/// consumer reads it directly.
impl std::fmt::Debug for PluginConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginConfig")
            .field("name", &self.name)
            .field("kind", &self.kind)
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

fn default_enabled() -> bool {
    true
}

/// Every kind owns its negative answer by default; `false` turns a zone owner
/// into an overlay or hands a resolver's negatives to the next plugin.
fn default_authoritative() -> bool {
    true
}
