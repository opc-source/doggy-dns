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
    AclConfig, DoggyDnsConfig, LoadedConfig, PluginConfig, PluginKind, RrlConfig, ViewCatalog,
    ViewPolicy, load_config,
};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::middleware::logging::LoggingMiddleware;
use doggy_dns_core::security::{Acl, Rrl};
use doggy_dns_plugin::Middleware;
use doggy_dns_sql::PreparedViews;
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
    pub(crate) views: ViewPolicy,
    pub(crate) kernel: Option<Arc<dyn crate::kernel::KernelPort>>,
    pub(crate) xdp_enabled: bool,
    pub(crate) purge: Option<Arc<dyn XdpCachePurge>>,
    pub(crate) rotation: AnswerRotation,
}

impl Factory {
    fn snapshot(
        &self,
        config: &DoggyDnsConfig,
        content: &str,
        build: AuthorityBuild,
        views: Arc<ViewCatalog>,
    ) -> Snapshot {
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
                self.rotation.with_enabled(config.response.rotate_answers),
            )
            .with_rrl(self.rrl.clone())
            .with_views(views),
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
    views: Arc<ViewCatalog>,
    generation: u64,
}

#[derive(Debug)]
pub(crate) enum ReloadError {
    Failed(anyhow::Error),
    Rejected(anyhow::Error),
}

impl ReloadError {
    pub(crate) fn failed(error: impl Into<anyhow::Error>) -> Self {
        Self::Failed(error.into())
    }

    pub(crate) fn rejected(error: impl Into<anyhow::Error>) -> Self {
        Self::Rejected(error.into())
    }

    pub(crate) fn log(&self) {
        match self {
            Self::Failed(error) => tracing::warn!(%error, "configuration reload failed"),
            Self::Rejected(error) => tracing::warn!(%error, "configuration reload rejected"),
        }
    }
}

/// Only the single management loop can hold a prepared change. Dropping it
/// leaves the DNS snapshot and live SQL schedule untouched.
pub(crate) struct Prepared {
    snapshot: Snapshot,
    change: Option<Change>,
}

struct Change {
    next: DoggyDnsConfig,
    plan: Plan,
    views: Arc<ViewCatalog>,
    sql_views: Vec<(Arc<doggy_dns_sql::SqlAuthority>, PreparedViews)>,
}

impl Coordinator {
    pub(crate) fn new(
        factory: Factory,
        loaded: LoadedConfig,
        mut build: AuthorityBuild,
        views: Arc<ViewCatalog>,
    ) -> Self {
        let resources = std::mem::take(&mut build.resources);
        let snapshot = factory.snapshot(&loaded.config, &loaded.raw, build, Arc::clone(&views));
        Self {
            runtime: Runtime(Arc::new(ArcSwap::from_pointee(snapshot))),
            factory,
            path: loaded.path,
            config: loaded.config,
            resources,
            views,
            generation: 1,
        }
    }

    pub(crate) fn config(&self) -> &DoggyDnsConfig {
        &self.config
    }

