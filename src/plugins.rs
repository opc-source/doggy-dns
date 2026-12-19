//! Authority chain wiring: builds the plugins `[[plugins]]` describes.

use anyhow::{Context, Result};
use doggy_dns_control::live::LiveState;
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{
    DoggyDnsConfig, PluginConfig, PluginKind, ViewPolicy, normalize_zone_name,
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
use std::sync::Arc;
use std::time::Duration;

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

/// Long-lived plugin resources. Routing wrappers are built from these for
/// each chain, without replacing the client or its cache.
#[derive(Clone)]
pub(crate) enum Resource {
    Nacos(Arc<NacosServiceWatcher>),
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
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    /// SQL authorities keyed by their stable chain labels.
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
    mut resources: Resources,
    views: &ViewPolicy,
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

        let name = format!("{}[{}]", plugin.kind.as_str(), plugin.name);
        let resource = if let Some(existing) = resources.get(&plugin.name) {
            existing.clone()
        } else {
            let new = match plugin.kind {
                PluginKind::Nacos => {
                    let (server_addr, namespace, group) = plugin.nacos_connection(i)?;
                    let filter = ServiceFilter::from_config(plugin.service_pattern.as_deref())
                        .context(format!("plugins[{i}].service_pattern"))?;
                    Resource::Nacos(
                        NacosServiceWatcher::new(
                            server_addr,
                            namespace,
                            group,
                            filter,
                            plugin.max_subscriptions(),
                        )
                        .await?,
                    )
                }
                PluginKind::Native => Resource::resolver(
                    NativeAuthority::new(
                        plugin.cache_size() as u64,
                        Duration::from_secs(plugin.min_ttl() as u64),
                        Duration::from_secs(plugin.max_ttl() as u64),
                    )
                    .await?,
                ),
                PluginKind::Forward => {
                    let addrs = plugin
                        .upstream
                        .as_ref()
                        .context("missing forward upstream")?
                        .iter()
                        .map(|value| parse_upstream(value))
                        .collect::<Result<Vec<_>>>()?;
                    Resource::resolver(
                        ForwardAuthority::new(
                            addrs,
                            plugin.cache_size() as u64,
                            Duration::from_secs(plugin.min_ttl() as u64),
                            Duration::from_secs(plugin.max_ttl() as u64),
                        )
                        .await?,
                    )
                }
                PluginKind::Sql => {
                    let url = plugin.database_url.as_deref().unwrap_or_default();
                    let tuning = plugin.sql_tuning();
                    let any = plugin.any.unwrap_or_default();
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
                    let authority = Arc::new(
                        SqlAuthority::build_with_policy(
                            source,
                            origins,
                            config,
                            views.clone(),
                            source_health,
                            plugin.authoritative,
                        )
                        .await
                        .with_context(|| format!("plugins[{i}]"))?,
                    );
                    // Nobody joins this handle: the task holds a `Weak` and stops
                    // once the authority is dropped.
                    drop(
                        authority.spawn_refresh(Duration::from_secs(
                            tuning.metadata_refresh_interval_secs,
                        )),
                    );
                    tracing::info!(plugin = %name, backend = backend.as_str(), "loaded plugin");
                    Resource::Sql(authority)
                }
                PluginKind::Recursive => {
                    #[cfg(feature = "recursor")]
                    {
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
                        // One `recursive` label for every dedicated pool, so two
                        // recursors' gauge series are indistinguishable.
                        if let Some((handle, _)) = authority.dedicated() {
                            runtimes.push((handle.clone(), "recursive"));
                        }
                        recursive.push(RecursivePlugin {
                            name: name.clone(),
                            authority: authority.clone(),
                        });
                        Resource::Resolver {
                            handler: authority.clone(),
                            cache: authority,
                        }
                    }
                    #[cfg(not(feature = "recursor"))]
                    {
                        anyhow::bail!(
                            "plugins[{i}]: this binary was built without the `recursor` feature; \
                         rebuild with `--features recursor`"
                        );
                    }
                }
            };
            resources.insert(plugin.name.clone(), new.clone());
            new
        };
        match resource {
            Resource::Nacos(watcher) => {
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

                // One watcher serves every zone of this plugin, so it is
                // registered once under the plugin label: the subscribed count
                // is plugin-wide and must not be repeated under a per-zone key.
                watchers.push((name.clone(), Arc::clone(&watcher)));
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
                    nameservers = plugin.nameservers.len(),
                    authoritative = plugin.authoritative,
                    "loaded plugin"
                );
            }
            Resource::Sql(authority) => {
                handlers.push((name.clone(), authority.clone()));
                sql.push((name.clone(), Arc::clone(&authority)));
                caches.push((name, authority));
            }
            Resource::Resolver { handler, cache } => {
                let zones = ZoneSet::new(parse_zone_list(i, plugin)?);
                let entry = Arc::new(ZoneAuthority::external_with_authoritative(
                    handler,
                    plugin.authoritative,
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
