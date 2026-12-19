//! Authority chain wiring: builds the plugins `[[plugins]]` describes.

use anyhow::{Context, Result};
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{DoggyDnsConfig, PluginConfig, ViewPolicy, normalize_zone_name};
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
use hickory_server::zone_handler::ZoneHandler;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "nacos")]
#[path = "plugins/nacos.rs"]
mod nacos;
#[cfg(not(feature = "nacos"))]
#[path = "plugins/nacos_disabled.rs"]
mod nacos;
pub(crate) use nacos::NacosWatcher;

#[cfg(feature = "recursor")]
#[path = "plugins/recursor.rs"]
mod recursor;
#[cfg(not(feature = "recursor"))]
#[path = "plugins/recursor_disabled.rs"]
mod recursor;
pub(crate) use recursor::RecursivePlugin;

/// Parse a plugin's configured zone list into canonical lower names.
pub(super) fn parse_zone_list(index: usize, configured: &[String]) -> Result<Vec<LowerName>> {
    let mut zones = Vec::with_capacity(configured.len());
    for (zone_index, value) in configured.iter().enumerate() {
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

/// Long-lived plugin resources. Routing wrappers are built from these for
/// each chain, without replacing the client or its cache.
#[derive(Clone)]
pub(crate) enum Resource {
    #[cfg_attr(not(feature = "nacos"), allow(dead_code))]
    Nacos(Arc<NacosWatcher>),
    Sql(Arc<SqlAuthority>),
    Resolver {
        handler: Arc<dyn ZoneHandler>,
        cache: Arc<dyn CachePurge>,
    },
}

impl Resource {
    fn resolver<T: ZoneHandler + CachePurge + Send + Sync + 'static>(instance: T) -> Self {
        let handler = Arc::new(instance);
        Self::Resolver {
            cache: handler.clone(),
            handler,
        }
    }
}

pub(crate) type Resources = std::collections::HashMap<String, Resource>;

/// Everything `build_authority_chain` produces, kept together because the
/// handler, the live state and the cache admin each take a different part.
pub(crate) struct AuthorityBuild {
    pub(crate) resources: Resources,
    /// Each Nacos plugin's watcher under its chain label `nacos[<name>]`.
    /// One watcher serves every zone of that plugin, so the live signal it
    /// feeds is keyed once per plugin and reports plugin-wide counts.
    pub(crate) watchers: Vec<(String, Arc<NacosWatcher>)>,
    /// SQL authorities keyed by their stable chain labels.
    pub(crate) sql: Vec<(String, Arc<SqlAuthority>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
    /// Runtimes the telemetry gauges must cover, beyond the DNS runtime.
    pub(crate) runtimes: Vec<(tokio::runtime::Handle, &'static str)>,
    /// Probes the binary starts after the DNS port is bound.
    pub(crate) recursive: Vec<RecursivePlugin>,
}

/// `views` is the catalog `main` compiled once for the process: every `sql`
/// plugin gets the same one, so a client's view id names the same rows the
/// request was routed under. `dns_handle` is the runtime a shared-pool
/// recursive plugin reuses.
pub(crate) async fn build_authority_chain(
    config: &DoggyDnsConfig,
    mut resources: Resources,
    views: &ViewPolicy,
    dns_handle: &tokio::runtime::Handle,
) -> Result<AuthorityBuild> {
    let capacity = config.plugins.len();
    let mut handlers: Vec<(String, Arc<dyn AuthorityHandler>)> = Vec::with_capacity(capacity);
    let mut watchers: Vec<(String, Arc<NacosWatcher>)> = Vec::with_capacity(capacity);
    let mut sql: Vec<(String, Arc<SqlAuthority>)> = Vec::with_capacity(capacity);
    let mut caches: Vec<(String, Arc<dyn CachePurge>)> = Vec::with_capacity(capacity);
    let mut runtimes: Vec<(tokio::runtime::Handle, &'static str)> = Vec::new();
    let mut recursive: Vec<RecursivePlugin> = Vec::new();

    for (i, plugin) in config.plugins.iter().enumerate() {
        if !plugin.enabled() {
            tracing::info!(index = i, kind = ?plugin.kind(), "skipping disabled plugin");
            continue;
        }

        let name = format!("{}[{}]", plugin.kind().as_str(), plugin.name());
        let resource = if let Some(existing) = resources.get(plugin.name()) {
            existing.clone()
        } else {
            let new =
                match plugin {
                    PluginConfig::Nacos(settings) => nacos::build_resource(settings, i).await?,
                    PluginConfig::Native(settings) => Resource::resolver(
                        NativeAuthority::new(
                            settings.cache_size() as u64,
                            Duration::from_secs(settings.min_ttl() as u64),
                            Duration::from_secs(settings.max_ttl() as u64),
                        )
                        .await?,
                    ),
                    PluginConfig::Forward(settings) => {
                        let addrs = settings
                            .upstream
                            .as_ref()
                            .context("missing forward upstream")?
                            .iter()
                            .map(|value| parse_upstream(value))
                            .collect::<Result<Vec<_>>>()?;
                        Resource::resolver(
                            ForwardAuthority::new(
                                addrs,
                                settings.cache_size() as u64,
                                Duration::from_secs(settings.min_ttl() as u64),
                                Duration::from_secs(settings.max_ttl() as u64),
                            )
                            .await?,
                        )
                    }
                    PluginConfig::Sql(settings) => {
                        let url = settings.database_url.as_deref().unwrap_or_default();
                        let tuning = settings.tuning();
                        let any = settings.any.unwrap_or_default();
                        let source = Arc::new(
                            SqlZoneSource::connect_with_policy(
                                url,
                                tuning.max_connections,
                                SqlSourceConfig {
                                    negative_ttl_cap: tuning.negative_cache_ttl_secs,
                                    any,
                                },
                                views.clone(),
                            )
                            .with_context(|| format!("plugins[{i}].database_url"))?,
                        );
                        let backend = source.backend();
                        let origins = parse_zone_list(i, &settings.zones)?;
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
                        let authority = Arc::new(
                            SqlAuthority::build_with_policy(
                                source,
                                origins,
                                config,
                                views.clone(),
                                source_health,
                                settings.authoritative,
                            )
                            .await
                            .with_context(|| format!("plugins[{i}]"))?,
                        );
                        // Nobody joins this handle: the task holds a `Weak` and stops
                        // once the authority is dropped.
                        drop(authority.spawn_refresh(Duration::from_secs(
                            tuning.metadata_refresh_interval_secs,
                        )));
                        tracing::info!(plugin = %name, backend = backend.as_str(), "loaded plugin");
                        Resource::Sql(authority)
                    }
                    PluginConfig::Recursive(settings) => {
                        let built = recursor::build(settings, i, &name, dns_handle)?;
                        if let Some(runtime) = built.runtime {
                            runtimes.push(runtime);
                        }
                        if let Some(probe) = built.probe {
                            recursive.push(probe);
                        }
                        built.resource
                    }
                };
            resources.insert(plugin.name().to_string(), new.clone());
            new
        };
        match resource {
            Resource::Nacos(watcher) => {
                let PluginConfig::Nacos(settings) = plugin else {
                    anyhow::bail!(
                        "reused resource for plugin '{}' does not match its kind",
                        plugin.name()
                    );
                };
                let authority = nacos::authority(&watcher, settings, i)?;
                watchers.push((name.clone(), Arc::clone(&watcher)));
                handlers.push((name.clone(), authority));
                tracing::info!(
                    plugin = %name,
                    zones = settings.zones.len(),
                    nameservers = settings.nameservers.len(),
                    authoritative = settings.authoritative,
                    "loaded plugin"
                );
            }
            Resource::Sql(authority) => {
                handlers.push((name.clone(), authority.clone()));
                sql.push((name.clone(), Arc::clone(&authority)));
                caches.push((name, authority));
            }
            Resource::Resolver { handler, cache } => {
                let zones = ZoneSet::new(parse_zone_list(i, plugin.zones())?);
                let entry = Arc::new(ZoneAuthority::external_with_authoritative(
                    handler,
                    plugin.authoritative(),
                ));
                handlers.push((name.clone(), zone_scoped(entry, zones)));
                caches.push((name, cache));
            }
        }
    }

    tracing::info!(chain_length = handlers.len(), "authority chain built");
    Ok(AuthorityBuild {
        resources,
        watchers,
        sql,
        chain: AuthorityChain::new(handlers),
        caches,
        runtimes,
        recursive,
    })
}