    pub(crate) async fn reload(&mut self, dns: &tokio::runtime::Handle) -> Result<(), ReloadError> {
        let path = self.path.clone();
        // Parser errors can contain TOML excerpts or expanded credentials.
        let loaded = tokio::task::spawn_blocking(move || load_config(path))
            .await
            .map_err(ReloadError::rejected)?
            .map_err(|_| {
                ReloadError::rejected(anyhow::anyhow!(
                    "could not read or validate the configuration file"
                ))
            })?;
        let candidate = self
            .prepare(loaded, dns)
            .await
            .map_err(ReloadError::rejected)?;
        self.commit(candidate)?;
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        loaded: LoadedConfig,
        dns: &tokio::runtime::Handle,
    ) -> Result<Prepared> {
        let LoadedConfig {
            config: next, raw, ..
        } = loaded;
        if self.config == next {
            // The unexpanded spelling may have changed, e.g. a literal was
            // replaced with an environment reference of the same value.
            let current = self.runtime.0.load_full();
            let mut tools = (*current.tools).clone();
            tools.config = ConfigSnapshot::capture(&raw);
            return Ok(Prepared {
                snapshot: Snapshot {
                    handler: current.handler.clone(),
                    tools: Arc::new(tools),
                },
                change: None,
            });
        }
        let mut plan = plan(&self.config, &next, &self.resources)?;
        let views = if plan.views {
            let mut catalog = ViewCatalog::compile(&next.views)?;
            catalog.extend_history(&self.views)?;
            Arc::new(catalog)
        } else {
            Arc::clone(&self.views)
        };
        let views_declarations_changed = !self.views.same_declarations(&views);
        let mut build =
            plugins::build_authority_chain(&next, plan.resources, &self.factory.views, dns)
                .await
                .map_err(|_| anyhow::anyhow!("could not prepare candidate plugins"))?;
        plan.resources = std::mem::take(&mut build.resources);
        let mut sql_views = Vec::new();
        if views_declarations_changed {
            for resource in plan.resources.values() {
                if let plugins::Resource::Sql(authority) = resource {
                    let prepared = authority.prepare_views(&views).await?;
                    sql_views.push((Arc::clone(authority), prepared));
                }
            }
        }
        Ok(Prepared {
            snapshot: self
                .factory
                .snapshot(&next, &raw, build, Arc::clone(&views)),
            change: Some(Change {
                next,
                plan,
                views,
                sql_views,
            }),
        })
    }

    pub(crate) fn commit(&mut self, candidate: Prepared) -> Result<(), ReloadError> {
        let Some(change) = candidate.change else {
            self.runtime.0.store(Arc::new(candidate.snapshot));
            tracing::info!(
                generation = self.generation,
                "configuration reload unchanged"
            );
            return Ok(());
        };
        let Change {
            next,
            plan,
            views,
            sql_views,
        } = change;
        let Plan {
            resources,
            intervals,
            acl,
            rrl,
            views: views_changed,
        } = plan;
        if let Some(config) = &acl {
            config
                .compile()
                .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))?;
        }
        if let Some(config) = &rrl {
            config
                .compile()
                .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))?;
        }
        // Same order as MCP overrides: ACL writer, RRL writer, kernel maps.
        let mut acl_writer = self.factory.acl.writer();
        let mut rrl_writer = self.factory.rrl.writer();
        if let Some(kernel) = &self.factory.kernel {
            kernel.begin_reload().map_err(|error| {
                ReloadError::failed(anyhow::anyhow!("kernel bypass failed: {error}"))
            })?;
        }
        let acl_changed = acl.is_some();
        let rrl_changed = rrl.is_some();
        let acl_active = match acl {
            Some(config) => acl_writer
                .replace_baseline(config)
                .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))?,
            None => acl_writer.active_compiled(),
        };
        let rrl_active = match rrl {
            Some(config) => rrl_writer
                .replace_baseline(config)
                .map_err(|error| ReloadError::rejected(anyhow::anyhow!(error)))?,
            None => rrl_writer.active_compiled(),
        };
        if views_changed {
            self.factory.views.replace_validated(Arc::clone(&views));
        }
        for (_, prepared) in sql_views {
            prepared.commit();
        }
        self.runtime.0.store(Arc::new(candidate.snapshot));
        self.generation += 1;
        // Only the single management writer adjusts shared scheduling.
        // No candidate changes the running poller before publication.
        for (sql, seconds) in intervals {
            sql.set_refresh_interval_secs(seconds);
        }
        let update = crate::kernel::KernelUpdate {
            acl: acl_active,
            rrl: rrl_active,
            acl_changed,
            rrl_changed,
            views: views_changed.then(|| Arc::clone(&views)),
        };
        if let Some(kernel) = &self.factory.kernel
            && let Err(error) = kernel.finish_reload(update)
        {
            tracing::warn!(
                %error,
                "kernel policy publication pending; affected traffic stays on the userspace bypass"
            );
        }
        drop(rrl_writer);
        drop(acl_writer);
        self.config = next;
        self.resources = resources;
        self.views = views;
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
    acl: Option<AclConfig>,
    rrl: Option<RrlConfig>,
    views: bool,
}

