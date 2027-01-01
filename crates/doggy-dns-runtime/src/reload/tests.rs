use super::coordinator::ReloadError;
use super::plan::{Plan, enabled, plan};
use crate::plugins::{Resource, Resources};
use anyhow::Result;
use doggy_dns_basic::net::parse_upstream;
use doggy_dns_basic::{DoggyDnsConfig, ViewCatalog, ViewPolicy};
use doggy_dns_core::handler::AnswerRotation;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_testutil::CapturingHandler;
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{RData, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::server::RequestHandler;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::str::FromStr;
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
fn classified_restart_errors_carry_field_reasons_for_mcp_outcomes() {
    let next = toml::from_str::<DoggyDnsConfig>("[server]\nlisten_addr='127.0.0.1'\nport=54\n")
        .expect("next config");
    let restart = plan(&config("", ""), &next, &Resources::new())
        .err()
        .expect("a port change needs a restart");
    let error = ReloadError::classify(restart);
    assert_eq!(error.kind(), "restart_required");
    assert_eq!(error.restart_reasons(), vec!["server.port".to_string()]);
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
        ("nacos.test.", "max_subscriptions=65536", true),
        ("nacos.test.", "username='doggy'\npassword='secret'", false),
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

    let old_explicit = config("", &nacos("nacos.test.", "max_subscriptions=65536"));
    let next_omitted = config("", &nacos("nacos.test.", ""));
    assert!(
        plan_with(&old_explicit, &next_omitted, &resource).is_ok(),
        "removing an explicit default max_subscriptions is an equivalent reload"
    );
    assert!(
        super::report::restart_reasons(&old_explicit, &next_omitted).is_empty(),
        "report must agree that default-equivalent max_subscriptions is reloadable"
    );
    let plan = plan_with(&old_explicit, &next_omitted, &resource).expect("equivalent reload");
    let changes = super::report::describe_changes(&old_explicit, &next_omitted, &plan);
    assert!(
        !changes.iter().any(|change| change.plugin == "registry"),
        "report must not list a default-equivalent field as changed: {changes:?}"
    );

    let old_creds = config(
        "",
        &nacos("nacos.test.", "username='doggy'\npassword='secret'"),
    );
    let next_creds = config(
        "",
        &nacos("nacos.test.", "username='other'\npassword='secret'"),
    );
    let reasons = super::report::restart_reasons(&old_creds, &next_creds);
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "plugins.registry.username"),
        "{reasons:?}"
    );
    assert!(plan_with(&old_creds, &next_creds, &resource).is_err());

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
        let reasons = super::report::restart_reasons(&old, &next);
        assert_eq!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("plugins.iter.")),
            !allowed,
            "reload plan and report must agree for recursive {zones} {extra}: {reasons:?}"
        );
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
        let reasons = super::report::restart_reasons(&old, &next);
        assert_eq!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("plugins.catalog.")),
            !allowed,
            "reload plan and report must agree for sql {change}: {reasons:?}"
        );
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
        let reasons = super::report::restart_reasons(&old, &next);
        assert_eq!(
            reasons.is_empty(),
            allowed,
            "reload plan and report must agree for {plugins}: {reasons:?}"
        );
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
        doggy_dns_basic::Source::Local,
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
        doggy_dns_basic::Source::Local,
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
fn replacing_an_active_policy_override_advances_the_generation() {
    use doggy_dns_control::acl_control::AclPolicy;
    use doggy_dns_control::rrl_control::RrlPolicy;

    let state = crate::reload_admin::ReloadState::new(
        doggy_dns_basic::Source::Local,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    );
    let acl = crate::control_plane::acl_admin(
        doggy_dns_core::security::Acl::new(AclPolicy::default()).expect("acl"),
        Arc::clone(&state),
    );
    let mut policy = AclPolicy {
        enabled: true,
        deny: vec!["10.0.0.0/8".to_string()],
        ..AclPolicy::default()
    };
    let initial = state.generation();
    acl.set(policy.clone()).expect("first override");
    let first = state.generation();
    assert_eq!(first, initial + 1);
    acl.set(policy.clone()).expect("same override");
    assert_eq!(
        state.generation(),
        first,
        "an unchanged value keeps the generation"
    );
    policy.default = doggy_dns_control::acl_control::AclDefault::Allow;
    acl.set(policy).expect("changed override");
    assert_eq!(
        state.generation(),
        first + 1,
        "changing an active override must advance the generation"
    );

    let rrl = crate::control_plane::rrl_admin(
        doggy_dns_core::security::Rrl::disabled(),
        Arc::clone(&state),
    );
    let mut rrl_policy = RrlPolicy {
        enabled: true,
        positive_per_second: 10,
        ..RrlPolicy::default()
    };
    let before = state.generation();
    rrl.set(rrl_policy.clone()).expect("first rrl override");
    let after_first = state.generation();
    assert_eq!(after_first, before + 1);
    rrl_policy.positive_per_second = 20;
    rrl.set(rrl_policy).expect("changed rrl override");
    assert_eq!(
        state.generation(),
        after_first + 1,
        "changing an active RRL override must advance the generation"
    );
}

