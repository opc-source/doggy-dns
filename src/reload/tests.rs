use super::coordinator::ReloadError;
use super::plan::{Plan, enabled, plan};
use crate::plugins::{Resource, Resources};
use anyhow::Result;
use doggy_dns_core::config::net::parse_upstream;
use doggy_dns_core::config::{DoggyDnsConfig, ViewCatalog, ViewPolicy};
use doggy_dns_core::handler::AnswerRotation;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use std::sync::Arc;
use std::time::Duration;

fn config(extra: &str, plugins: &str) -> DoggyDnsConfig {
    toml::from_str(&format!(
        "[server]\nlisten_addr='127.0.0.1'\nport=53\n{extra}\n{plugins}"
    ))
    .expect("test config")
}

async fn forward_resource() -> Resource {
    let instance = Arc::new(
        ForwardAuthority::forward_new(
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
        current.insert(plugin.name().to_string(), resource.clone());
    }
    plan(old, next, &current)
}

fn reuses(plan: &Plan, name: &str) -> bool {
    plan.resources.contains_key(name)
}

#[test]
fn reload_error_messages_redact_credentials_before_exposure() {
    let url_error = ReloadError::failed(anyhow::anyhow!(
        "connect postgres://doggy:topsecret@db.internal:5432/zones failed"
    ));
    let message = url_error.message();
    assert!(message.contains("db.internal:5432"), "{message}");
    assert!(!message.contains("topsecret"), "{message}");
    assert!(!message.contains("doggy:"), "{message}");

    let setting_error = ReloadError::rejected(anyhow::anyhow!(
        "bad config: token = \"abc123\", password=letmein, upstream okay"
    ));
    let message = setting_error.message();
    assert!(message.contains("upstream okay"), "{message}");
    assert!(!message.contains("abc123"), "{message}");
    assert!(!message.contains("letmein"), "{message}");

    let header_error = ReloadError::failed(anyhow::anyhow!(
        "upstream rejected header authorization: Bearer header-secret"
    ));
    let message = header_error.message();
    assert!(!message.contains("header-secret"), "{message}");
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
    let restart = plan(
        &config("", ""),
        &toml::from_str::<DoggyDnsConfig>("[server]\nlisten_addr='127.0.0.1'\nport=54\n")
            .expect("next config"),
        &Resources::new(),
    )
    .err()
    .expect("a port change needs a restart");
    assert!(
        restart
            .downcast_ref::<super::plan::RestartRequired>()
            .is_some()
    );
    assert!(matches!(
        ReloadError::classify(restart),
        ReloadError::RestartRequired(_)
    ));
}

#[test]
fn restart_reasons_do_not_report_replaceable_resolver_fields() {
    let plugins = "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['127.0.0.1:9']\n";
    let old = config("", plugins);
    let next = toml::from_str::<DoggyDnsConfig>(
        "[server]\nlisten_addr='127.0.0.1'\nport=54\n\
         [[plugins]]\nname='fallback'\nkind='forward'\nupstream=['127.0.0.1:10']\n",
    )
    .expect("next config");
    let reasons = super::report::restart_reasons(&old, &next);
    assert!(
        reasons.iter().any(|reason| reason == "server.port"),
        "{reasons:?}"
    );
    assert!(
        !reasons
            .iter()
            .any(|reason| reason.starts_with("plugins.fallback.")),
        "{reasons:?}"
    );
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
        ("nacos.test.", "max_subscriptions=128", false),
    ] {
        let next = config("", &nacos(zones, extra));
        let result = plan_with(&old, &next, &resource);
        assert_eq!(result.is_ok(), allowed, "nacos {zones} {extra}");
        let reasons = super::report::restart_reasons(&old, &next);
        assert_eq!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("plugins.registry.")),
            !allowed,
            "reload plan and report must agree for nacos {zones} {extra}: {reasons:?}"
        );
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
        format!("[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n{extra}")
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

#[test]
fn reload_status_sanitizes_error_messages_at_storage() {
    let state = crate::reload_admin::ReloadState::new(
        doggy_dns_core::config::Source::Local,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    );
    state.record_error(
        "failed",
        "connect postgres://doggy:topsecret@db.internal:5432/zones failed".to_string(),
    );
    let snapshot = state.snapshot();
    let error = snapshot.last_error.expect("last error recorded");
    assert!(error.contains("db.internal:5432"), "{error}");
    assert!(!error.contains("topsecret"), "{error}");
}

#[test]
fn commit_rechecks_expected_generation_after_prepare() {
    let state = crate::reload_admin::ReloadState::new(
        doggy_dns_core::config::Source::Local,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    );
    let generation = state.generation();
    state.set_override("acl", true);
    let current = state.generation();
    assert_eq!(current, generation + 1);
    assert_eq!(
        state.begin_commit(Some(generation)).err(),
        Some(current),
        "an override committed during preparation must supersede the reload"
    );
    drop(
        state
            .begin_commit(Some(current))
            .expect("current generation"),
    );
}

#[test]
fn unchanged_overrides_keep_the_generation() {
    let state = crate::reload_admin::ReloadState::new(
        doggy_dns_core::config::Source::Local,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    );
    let generation = state.generation();
    assert_eq!(state.set_override("acl", false), generation);
    assert_eq!(state.set_override("acl", true), generation + 1);
    assert_eq!(state.set_override("acl", true), generation + 1);
    assert_eq!(state.set_override("acl", false), generation + 2);
    assert_eq!(state.set_override("acl", false), generation + 2);
    assert_eq!(state.snapshot().overrides, Vec::<String>::new());
}

struct FailingKernel {
    begins: std::sync::atomic::AtomicUsize,
}

impl crate::kernel::KernelPort for FailingKernel {
    fn begin_reload(&self) -> Result<(), String> {
        self.begins
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Err("simulated bypass failure".to_string())
    }

    fn finish_reload(&self, _update: crate::kernel::KernelUpdate) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn kernel_bypass_failure_rejects_the_whole_reload() {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_core::config::load_config(&path).expect("load config");
    let view_catalog = Arc::new(ViewCatalog::compile(&loaded.config.views).expect("views"));
    let views = ViewPolicy::new(Arc::clone(&view_catalog));
    let handle = tokio::runtime::Handle::current();
    let build = crate::plugins::build_authority_chain(
        &loaded.config,
        crate::plugins::Resources::new(),
        &views,
        &handle,
    )
    .await
    .expect("build chain");
    let kernel = Arc::new(FailingKernel {
        begins: std::sync::atomic::AtomicUsize::new(0),
    });
    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl: doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl"),
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: Some(kernel.clone()),
        xdp_enabled: false,
        purge: None,
        rotation: AnswerRotation::new(false),
        dns_handle: handle.clone(),
    };
    let status = crate::reload_admin::ReloadState::new(
        loaded.config.delivery.source,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    );
    let mut coordinator =
        crate::reload::Coordinator::new(factory, loaded, build, view_catalog, Arc::clone(&status));

    std::fs::write(&path, format!("{base}[rrl]\nenabled=true\n")).expect("write candidate");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("bypass failure must reject the reload");
    assert_eq!(error.kind(), "failed");
    assert!(
        error.message().contains("kernel bypass failed"),
        "{}",
        error.message()
    );
    assert_eq!(
        kernel.begins.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the bypass was attempted once"
    );
    assert!(!coordinator.config().rrl.enabled);
    assert_eq!(
        status.generation(),
        1,
        "a rejected reload keeps the generation"
    );
}
