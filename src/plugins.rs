//! Authority chain wiring: builds the plugins `[[plugins]]` describes.

use anyhow::{Context, Result};
use doggy_dns_control::live::LiveState;
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{
    DoggyDnsConfig, NACOS_DEFAULT_GROUP, NACOS_DEFAULT_NAMESPACE, NACOS_DEFAULT_SERVER_ADDR,
    PluginConfig, PluginKind, ViewCatalog, normalize_zone_name,
};
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::watcher::{NacosServiceWatcher, ServiceFilter};
use doggy_dns_plugin::CachePurge;
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_plugin::builtin::native::NativeAuthority;
#[cfg(feature = "recursor")]
use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursionPool, RecursiveAuthority, RecursiveConfig,
};
use doggy_dns_plugin::zone_scope::{ZoneScopedAuthority, ZoneSet};
use doggy_dns_sql::SourceHealth;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_server::proto::rr::{LowerName, Name};
use hickory_server::zone_handler::ZoneHandler;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// The upstreams a forward plugin falls back to when `[[plugins]].upstream` is
/// unset.
const DEFAULT_FORWARD_UPSTREAM: [&str; 2] = ["8.8.8.8:53", "1.1.1.1:53"];

/// [`DEFAULT_FORWARD_UPSTREAM`] in the shape `ForwardAuthority::new` takes.
fn default_forward_upstreams() -> Result<Vec<SocketAddr>> {
    DEFAULT_FORWARD_UPSTREAM
        .iter()
        .map(|upstream| parse_upstream(upstream).context("invalid built-in forward upstream"))
        .collect()
}

/// Parse a plugin's configured zone list into canonical lower names.
fn parse_zone_list(index: usize, plugin: &PluginConfig) -> Result<Vec<LowerName>> {
    let mut zones = Vec::with_capacity(plugin.zones.len());
    for (zone_index, value) in plugin.zones.iter().enumerate() {
        let canonical = normalize_zone_name(value)
            .with_context(|| format!("plugins[{index}].zones[{zone_index}]"))?;
        let name = Name::from_ascii(&canonical)
            .with_context(|| format!("plugins[{index}].zones[{zone_index}] '{value}'"))?;
        zones.push(LowerName::from(name));
    }
    Ok(zones)
}

/// Wrap an entry with its zone scope. An empty set claims every name, so the
/// wrapper is unnecessary and the entry is registered directly.
fn zone_scoped(entry: Arc<dyn AuthorityHandler>, zones: ZoneSet) -> Arc<dyn AuthorityHandler> {
    if zones.is_empty() {
        entry
    } else {
        Arc::new(ZoneScopedAuthority::new(entry, zones))
    }
}

/// Register one resolver-backed authority: wrap it as an external handler
/// (`AA`/`RA` from `authoritative`), scope it to `zones`, and hand the cache
/// admin the same instance.
fn add_resolver_entry<T>(
    handlers: &mut Vec<(String, Arc<dyn AuthorityHandler>)>,
    caches: &mut Vec<(String, Arc<dyn CachePurge>)>,
    name: String,
    authority: Arc<T>,
    zones: ZoneSet,
    authoritative: bool,
) where
    T: ZoneHandler + CachePurge + Send + Sync + 'static,
{
    let handler: Arc<dyn ZoneHandler> = authority.clone();
    let cache: Arc<dyn CachePurge> = authority;
    let entry: Arc<dyn AuthorityHandler> = Arc::new(ZoneAuthority::external_with_authoritative(
        handler,
        authoritative,
    ));
    handlers.push((name.clone(), zone_scoped(entry, zones)));
    caches.push((name, cache));
}

