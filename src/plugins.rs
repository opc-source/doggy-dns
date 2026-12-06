//! Authority chain wiring: builds the plugins `[[plugins]]` describes.

use anyhow::{Context, Result};
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{
    DoggyDnsConfig, NACOS_DEFAULT_DNS_ZONE, NACOS_DEFAULT_GROUP, NACOS_DEFAULT_NAMESPACE,
    NACOS_DEFAULT_SERVER_ADDR, PluginKind,
};
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::watcher::{NacosServiceWatcher, ServiceFilter};
use doggy_dns_plugin::CachePurge;
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_plugin::builtin::native::NativeAuthority;
use doggy_dns_sql::SourceHealth;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_server::proto::rr::{LowerName, Name};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// The upstreams a forward plugin falls back to when `[[plugins]].upstream` is
/// unset and when no `[[plugins]]` section exists at all.
const DEFAULT_FORWARD_UPSTREAM: [&str; 2] = ["8.8.8.8:53", "1.1.1.1:53"];

/// [`DEFAULT_FORWARD_UPSTREAM`] in the shape `ForwardAuthority::new` takes, so
/// neither fallback site repeats the conversion.
fn default_forward_upstreams() -> Result<Vec<SocketAddr>> {
    DEFAULT_FORWARD_UPSTREAM
        .iter()
        .map(|upstream| parse_upstream(upstream).context("invalid built-in forward upstream"))
        .collect()
}

/// Cache size and TTLs of the default forward plugin `build_authority_chain`
/// builds when no `[[plugins]]` section is configured. Nothing reads the
/// `[[plugins]]` field defaults (`cache_size` 4096, `min_ttl` 10, `max_ttl` 300)
/// for this built-in, so they live here instead.
const DEFAULT_FORWARD_CACHE_SIZE: u64 = 1024;
const DEFAULT_FORWARD_MIN_TTL: Duration = Duration::from_secs(30);
const DEFAULT_FORWARD_MAX_TTL: Duration = Duration::from_secs(600);