#[test]
fn only_rejected_candidates_mark_the_config_signal_rejected() {
    assert!(ReloadError::Rejected(anyhow::anyhow!("bad config")).marks_rejected());
    assert!(
        ReloadError::RestartRequired(anyhow::Error::new(super::plan::RestartRequired {
            message: "listener".to_string(),
            reasons: vec!["server.port".to_string()],
        }))
        .marks_rejected()
    );
    assert!(!ReloadError::Failed(anyhow::anyhow!("timeout")).marks_rejected());
    assert!(!ReloadError::Superseded(7).marks_rejected());
}

#[test]
fn unchanged_overrides_keep_the_generation() {
    let state = crate::reload_admin::ReloadState::new(
        doggy_dns_basic::Source::Local,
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
async fn deadline_bounded_clamps_to_remaining_and_cap() {
    let deadline = super::Deadline::with_budget(Duration::from_millis(50));
    let bounded = deadline
        .bounded("test", Duration::from_secs(5))
        .expect("within budget");
    assert!(bounded <= Duration::from_millis(50));
    let expired = super::Deadline::with_budget(Duration::ZERO);
    let error = expired
        .bounded("test", Duration::from_secs(5))
        .expect_err("expired deadline");
    assert!(
        error.message().contains("during test"),
        "{}",
        error.message()
    );
}

#[tokio::test]
async fn policy_writer_acquisition_is_bounded_and_does_not_block_the_runtime() {
    let acl = doggy_dns_core::security::Acl::new(Default::default()).expect("acl");
    let rrl = doggy_dns_core::security::Rrl::disabled();
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let acl_for_thread = Arc::clone(&acl);
    let holder = std::thread::spawn(move || {
        let _guard = acl_for_thread.writer();
        locked_tx.send(()).expect("signal lock held");
        release_rx.recv().expect("release signal");
    });
    locked_rx.await.expect("writer held");

    let deadline = super::Deadline::with_budget(Duration::from_millis(50));
    let started = tokio::time::Instant::now();
    let error = super::coordinator::acquire_policy_writers(&acl, &rrl, deadline)
        .await
        .err()
        .expect("writer acquisition must time out");
    assert_eq!(error.kind(), "failed");
    assert!(
        error.message().contains("policy writer acquisition"),
        "{}",
        error.message()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "writer wait must be bounded"
    );

    release_tx.send(()).expect("release writer");
    holder.join().expect("holder thread");
}

#[tokio::test]
async fn policy_writer_acquisition_times_out_when_only_rrl_is_held() {
    let acl = doggy_dns_core::security::Acl::new(Default::default()).expect("acl");
    let rrl = doggy_dns_core::security::Rrl::disabled();
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let rrl_for_thread = Arc::clone(&rrl);
    let holder = std::thread::spawn(move || {
        let _guard = rrl_for_thread.writer();
        locked_tx.send(()).expect("signal lock held");
        release_rx.recv().expect("release signal");
    });
    locked_rx.await.expect("writer held");

    let deadline = super::Deadline::with_budget(Duration::from_millis(50));
    let error = super::coordinator::acquire_policy_writers(&acl, &rrl, deadline)
        .await
        .err()
        .expect("writer acquisition must time out");
    assert!(
        error.message().contains("policy writer acquisition"),
        "{}",
        error.message()
    );
    assert!(
        acl.try_writer().is_some(),
        "a failed RRL wait must not leave the ACL writer held"
    );

    release_tx.send(()).expect("release writer");
    holder.join().expect("holder thread");
}

#[tokio::test]
async fn plugin_only_reload_does_not_wait_for_a_held_policy_writer() {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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
    let acl = doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl");
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let acl_for_thread = Arc::clone(&acl);
    let holder = std::thread::spawn(move || {
        let _guard = acl_for_thread.writer();
        locked_tx.send(()).expect("signal lock held");
        release_rx.recv().expect("release signal");
    });
    locked_rx.await.expect("writer held");

    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl,
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: None,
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

    std::fs::write(&path, format!("{base}zones=['corp.test.']\n")).expect("write candidate");
    let outcome = tokio::time::timeout(Duration::from_secs(2), coordinator.reload(&handle, None))
        .await
        .expect("plugin-only reload must not wait for policy writers");
    assert!(outcome.is_ok(), "{outcome:?}");

    release_tx.send(()).expect("release writer");
    holder.join().expect("holder thread");
}

#[tokio::test]
async fn commit_wait_is_bounded_by_the_reload_deadline() {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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
    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl: doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl"),
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: None,
        xdp_enabled: false,
        purge: None,
        rotation: AnswerRotation::new(false),
        dns_handle: handle.clone(),
    };
    let status = Arc::new(crate::reload_admin::ReloadState::new(
        loaded.config.delivery.source,
        doggy_dns_control::reload_control::LoadedFrom::File,
        None,
        None,
    ));
    let mut coordinator =
        crate::reload::Coordinator::new(factory, loaded, build, view_catalog, Arc::clone(&status));
    std::fs::write(&path, format!("{base}[rrl]\nenabled=true\n")).expect("write candidate");
    let candidate = coordinator
        .prepare(
            doggy_dns_basic::load_config(&path).expect("load candidate"),
            &handle,
            super::Deadline::with_budget(Duration::from_secs(5)),
        )
        .await
        .expect("prepare candidate");
    let _held = status
        .begin_commit_async(None)
        .await
        .expect("hold mutation lock");
    let started = tokio::time::Instant::now();
    let error = coordinator
        .commit(
            candidate,
            None,
            super::Deadline::with_budget(Duration::from_millis(50)),
        )
        .await
        .expect_err("commit must time out while the mutation lock is held");
    assert_eq!(error.kind(), "failed");
    assert!(
        error.message().contains("during commit"),
        "{}",
        error.message()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn kernel_bypass_failure_rejects_the_whole_reload() {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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

#[tokio::test]
async fn unchanged_effective_commit_leaves_status_recording_to_the_caller() {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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
    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl: doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl"),
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: None,
        xdp_enabled: false,
        purge: None,
        rotation: AnswerRotation::new(false),
        dns_handle: handle.clone(),
    };
    let status = Arc::new(crate::reload_admin::ReloadState::new(
        loaded.config.delivery.source,
        doggy_dns_control::reload_control::LoadedFrom::Nacos,
        None,
        None,
    ));
    status.record_error("failed", "prior failure".to_string());
    let mut coordinator =
        crate::reload::Coordinator::new(factory, loaded, build, view_catalog, Arc::clone(&status));

    std::fs::write(&path, format!("{base}# comment-only edit\n")).expect("write candidate");
    let candidate = coordinator
        .prepare(
            doggy_dns_basic::load_config(&path).expect("load candidate"),
            &handle,
            super::Deadline::with_budget(Duration::from_secs(5)),
        )
        .await
        .expect("prepare candidate");
    let changed = coordinator
        .commit(
            candidate,
            None,
            super::Deadline::with_budget(Duration::from_secs(5)),
        )
        .await
        .expect("commit unchanged effective config");
    assert!(
        !changed,
        "comment-only edit must not report an applied change"
    );
    let after_poll = status.snapshot();
    assert_eq!(after_poll.last_result.as_deref(), Some("failed"));
    assert!(after_poll.last_error.is_some());
    assert_eq!(after_poll.generation, 1);

    coordinator
        .reload(&handle, None)
        .await
        .expect("local reload succeeds");
    assert_eq!(
        status.snapshot().last_result.as_deref(),
        Some("unchanged"),
        "explicit reload still records unchanged"
    );
}

struct SqlReloadFixture {
    _dir: doggy_dns_testutil::TempDir,
    path: std::path::PathBuf,
    base: String,
    url: String,
    zone_id: i64,
    authority: Arc<doggy_dns_sql::SqlAuthority>,
    coordinator: crate::reload::Coordinator,
    handle: tokio::runtime::Handle,
}

async fn insert_sql_a(conn: &mut SqliteConnection, zone_id: i64, name: &str, ip: Ipv4Addr) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
         VALUES (?1, 'default', ?2, ?3, 60)",
    )
    .bind(zone_id)
    .bind(name)
    .bind(i64::from(u16::from(RecordType::A)))
    .execute(&mut *conn)
    .await
    .expect("insert rrset")
    .last_insert_rowid();
    let encoded = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode A");
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, 0, ?2)")
        .bind(rrset_id)
        .bind(encoded)
        .execute(&mut *conn)
        .await
        .expect("insert record");
}

