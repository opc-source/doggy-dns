//! Authority chain wiring: builds the plugins `[[plugins]]` describes.

use anyhow::{Context, Result};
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
use doggy_dns_plugin::zone_scope::{ZoneScopedAuthority, ZoneSet};
use doggy_dns_sql::SourceHealth;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_server::proto::rr::{LowerName, Name};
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

/// Everything `build_authority_chain` produces, kept together because three
/// consumers need a different part of it: the handler takes `chain`, the live
/// state keeps `watchers` alive and renders the `sql` zones' stats, and the
/// cache admin flushes `caches`.
pub(crate) struct AuthorityBuild {
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    /// Each `sql` plugin's authority under its `sql[<index>]` (no filter) or
    /// `sql[<index>][<origins>]` label, so the control plane can read the
    /// per-zone stats under a name unique to that plugin even when two list the
    /// same origins.
    pub(crate) sql: Vec<(String, Arc<SqlAuthority>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
}

/// `views` is the catalog `main` compiled once for the process: every `sql`
/// plugin gets the same one, so a client's view id names the same rows the
/// request was routed under.
pub(crate) async fn build_authority_chain(
    config: &DoggyDnsConfig,
    views: &Arc<ViewCatalog>,
) -> Result<AuthorityBuild> {
    let capacity = config.plugins.len();
    let mut handlers: Vec<(String, Arc<dyn AuthorityHandler>)> = Vec::with_capacity(capacity);
    let mut watchers: Vec<(String, Arc<NacosServiceWatcher>)> = Vec::with_capacity(capacity);
    let mut sql: Vec<(String, Arc<SqlAuthority>)> = Vec::with_capacity(capacity);
    let mut caches: Vec<(String, Arc<dyn CachePurge>)> = Vec::with_capacity(capacity);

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
                let entry: Arc<dyn AuthorityHandler> =
                    Arc::new(ZoneAuthority::external_with_authoritative(
                        authority.clone(),
                        plugin.authoritative,
                    ));
                handlers.push((name.clone(), zone_scoped(entry, zones)));
                caches.push((name, authority));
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
                let entry: Arc<dyn AuthorityHandler> =
                    Arc::new(ZoneAuthority::external_with_authoritative(
                        authority.clone(),
                        plugin.authoritative,
                    ));
                handlers.push((name.clone(), zone_scoped(entry, zones)));
                caches.push((name, authority));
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
        }
    }

    tracing::info!(chain_length = handlers.len(), "authority chain built");
    Ok(AuthorityBuild {
        watchers,
        sql,
        chain: AuthorityChain::new(handlers),
        caches,
    })
}