/// Everything `build_authority_chain` produces, kept together because the
/// handler, the live state and the cache admin each take a different part.
pub(crate) struct AuthorityBuild {
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    /// Each `sql` plugin's authority under its `sql[<index>]` (no filter) or
    /// `sql[<index>][<origins>]` label, so the control plane can read the
    /// per-zone stats under a name unique to that plugin even when two list the
    /// same origins.
    pub(crate) sql: Vec<(String, Arc<SqlAuthority>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
    /// Runtimes the telemetry gauges must cover, beyond the DNS runtime.
    pub(crate) runtimes: Vec<(tokio::runtime::Handle, &'static str)>,
    /// Probes the binary starts after the DNS port is bound.
    pub(crate) recursive: Vec<RecursivePlugin>,
}

/// One `kind = "recursive"` plugin's probe and live signal. Holding the
/// authority (rather than two closures) keeps both reading one instance.
pub(crate) struct RecursivePlugin {
    name: String,
    #[cfg(feature = "recursor")]
    authority: Arc<RecursiveAuthority>,
}

impl RecursivePlugin {
    /// Report the probe state to the control plane.
    pub(crate) fn register(&self, live: &mut LiveState) {
        #[cfg(feature = "recursor")]
        {
            let authority = Arc::clone(&self.authority);
            live.register_recursive(self.name.clone(), move || recursive_signal(&authority));
        }
        #[cfg(not(feature = "recursor"))]
        let _ = live;
    }

    /// The probe task `main` aborts on exit.
    pub(crate) fn start(&self) -> tokio::task::JoinHandle<()> {
        #[cfg(feature = "recursor")]
        {
            self.authority.spawn_prime()
        }
        #[cfg(not(feature = "recursor"))]
        unreachable!(
            "{}: a recursive plugin cannot exist without the `recursor` feature",
            self.name
        )
    }
}

#[cfg(feature = "recursor")]
fn recursive_signal(authority: &RecursiveAuthority) -> doggy_dns_control::live::RecursiveSignal {
    let snapshot = authority.prime_state().snapshot();
    let (pool, worker_threads) = match authority.dedicated() {
        Some((_, threads)) => ("dedicated", Some(threads)),
        None => ("shared", None),
    };
    doggy_dns_control::live::RecursiveSignal {
        pool: pool.to_string(),
        worker_threads,
        primed: snapshot.primed,
        last_error: snapshot.last_error,
        last_success_age_secs: snapshot.last_success_age_secs,
    }
}

/// `views` is the catalog `main` compiled once for the process: every `sql`
/// plugin gets the same one, so a client's view id names the same rows the
/// request was routed under. `dns_handle` is the runtime a shared-pool
/// recursive plugin reuses.
pub(crate) async fn build_authority_chain(
    config: &DoggyDnsConfig,
    views: &Arc<ViewCatalog>,
    dns_handle: &tokio::runtime::Handle,
) -> Result<AuthorityBuild> {
    // Only the recursive arm reads the DNS runtime's handle (feature
    // `recursor`); without it the parameter is still part of the signature the
    // binary calls uniformly.
    #[cfg(not(feature = "recursor"))]
    let _ = dns_handle;

    let capacity = config.plugins.len();
    let mut handlers: Vec<(String, Arc<dyn AuthorityHandler>)> = Vec::with_capacity(capacity);
    let mut watchers: Vec<(String, Arc<NacosServiceWatcher>)> = Vec::with_capacity(capacity);
    let mut sql: Vec<(String, Arc<SqlAuthority>)> = Vec::with_capacity(capacity);
    let mut caches: Vec<(String, Arc<dyn CachePurge>)> = Vec::with_capacity(capacity);
    // Both stay empty without the `recursor` feature: no arm can push into
    // them, but they are still returned so `main`'s unpacking is
    // feature-independent.
    #[cfg_attr(not(feature = "recursor"), allow(unused_mut))]
    let mut runtimes: Vec<(tokio::runtime::Handle, &'static str)> = Vec::new();
    #[cfg_attr(not(feature = "recursor"), allow(unused_mut))]
    let mut recursive: Vec<RecursivePlugin> = Vec::new();

    for (i, plugin) in config.plugins.iter().enumerate() {
        if !plugin.enabled {
            tracing::info!(index = i, kind = ?plugin.kind, "skipping disabled plugin");
            continue;
        }

        match plugin.kind {
            PluginKind::Nacos => {
                let addr = plugin
                    .server_addr
                    .as_deref()
                    .unwrap_or(NACOS_DEFAULT_SERVER_ADDR);
                let ns = plugin
                    .namespace
                    .as_deref()
                    .unwrap_or(NACOS_DEFAULT_NAMESPACE);
                let grp = plugin.group.as_deref().unwrap_or(NACOS_DEFAULT_GROUP);
                let filter = ServiceFilter::from_config(plugin.service_pattern.as_deref())
                    .context(format!("plugins[{i}].service_pattern"))?;
                let nameservers = plugin
                    .nameservers
                    .iter()
                    .enumerate()
                    .map(|(ns_index, value)| {
                        let fqdn = if value.ends_with('.') {
                            value.clone()
                        } else {
                            format!("{value}.")
                        };
                        Name::from_ascii(&fqdn).with_context(|| {
                            format!("plugins[{i}].nameservers[{ns_index}] '{value}'")
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let zones = parse_zone_list(i, plugin)?;

                let watcher = Arc::new(NacosServiceWatcher::new(addr, ns, grp, filter).await?);

                let name = format!("nacos[{i}]");
                // One watcher serves every zone of this plugin; the live signal
                // is still keyed per zone, so `nacos.<zone>` keeps its shape.
                for zone in &zones {
                    let zone = zone.to_string();
                    let zone = zone.strip_suffix('.').unwrap_or(&zone);
                    watchers.push((zone.to_string(), watcher.clone()));
                }
                let authority = NacosAuthority::with_nameservers(
                    watcher,
                    zones,
                    plugin.nacos_ttl(),
                    nameservers,
                );
                handlers.push((name.clone(), authority.into_authority(plugin.authoritative)));
                tracing::info!(
                    plugin = %name,
                    zones = plugin.zones.len(),
                    addr = addr,
                    nameservers = plugin.nameservers.len(),
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
            }
            PluginKind::Native => {
                let zones = ZoneSet::new(parse_zone_list(i, plugin)?);
                let authority = Arc::new(
                    NativeAuthority::new(
                        plugin.cache_size() as u64,
                        Duration::from_secs(plugin.min_ttl() as u64),
                        Duration::from_secs(plugin.max_ttl() as u64),
                    )
                    .await?,
                );
                let name = format!("native[{i}]");
                tracing::info!(
                    plugin = %name,
                    zones = plugin.zones.len(),
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
                add_resolver_entry(
                    &mut handlers,
                    &mut caches,
                    name,
                    authority,
                    zones,
                    plugin.authoritative,
                );
            }
            PluginKind::Forward => {
                let (addrs, configured) = match &plugin.upstream {
                    Some(values) => (
                        values
                            .iter()
                            .map(|value| {
                                parse_upstream(value)
                                    .with_context(|| format!("plugins[{i}].upstream"))
                            })
                            .collect::<Result<Vec<_>>>()?,
                        values.join(","),
                    ),
                    None => (
                        default_forward_upstreams()?,
                        DEFAULT_FORWARD_UPSTREAM.join(","),
                    ),
                };
                let name = format!("forward[{i}][{configured}]");
                let zones = ZoneSet::new(parse_zone_list(i, plugin)?);
                let authority = Arc::new(
                    ForwardAuthority::new(
                        addrs,
                        plugin.cache_size() as u64,
                        Duration::from_secs(plugin.min_ttl() as u64),
                        Duration::from_secs(plugin.max_ttl() as u64),
                    )
                    .await?,
                );
                tracing::info!(
                    plugin = %name,
                    zones = plugin.zones.len(),
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
                add_resolver_entry(
                    &mut handlers,
                    &mut caches,
                    name,
                    authority,
                    zones,
                    plugin.authoritative,
                );
            }
            PluginKind::Sql => {
                let url = plugin.database_url.as_deref().unwrap_or_default();
                let tuning = plugin.sql_tuning();
                let any = plugin.any.unwrap_or_default();
                let source = Arc::new(
                    SqlZoneSource::connect(
                        url,
                        tuning.max_connections,
                        SqlSourceConfig {
                            negative_ttl_cap: tuning.negative_cache_ttl_secs,
                            any,
                        },
                        Arc::clone(views),
                    )
                    .with_context(|| format!("plugins[{i}].database_url"))?,
                );
                let backend = source.backend();
                let origins = parse_zone_list(i, plugin)?;
                let config = LazyZoneConfig {
                    cache_size: tuning.cache_size as usize,
                    max_cache_bytes: tuning.max_cache_bytes as usize,
                    max_inflight_lookups: tuning.max_inflight_lookups,
                    query_timeout: Duration::from_secs(tuning.query_timeout_secs),
                    max_stale: Duration::from_secs(tuning.max_stale_secs),
                    min_cache_ttl: Duration::from_secs(tuning.min_cache_ttl_secs),
                    negative_ttl_cap: tuning.negative_cache_ttl_secs,
                    any,
                };
                let source_health = Arc::new(SourceHealth::default());
                // The plugin index is part of the label: two plugins listing the
                // same origins would otherwise collide in `LiveState`, and the
                // signal would render as `sql.sql[...]`.
                let name = if plugin.zones.is_empty() {
                    format!("sql[{i}]")
                } else {
                    format!("sql[{i}][{}]", plugin.zones.join(","))
                };
                let authority = Arc::new(
                    SqlAuthority::build(
                        source,
                        origins,
                        config,
                        Arc::clone(views),
                        source_health,
                        plugin.authoritative,
                    )
                    .await
                    .with_context(|| format!("plugins[{i}]"))?,
                );
                // Nobody joins this handle: the task holds a `Weak` and stops
                // once the authority is dropped.
                drop(
                    authority
                        .spawn_refresh(Duration::from_secs(tuning.metadata_refresh_interval_secs)),
                );
                tracing::info!(plugin = %name, backend = backend.as_str(), "loaded plugin");
                handlers.push((name.clone(), authority.clone()));
                sql.push((name.clone(), Arc::clone(&authority)));
                caches.push((name, authority));
            }
            PluginKind::Recursive => {
                #[cfg(feature = "recursor")]
                {
                    let name = format!("recursive[{i}]");
                    let config = RecursiveConfig {
                        label: name.clone(),
                        roots_path: std::path::PathBuf::from(
                            plugin.roots.as_deref().unwrap_or_default(),
                        ),
                        cache_size: plugin.cache_size() as u64,
                        min_ttl: Duration::from_secs(u64::from(plugin.min_ttl())),
                        max_ttl: Duration::from_secs(u64::from(plugin.max_ttl())),
                        case_randomization: plugin.case_randomization(),
                        max_inflight: plugin.max_inflight_lookups(),
                    };
                    // A dedicated pool never touches the DNS runtime, so only the
                    // shared mode reads `dns_handle`.
                    let executor = match plugin.worker_threads {
                        Some(threads) => RecursionExecutor::Dedicated(
                            RecursionPool::new(threads)
                                .with_context(|| format!("plugins[{i}].worker_threads"))?,
                        ),
                        None => RecursionExecutor::Shared(dns_handle.clone()),
                    };
                    let authority = Arc::new(
                        RecursiveAuthority::new(config, executor)
                            .with_context(|| format!("plugins[{i}].roots"))?,
                    );
                    let zones = ZoneSet::new(parse_zone_list(i, plugin)?);
                    tracing::info!(
                        plugin = %name,
                        zones = plugin.zones.len(),
                        authoritative = plugin.authoritative,
                        worker_threads = ?plugin.worker_threads,
                        "loaded plugin"
                    );
                    // One `recursive` label for every dedicated pool, so two
                    // recursors' gauge series are indistinguishable.
                    if let Some((handle, _)) = authority.dedicated() {
                        runtimes.push((handle.clone(), "recursive"));
                    }
                    add_resolver_entry(
                        &mut handlers,
                        &mut caches,
                        name.clone(),
                        Arc::clone(&authority),
                        zones,
                        plugin.authoritative,
                    );
                    recursive.push(RecursivePlugin { name, authority });
                }
                #[cfg(not(feature = "recursor"))]
                {
                    anyhow::bail!(
                        "plugins[{i}]: this binary was built without the `recursor` feature; \
                         rebuild with `--features recursor`"
                    );
                }
            }
        }
    }

    tracing::info!(chain_length = handlers.len(), "authority chain built");
    Ok(AuthorityBuild {
        watchers,
        sql,
        chain: AuthorityChain::new(handlers),
        caches,
        runtimes,
        recursive,
    })
}