async fn replace_sql_a(conn: &mut SqliteConnection, zone_id: i64, name: &str, ip: Ipv4Addr) {
    sqlx::query(
        "DELETE FROM records WHERE rrset_id IN \
         (SELECT id FROM rrsets WHERE zone_id = ?1 AND name = ?2)",
    )
    .bind(zone_id)
    .bind(name)
    .execute(&mut *conn)
    .await
    .expect("delete records");
    sqlx::query("DELETE FROM rrsets WHERE zone_id = ?1 AND name = ?2")
        .bind(zone_id)
        .bind(name)
        .execute(&mut *conn)
        .await
        .expect("delete rrset");
    insert_sql_a(conn, zone_id, name, ip).await;
}

async fn sql_reload_fixture() -> SqlReloadFixture {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("zones.db");
    let url = format!("sqlite://{}", db_path.display());
    let options = SqliteConnectOptions::from_str(&url)
        .expect("sqlite url")
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&options)
        .await
        .expect("open temp db");
    let schema = include_str!("../../../../crates/doggy-dns-sql/schema.sql");
    let joined = schema
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for statement in joined
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
    {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut conn)
            .await
            .expect("apply schema");
    }
    let zone_id = sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, soa_refresh, \
         soa_retry, soa_expire, soa_minimum, soa_ttl) \
         VALUES ('example.com.', 'ns1.example.com.', 'admin.example.com.', 10, \
         3600, 600, 86400, 60, 60)",
    )
    .execute(&mut conn)
    .await
    .expect("insert zone")
    .last_insert_rowid();
    sqlx::query("UPDATE zones SET load_mode = 'snapshot' WHERE id = ?1")
        .bind(zone_id)
        .execute(&mut conn)
        .await
        .expect("snapshot mode");
    sqlx::query(
        "INSERT INTO names (zone_id, view, name, is_cut) \
         VALUES (?1, 'default', 'www.example.com.', 0)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert name");
    insert_sql_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    drop(conn);

    let path = dir.path().join("doggy-dns.toml");
    let base = format!(
        "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
         [[plugins]]\nname='catalog'\nkind='sql'\ndatabase_url='{url}'\n\
         zones=['example.com.']\nmetadata_refresh_interval_secs=3600\n\
         [[views]]\nname='city'\nmatch_clients=['10.1.0.0/16']\n"
    );
    std::fs::write(&path, &base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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
    let authority = build.sql.first().expect("sql plugin built").1.clone();
    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl: doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl"),
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: None,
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
    let coordinator = crate::reload::Coordinator::new(factory, loaded, build, view_catalog, status);
    SqlReloadFixture {
        _dir: dir,
        path,
        base,
        url,
        zone_id,
        authority,
        coordinator,
        handle,
    }
}