/// The live SQL collector, naming subscriptions and recursive probes are still
/// owned by startup. Keep their identities pinned until they can be retired.
fn plan(old: &DoggyDnsConfig, next: &DoggyDnsConfig, current: &Resources) -> Result<Plan> {
    // Exhaustive so a new section requires an explicit reload decision.
    let DoggyDnsConfig {
        server,
        acl,
        rrl,
        middleware: _,
        plugins: _,
        views,
        delivery,
        response: _,
        observability,
        xdp,
        control,
    } = old;
    ensure!(
        *server == next.server
            && *delivery == next.delivery
            && *observability == next.observability
            && *xdp == next.xdp
            && *control == next.control,
        "configuration contains changes requiring restart"
    );
    let acl = (*acl != next.acl).then(|| next.acl.clone());
    let rrl = (*rrl != next.rrl).then(|| next.rrl.clone());
    let views = *views != next.views;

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
        acl,
        rrl,
        views,
    })
}

fn replaceable(plugin: &PluginConfig) -> bool {
    matches!(plugin.kind, PluginKind::Native | PluginKind::Forward)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::Resource;
    use doggy_dns_core::config::net::parse_upstream;
    use doggy_dns_plugin::builtin::forward::ForwardAuthority;
    use std::time::Duration;

    fn config(extra: &str, plugins: &str) -> DoggyDnsConfig {
        toml::from_str(&format!(
            "[server]\nlisten_addr='127.0.0.1'\nport=53\n{extra}\n{plugins}"
        ))
        .expect("test config")
    }

    async fn forward_resource() -> Resource {
        let instance = Arc::new(
            ForwardAuthority::new(
                vec![parse_upstream("127.0.0.1:9").expect("upstream")],
                16,
                Duration::from_secs(1),
                Duration::from_secs(2),
            )
            .await
            .expect("forward resolver"),
        );
        Resource::Resolver {
            handler: instance.clone(),
            cache: instance,
        }
    }

    fn plan_with(old: &DoggyDnsConfig, next: &DoggyDnsConfig, resource: &Resource) -> Result<Plan> {
        let mut current = Resources::new();
        for plugin in enabled(old) {
            current.insert(plugin.name.clone(), resource.clone());
        }
        plan(old, next, &current)
    }

    fn reuses(plan: &Plan, name: &str) -> bool {
        plan.resources.contains_key(name)
    }

    #[test]
    fn reload_errors_distinguish_source_failures_from_rejected_candidates() {
        assert!(matches!(
            ReloadError::failed(anyhow::anyhow!("unavailable")),
            ReloadError::Failed(_)
        ));
        assert!(matches!(
            ReloadError::rejected(anyhow::anyhow!("invalid")),
            ReloadError::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn plan_routes_each_kind_to_reuse_replace_or_restart() {
        let resource = forward_resource().await;
        let nacos = |zones: &str, extra: &str| {
            format!(
                "[[plugins]]\nname='registry'\nkind='nacos'\nserver_addr='127.0.0.1:8848'\n\
                 namespace='public'\ngroup='DNS'\nzones=['{zones}']\n{extra}\n"
            )
        };
        let old = config("", &nacos("nacos.test.", ""));
        for (zones, extra, allowed) in [
            ("other.test.", "", true),
            ("nacos.test.", "authoritative=false", true),
            ("nacos.test.", "nameservers=['ns1.nacos.test.']", true),
            ("nacos.test.", "max_ttl=9", true),
            ("nacos.test.", "service_pattern='^dns-'", false),
        ] {
            let next = config("", &nacos(zones, extra));
            let result = plan_with(&old, &next, &resource);
            assert_eq!(result.is_ok(), allowed, "nacos {zones} {extra}");
            if allowed {
                assert!(
                    reuses(&result.expect("allowed"), "registry"),
                    "{zones} {extra}"
                );
            }
        }

        let recursive = |zones: &str, roots: &str, extra: &str| {
            format!(
                "[[plugins]]\nname='iter'\nkind='recursive'\nroots='{roots}'\n\
                 zones=['{zones}']\n{extra}\n"
            )
        };
        let old = config("", &recursive("recursive.test.", "/tmp/root.hints", ""));
        for (zones, roots, extra, allowed) in [
            ("other.test.", "/tmp/root.hints", "", true),
            (
                "recursive.test.",
                "/tmp/root.hints",
                "authoritative=false",
                true,
            ),
            (
                "recursive.test.",
                "/tmp/root.hints",
                "max_inflight_lookups=8",
                false,
            ),
            ("recursive.test.", "/tmp/other.hints", "", false),
            (
                "recursive.test.",
                "/tmp/root.hints",
                "case_randomization=false",
                false,
            ),
        ] {
            let next = config("", &recursive(zones, roots, extra));
            let result = plan_with(&old, &next, &resource);
            assert_eq!(result.is_ok(), allowed, "recursive {zones} {extra}");
            if allowed {
                assert!(reuses(&result.expect("allowed"), "iter"));
            }
        }

        let sql = "[[plugins]]\nname='catalog'\nkind='sql'\ndatabase_url='sqlite:///tmp/x.db'\n";
        let old = config("", sql);
        for (change, allowed) in [
            ("zones=['sql.test.']", false),
            ("query_timeout_secs=1", false),
            ("max_stale_secs=10", false),
        ] {
            let next = config(
                "",
                &format!(
                    "[[plugins]]\nname='catalog'\nkind='sql'\ndatabase_url='sqlite:///tmp/x.db'\n{change}\n"
                ),
            );
            let result = plan_with(&old, &next, &resource);
            assert_eq!(result.is_ok(), allowed, "sql {change}");
        }

        let forward = |upstream: &str, extra: &str| {
            format!(
                "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n{extra}"
            )
        };
        let old = config("", &forward("127.0.0.1:9", ""));
        for (plugins, reused, allowed) in [
            (forward("127.0.0.1:9", "zones=['corp.test.']"), true, true),
            (forward("127.0.0.1:9", "authoritative=false"), true, true),
            (forward("127.0.0.1:9", "cache_size=32"), false, true),
            (forward("127.0.0.1:9", "max_ttl=600"), false, true),
            (forward("127.0.0.1:10", ""), false, true),
            (forward("127.0.0.1:9", "enabled=false"), false, true),
            (String::new(), false, true),
            (
                "[[plugins]]\nname='fallback'\nkind='native'\n".to_string(),
                false,
                true,
            ),
            (
                "[[plugins]]\nname='added'\nkind='native'\n".to_string(),
                false,
                true,
            ),
            (
                "[[plugins]]\nname='added'\nkind='sql'\ndatabase_url='sqlite:///tmp/x.db'\n"
                    .to_string(),
                false,
                false,
            ),
        ] {
            let next = config("", &plugins);
            let result = plan_with(&old, &next, &resource);
            assert_eq!(result.is_ok(), allowed, "{plugins}");
            if let Ok(plan) = result {
                assert_eq!(reuses(&plan, "fallback"), reused, "{plugins}");
            }
        }
    }

    #[tokio::test]
    async fn plan_rejects_restart_only_sections() {
        let resource = forward_resource().await;
        let plugins = "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['127.0.0.1:9']\n";
        let base = config("", plugins);
        for extra in [
            "[server]\nport=54",
            "[acl]\nenabled=true",
            "[rrl]\nenabled=true",
            "[[views]]\nname='v'\nmatch_clients=['127.0.0.0/8']",
            "[response]\nrotate_answers=false",
            "[middleware]\nlogging=true",
            "[observability]\nlog_format='json'",
            "[xdp]\nenabled=true",
            "[control]\nenabled=true",
            "[config]\nsource='nacos'\n[config.nacos]\nserver_addr='127.0.0.1:8848'\n\
             namespace='public'\ngroup='DNS'\ndata_id='runtime'\ncache_dir='/tmp/cache'",
        ] {
            let next = if extra.starts_with("[server]") {
                toml::from_str::<DoggyDnsConfig>(&format!(
                    "[server]\nlisten_addr='127.0.0.1'\nport=54\n{plugins}"
                ))
                .expect("test config")
            } else {
                config(extra, plugins)
            };
            let expected = ["[response]", "[middleware]", "[acl]", "[rrl]", "[[views]]"]
                .iter()
                .any(|prefix| extra.starts_with(prefix));
            assert_eq!(
                plan_with(&base, &next, &resource).is_ok(),
                expected,
                "{extra}"
            );
        }
    }
}
