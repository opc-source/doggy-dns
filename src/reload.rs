//! One publication point for DNS requests and the query-facing MCP tools.

use crate::cache_admin::{XdpCachePurge, build_cache_admin};
use crate::explain_admin::build_explain_admin;
use crate::plugins::{self, AuthorityBuild, Resources};
use anyhow::{Context, Result, ensure};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use doggy_dns_control::state::RuntimeTools;
use doggy_dns_control::{ConfigSnapshot, snapshots_from};
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{
    DoggyDnsConfig, LoadedConfig, PluginConfig, PluginKind, ViewCatalog, load_config,
};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::middleware::logging::LoggingMiddleware;
use doggy_dns_core::security::{Acl, Rrl};
use doggy_dns_plugin::Middleware;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use std::collections::HashMap;
use std::sync::Arc;

struct Snapshot {
    handler: Arc<DoggyDnsHandler>,
    tools: Arc<RuntimeTools>,
}

#[derive(Clone)]
pub(crate) struct Runtime(Arc<ArcSwap<Snapshot>>);

impl Runtime {
    pub(crate) fn tools(&self) -> Arc<RuntimeTools> {
        self.0.load().tools.clone()
    }
}

#[async_trait]
impl RequestHandler for Runtime {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        let handler = self.0.load().handler.clone();
        handler
            .handle_request::<R, T>(request, response_handle)
            .await
    }
}

/// Process resources never get reconstructed by the local file reader.
pub(crate) struct Factory {
    pub(crate) middleware: Vec<Arc<dyn Middleware>>,
    pub(crate) acl: Arc<Acl>,
    pub(crate) rrl: Arc<Rrl>,
    pub(crate) views: Arc<ViewCatalog>,
    pub(crate) xdp_enabled: bool,
    pub(crate) purge: Option<Arc<dyn XdpCachePurge>>,
    pub(crate) rotation: AnswerRotation,
}

impl Factory {
    fn snapshot(&self, config: &DoggyDnsConfig, content: &str, build: AuthorityBuild) -> Snapshot {
        let mut middleware = self.middleware.clone();
        if config.middleware.logging {
            middleware.insert(0, Arc::new(LoggingMiddleware));
        }
        let handler = Arc::new(
            DoggyDnsHandler::with_acl(
                middleware,
                Arc::new(build.chain),
                self.xdp_enabled,
                self.acl.clone(),
                self.rotation.with_enabled(config.server.rotate_answers),
            )
            .with_rrl(self.rrl.clone())
            .with_views(self.views.clone()),
        );
        let tools = Arc::new(RuntimeTools {
            plugins: snapshots_from(&config.plugins),
            config: ConfigSnapshot::capture(content),
            cache_control: build_cache_admin(self.purge.clone(), build.caches, handler.clone()),
            explain_control: build_explain_admin(handler.clone()),
        });
        Snapshot { handler, tools }
    }
}

/// Only the management task owns mutable configuration and the reuse index.
pub(crate) struct Coordinator {
    pub(crate) runtime: Runtime,
    factory: Factory,
    path: std::path::PathBuf,
    config: DoggyDnsConfig,
    resources: Resources,
    generation: u64,
}

impl Coordinator {
    pub(crate) fn new(factory: Factory, loaded: LoadedConfig, mut build: AuthorityBuild) -> Self {
        let resources = std::mem::take(&mut build.resources);
        let snapshot = factory.snapshot(&loaded.config, &loaded.raw, build);
        Self {
            runtime: Runtime(Arc::new(ArcSwap::from_pointee(snapshot))),
            factory,
            path: loaded.path,
            config: loaded.config,
            resources,
            generation: 1,
        }
    }

    pub(crate) fn config(&self) -> &DoggyDnsConfig {
        &self.config
    }

    pub(crate) async fn reload(&mut self, dns: &tokio::runtime::Handle) -> Result<()> {
        ensure!(
            !self.config.remote_config.enabled,
            "local reload unavailable for remote_config"
        );
        let path = self.path.clone();
        // Parser errors can contain TOML excerpts or expanded credentials.
        let LoadedConfig {
            config: next, raw, ..
        } = tokio::task::spawn_blocking(move || load_config(path))
            .await?
            .map_err(|_| anyhow::anyhow!("could not read or validate the configuration file"))?;
        if self.config == next {
            // The unexpanded spelling may have changed, e.g. a literal was
            // replaced with an environment reference of the same value.
            let current = self.runtime.0.load_full();
            let mut tools = (*current.tools).clone();
            tools.config = ConfigSnapshot::capture(&raw);
            self.runtime.0.store(Arc::new(Snapshot {
                handler: current.handler.clone(),
                tools: Arc::new(tools),
            }));
            tracing::info!(
                generation = self.generation,
                "configuration reload unchanged"
            );
            return Ok(());
        }
        let Plan {
            resources,
            intervals,
        } = plan(&self.config, &next, &self.resources)?;
        let mut build = plugins::build_authority_chain(&next, resources, &self.factory.views, dns)
            .await
            .map_err(|_| anyhow::anyhow!("could not prepare candidate plugins"))?;
        let resources = std::mem::take(&mut build.resources);
        let candidate = self.factory.snapshot(&next, &raw, build);
        self.generation += 1;
        self.runtime.0.store(Arc::new(candidate));
        // Only the single management writer adjusts shared scheduling.
        // No candidate changes the running poller before publication.
        for (sql, seconds) in intervals {
            sql.set_refresh_interval_secs(seconds);
        }
        self.config = next;
        self.resources = resources;
        tracing::info!(generation = self.generation, "configuration reload applied");
        Ok(())
    }
}