async fn prepare_added_view(fixture: &SqlReloadFixture) -> crate::reload::coordinator::Prepared {
    let candidate = format!(
        "{}[[views]]\nname='town'\nmatch_clients=['10.2.0.0/16']\n",
        fixture.base
    );
    std::fs::write(&fixture.path, candidate).expect("write candidate");
    fixture
        .coordinator
        .prepare(
            doggy_dns_basic::load_config(&fixture.path).expect("load candidate"),
            &fixture.handle,
            super::Deadline::with_budget(Duration::from_secs(10)),
        )
        .await
        .expect("prepare candidate")
}

async fn local_reload_fixture() -> (
    doggy_dns_testutil::TempDir,
    std::path::PathBuf,
    crate::reload::Coordinator,
    Arc<crate::reload_admin::ReloadState>,
    tokio::runtime::Handle,
) {
    let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
    let path = dir.path().join("doggy-dns.toml");
    let base = "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
                [[plugins]]\nname='upstream'\nkind='forward'\n\
                upstream=['127.0.0.1:9']\n";
    std::fs::write(&path, base).expect("write config");
    let loaded = doggy_dns_basic::load_config(&path).expect("load config");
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
    let factory = crate::reload::Factory {
        middleware: Vec::new(),
        acl: doggy_dns_core::security::Acl::new(loaded.config.acl.clone()).expect("acl"),
        rrl: doggy_dns_core::security::Rrl::disabled(),
        views,
        kernel: None,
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
    let coordinator =
        crate::reload::Coordinator::new(factory, loaded, build, view_catalog, Arc::clone(&status));
    (dir, path, coordinator, status, handle)
}

#[tokio::test]
async fn local_reload_classifies_read_failures_as_failed_and_invalid_candidates_as_rejected() {
    let (_dir, path, mut coordinator, status, handle) = local_reload_fixture().await;

    std::fs::remove_file(&path).expect("remove config");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("a missing configuration file must fail");
    assert_eq!(error.kind(), "failed");
    assert_eq!(error.message(), "could not read the configuration file");
    status.record_error(error.kind(), error.message());
    let snapshot = status.snapshot();
    assert_eq!(snapshot.last_result.as_deref(), Some("failed"));
    assert_eq!(
        snapshot.last_error.as_deref(),
        Some("could not read the configuration file")
    );
    assert_eq!(snapshot.generation, 1);
    assert!(!snapshot.in_progress);
    let dry = coordinator.dry_run_local().await;
    assert_eq!(dry.result, "failed");
    assert_eq!(
        dry.message.as_deref(),
        Some("could not read the configuration file")
    );

    // An unreadable path is also a source read failure.
    std::fs::create_dir(&path).expect("replace config with a directory");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("a directory configuration path must fail");
    assert_eq!(error.kind(), "failed");
    assert_eq!(coordinator.dry_run_local().await.result, "failed");
    std::fs::remove_dir(&path).expect("remove directory");

    // Invalid TOML must not echo the offending source line or candidate values.
    std::fs::write(
        &path,
        "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
         password = top-secret-value\n",
    )
    .expect("write invalid toml");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("invalid TOML must be rejected");
    assert_eq!(error.kind(), "rejected");
    assert_eq!(
        error.message(),
        "could not parse or validate the configuration file"
    );
    assert!(!error.message().contains("top-secret-value"));
    status.record_error(error.kind(), error.message());
    let snapshot = status.snapshot();
    assert_eq!(snapshot.last_result.as_deref(), Some("rejected"));
    assert_eq!(snapshot.generation, 1);
    assert!(!snapshot.in_progress);
    let dry = coordinator.dry_run_local().await;
    assert_eq!(dry.result, "rejected");
    assert_eq!(
        dry.message.as_deref(),
        Some("could not parse or validate the configuration file")
    );
    assert!(
        !dry.message
            .as_deref()
            .unwrap_or_default()
            .contains("top-secret-value")
    );

    // A readable document that fails validation is also a rejected candidate.
    std::fs::write(
        &path,
        "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n",
    )
    .expect("write validation failure");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("an invalid candidate must be rejected");
    assert_eq!(error.kind(), "rejected");
    assert_eq!(coordinator.dry_run_local().await.result, "rejected");
}

#[tokio::test]
async fn local_reload_rejects_non_utf8_config_content() {
    let (_dir, path, mut coordinator, status, handle) = local_reload_fixture().await;

    std::fs::write(&path, [0xff, 0xfe, 0xfd]).expect("write non-UTF-8 config");
    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("non-UTF-8 configuration content must be rejected");
    assert_eq!(error.kind(), "rejected");
    assert_eq!(
        error.message(),
        "could not parse or validate the configuration file"
    );
    status.record_error(error.kind(), error.message());
    let snapshot = status.snapshot();
    assert_eq!(snapshot.last_result.as_deref(), Some("rejected"));
    assert_eq!(snapshot.generation, 1);
    assert!(!snapshot.in_progress);

    let dry = coordinator.dry_run_local().await;
    assert_eq!(dry.result, "rejected");
    assert_eq!(
        dry.message.as_deref(),
        Some("could not parse or validate the configuration file")
    );
}

#[tokio::test]
async fn local_reload_of_a_nacos_bootstrap_requires_restart() {
    let (_dir, path, mut coordinator, status, handle) = local_reload_fixture().await;

    std::fs::write(
        &path,
        "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
         [config]\nsource='nacos'\n[config.nacos]\nserver_addr='127.0.0.1:8848'\n\
         namespace='public'\ngroup='DNS'\ndata_id='runtime'\n\
         cache_dir='/tmp/doggy-dns-test-cache'\n",
    )
    .expect("write Nacos bootstrap");

    let error = coordinator
        .reload(&handle, None)
        .await
        .expect_err("switching a local process to a Nacos bootstrap requires restart");
    assert_eq!(error.kind(), "restart_required");
    assert_eq!(
        error.message(),
        "changing configuration source requires restart"
    );
    assert_eq!(error.restart_reasons(), vec!["config.source".to_string()]);

    let dry = coordinator.dry_run_local().await;
    assert_eq!(dry.result, "restart_required");
    assert_eq!(dry.restart_required, vec!["config.source".to_string()]);
    assert_eq!(
        dry.message.as_deref(),
        Some("changing configuration source requires restart")
    );
    assert_eq!(status.snapshot().generation, 1);
}

#[tokio::test]
async fn commit_reprepares_sql_views_when_a_metadata_round_interleaves() {
    let mut fixture = sql_reload_fixture().await;
    let candidate = prepare_added_view(&fixture).await;

    let mut conn = SqliteConnection::connect(&fixture.url)
        .await
        .expect("writer connection");
    replace_sql_a(
        &mut conn,
        fixture.zone_id,
        "www.example.com.",
        Ipv4Addr::new(198, 51, 100, 2),
    )
    .await;
    let before = fixture.authority.reload_epoch();
    fixture
        .authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("metadata round");
    assert!(
        fixture.authority.reload_epoch() > before,
        "the metadata round must move the reload epoch between prepare and commit"
    );

    let applied = fixture
        .coordinator
        .commit(
            candidate,
            None,
            super::Deadline::with_budget(Duration::from_secs(10)),
        )
        .await
        .expect("commit candidate");
    assert!(applied);

    let reply = CapturingHandler::new();
    let request = doggy_dns_testutil::dns_request(41, "www.example.com.", RecordType::A, None);
    fixture
        .coordinator
        .runtime
        .handle_request::<_, TokioTime>(&request, reply.clone())
        .await;
    let message = reply.message().expect("serialized response");
    let addresses: Vec<Ipv4Addr> = message
        .answers
        .iter()
        .filter_map(|record| match &record.data {
            RData::A(A(ip)) => Some(*ip),
            _ => None,
        })
        .collect();
    assert_eq!(
        addresses,
        vec![Ipv4Addr::new(198, 51, 100, 2)],
        "commit must publish snapshot data re-prepared after the interleaving metadata round"
    );
}

#[tokio::test]
async fn commit_times_out_when_the_sql_reload_barrier_is_held() {
    let mut fixture = sql_reload_fixture().await;
    let candidate = prepare_added_view(&fixture).await;

    let guard = fixture.authority.reload_barrier().lock_owned().await;
    let started = tokio::time::Instant::now();
    let error = fixture
        .coordinator
        .commit(
            candidate,
            None,
            super::Deadline::with_budget(Duration::from_millis(50)),
        )
        .await
        .expect_err("commit must time out while the SQL reload barrier is held");
    assert_eq!(error.kind(), "failed");
    assert!(
        error.message().contains("SQL reload barrier"),
        "{}",
        error.message()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(guard);
}