/// Everything `build_authority_chain` produces, kept together because three
/// consumers need a different part of it: the handler takes `chain`, the live
/// state keeps `watchers` alive and renders the `sql` zones' stats, and the
/// cache admin flushes `caches`.
pub(crate) struct AuthorityBuild {
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    /// Each `sql` plugin's authority under its `sql[<index>][<origins>]` label,
    /// so the control plane can read the per-zone stats under a name unique to
    /// that plugin even when two list the same origins.
    pub(crate) sql: Vec<(String, Arc<SqlAuthority>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
}

pub(crate) async fn build_authority_chain(config: &DoggyDnsConfig) -> Result<AuthorityBuild> {
    let mut handlers: Vec<(String, Arc<dyn AuthorityHandler>)> = Vec::new();
    let mut watchers: Vec<(String, Arc<NacosServiceWatcher>)> = Vec::new();
    let mut sql: Vec<(String, Arc<SqlAuthority>)> = Vec::new();
    let mut caches: Vec<(String, Arc<dyn CachePurge>)> = Vec::new();

    if config.plugins.is_empty() {
        tracing::info!("no plugins configured, defaulting to forward");
        let forward = ForwardAuthority::new(
            default_forward_upstreams()?,
            DEFAULT_FORWARD_CACHE_SIZE,
            DEFAULT_FORWARD_MIN_TTL,
            DEFAULT_FORWARD_MAX_TTL,
        )
        .await?;
        let forward = Arc::new(forward);
        let name = format!("{}[default]", PluginKind::Forward.as_str());
        handlers.push((
            name.clone(),
            Arc::new(ZoneAuthority::external(forward.clone())),
        ));
        caches.push((name, forward));
        return Ok(AuthorityBuild {
            watchers,
            sql,
            chain: AuthorityChain::new(handlers),
            caches,
        });
    }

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
                let zone = plugin.dns_zone.as_deref().unwrap_or(NACOS_DEFAULT_DNS_ZONE);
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

                let watcher = Arc::new(NacosServiceWatcher::new(addr, ns, grp, filter).await?);

                let name = format!("{}[{}]", PluginKind::Nacos.as_str(), zone);
                let authority = NacosAuthority::with_nameservers(
                    watcher.clone(),
                    zone,
                    grp,
                    ns,
                    plugin.ttl,
                    nameservers,
                );
                // An overlay needs no apex SOA: it never emits a negative.
                let entry: Arc<dyn AuthorityHandler> = if plugin.authoritative {
                    authority.into_authority()
                } else {
                    Arc::new(ZoneAuthority::overlay(Arc::new(authority)))
                };
                handlers.push((name.clone(), entry));
                watchers.push((zone.to_string(), watcher));
                tracing::info!(
                    plugin = %name,
                    zone = zone,
                    addr = addr,
                    nameservers = plugin.nameservers.len(),
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
            }
            PluginKind::Native => {
                let authority = Arc::new(
                    NativeAuthority::new(
                        plugin.cache_size as u64,
                        Duration::from_secs(plugin.min_ttl as u64),
                        Duration::from_secs(plugin.max_ttl as u64),
                    )
                    .await?,
                );
                let name = PluginKind::Native.as_str().to_string();
                tracing::info!(
                    plugin = %name,
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
                handlers.push((
                    name.clone(),
                    Arc::new(ZoneAuthority::external_with_authoritative(
                        authority.clone(),
                        plugin.authoritative,
                    )),
                ));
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
                let name = format!("{}[{configured}]", PluginKind::Forward.as_str());
                let authority = Arc::new(
                    ForwardAuthority::new(
                        addrs,
                        plugin.cache_size as u64,
                        Duration::from_secs(plugin.min_ttl as u64),
                        Duration::from_secs(plugin.max_ttl as u64),
                    )
                    .await?,
                );
                tracing::info!(
                    plugin = %name,
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
                handlers.push((
                    name.clone(),
                    Arc::new(ZoneAuthority::external_with_authoritative(
                        authority.clone(),
                        plugin.authoritative,
                    )),
                ));
                caches.push((name, authority));
            }
            PluginKind::Sql => {
                let url = plugin.database_url.as_deref().unwrap_or_default();
                let tuning = plugin.sql_tuning();
                let source = Arc::new(
                    SqlZoneSource::connect(
                        url,
                        tuning.max_connections,
                        SqlSourceConfig {
                            negative_ttl_cap: tuning.negative_cache_ttl_secs,
                        },
                    )
                    .with_context(|| format!("plugins[{i}].database_url"))?,
                );
                let backend = source.backend();
                let origins = plugin
                    .zones
                    .iter()
                    .map(|zone| {
                        let fqdn = if zone.ends_with('.') {
                            zone.clone()
                        } else {
                            format!("{zone}.")
                        };
                        Name::from_ascii(&fqdn)
                            .map(LowerName::from)
                            .with_context(|| format!("plugins[{i}].zones '{zone}'"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let config = LazyZoneConfig {
                    cache_size: tuning.cache_size as usize,
                    max_cache_bytes: tuning.max_cache_bytes as usize,
                    max_inflight_lookups: tuning.max_inflight_lookups,
                    query_timeout: Duration::from_secs(tuning.query_timeout_secs),
                    max_stale: Duration::from_secs(tuning.max_stale_secs),
                    min_cache_ttl: Duration::from_secs(tuning.min_cache_ttl_secs),
                    negative_ttl_cap: tuning.negative_cache_ttl_secs,
                };
                let source_health = Arc::new(SourceHealth::default());
                // The plugin index is part of the label: two plugins listing the
                // same origins would otherwise collide in `LiveState`, and the
                // signal would render as `sql.sql[...]`.
                let name = format!(
                    "sql[{i}][{}]",
                    origins
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                );
                let authority = Arc::new(
                    SqlAuthority::build(
                        source,
                        origins,
                        config,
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