fn enabled(config: &DoggyDnsConfig) -> impl Iterator<Item = &PluginConfig> {
    config.plugins.iter().filter(|p| p.enabled)
}

struct Plan {
    resources: Resources,
    intervals: Vec<(
        Arc<doggy_dns_sql::authority::SqlAuthority>,
        std::num::NonZeroU32,
    )>,
}

/// The live SQL collector, naming subscriptions and recursive probes are still
/// owned by startup. Keep their identities pinned until they can be retired.
fn plan(old: &DoggyDnsConfig, next: &DoggyDnsConfig, current: &Resources) -> Result<Plan> {
    // Exhaustive so a new section requires an explicit reload decision.
    let DoggyDnsConfig {
        server,
        acl,
        rrl,
        middleware,
        plugins: _,
        views,
        remote_config,
        observability,
        xdp,
        control,
    } = old;
    let mut server = server.clone();
    server.rotate_answers = next.server.rotate_answers;
    let mut middleware = middleware.clone();
    middleware.logging = next.middleware.logging;
    ensure!(
        server == next.server
            && middleware == next.middleware
            && *acl == next.acl
            && *rrl == next.rrl
            && *views == next.views
            && *remote_config == next.remote_config
            && *observability == next.observability
            && *xdp == next.xdp
            && *control == next.control,
        "configuration contains changes requiring restart"
    );

    let mut previous: HashMap<_, _> = enabled(old).map(|p| (&p.name, p)).collect();
    let mut resources = Resources::new();
    let mut intervals = Vec::new();
    for new in enabled(next) {
        let Some(old) = previous.remove(&new.name) else {
            ensure!(
                replaceable(new),
                "adding {} requires restart",
                new.kind.as_str()
            );
            continue;
        };
        if old.kind != new.kind {
            ensure!(
                replaceable(old) && replaceable(new),
                "changing plugin kind requires restart"
            );
            continue;
        }
        let resource = current.get(&new.name).context("missing active plugin")?;
        if old == new {
            resources.insert(new.name.clone(), resource.clone());
            continue;
        }
        let mut reusable = old.clone();
        if new.kind == PluginKind::Sql {
            let seconds = new.sql_tuning().metadata_refresh_interval_secs;
            if seconds != old.sql_tuning().metadata_refresh_interval_secs {
                let Some(plugins::Resource::Sql(sql)) = current.get(&new.name) else {
                    anyhow::bail!("missing active SQL plugin");
                };
                intervals.push((sql.clone(), u32::try_from(seconds)?.try_into()?));
            }
            reusable.metadata_refresh_interval_secs = new.metadata_refresh_interval_secs;
        } else {
            reusable.authoritative = new.authoritative;
            reusable.zones.clone_from(&new.zones);
        }
        if new.kind == PluginKind::Nacos {
            reusable.nameservers.clone_from(&new.nameservers);
            reusable.max_ttl = new.max_ttl;
        }
        if replaceable(new) {
            if old.cache_size() == new.cache_size()
                && old.min_ttl() == new.min_ttl()
                && old.max_ttl() == new.max_ttl()
            {
                reusable.cache_size = new.cache_size;
                reusable.min_ttl = new.min_ttl;
                reusable.max_ttl = new.max_ttl;
            }
            if let (Some(a), Some(b)) = (&old.upstream, &new.upstream)
                && a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(x, y)| parse_upstream(x).ok() == parse_upstream(y).ok())
            {
                reusable.upstream.clone_from(&new.upstream);
            }
        }
        if reusable == *new {
            resources.insert(new.name.clone(), resource.clone());
        } else {
            ensure!(
                replaceable(new),
                "changing {} backend requires restart",
                new.kind.as_str()
            );
        }
    }
    ensure!(
        previous.into_values().all(replaceable),
        "removing a managed backend requires restart"
    );
    Ok(Plan {
        resources,
        intervals,
    })
}

fn replaceable(plugin: &PluginConfig) -> bool {
    matches!(plugin.kind, PluginKind::Native | PluginKind::Forward)
}
