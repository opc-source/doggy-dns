//! Management runtime, listener lifecycle and background task ownership.

use crate::BACKGROUND_TASK_SHUTDOWN_GRACE;
use crate::reload_admin::{ReloadAdminHandle, ReloadState};
use crate::reload_driver::run_reloads;
use crate::remote;
use crate::{control_plane, dns, plugins, reload, sql_metrics, xdp};
use anyhow::Result;
use doggy_dns_basic::{ViewPolicy, validate::CompiledRuntime};
use doggy_dns_control::reload_control::LoadedFrom;
use doggy_dns_core::handler::AnswerRotation;
use doggy_dns_observability::Observability;
use doggy_dns_plugin::Middleware;
use remote::Startup;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tokio::sync::mpsc;

/// Root probes started after the DNS port is bound; aborted on every exit.
#[derive(Default)]
struct PrimeTasks(Vec<tokio::task::JoinHandle<()>>);

impl PrimeTasks {
    fn abort(&mut self) {
        for task in self.0.drain(..) {
            task.abort();
        }
    }
}

impl Drop for PrimeTasks {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Background work `async_main` starts that must be stopped on every exit path,
/// including a server that stops on its own and any early `?` arm. It lives
/// outside the fallible body so [`async_main`] runs one cleanup sequence before
/// returning whatever the body produced.
///
/// Kernel reconciliation, the XDP retry and the kernel log drain are detached
/// tasks that end with the management runtime; they hold no state that must
/// outlive shutdown.
#[derive(Default)]
pub(crate) struct BackgroundTasks {
    lkg: Option<tokio::task::JoinHandle<()>>,
    xdp_task: Option<(
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    )>,
    mcp_handle: Option<doggy_dns_control::ControlPlaneHandle>,
    sql_task: Option<(
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    )>,
    prime_tasks: PrimeTasks,
}

impl BackgroundTasks {
    pub(crate) async fn finish(&mut self) {
        if let Some(task) = self.lkg.take() {
            await_shutdown("LKG writer", task).await;
        }
        // Stop the stats poller and let it perform its final map read before the
        // telemetry providers are flushed in main().
        if let Some((stop, handle)) = self.xdp_task.take() {
            let _ = stop.send(true);
            await_shutdown("xdp stats poller", handle).await;
        }

        // Shut down the control plane listener.
        if let Some(handle) = self.mcp_handle.take() {
            handle.cancel.cancel();
            await_shutdown("mcp server", handle.wait()).await;
        }

        // Stop the SQL snapshot collector after the control plane no longer
        // reads it.
        if let Some((stop, handle)) = self.sql_task.take() {
            let _ = stop.send(true);
            await_shutdown("sql metrics poller", handle).await;
        }

        self.prime_tasks.abort();
    }
}

/// Returns whether the DNS drain finished inside `shutdown_timeout`. `false`
/// means `main` must not wait for the DNS runtime.
pub(crate) async fn async_main(
    startup: Startup,
    mut hup: signal::unix::Signal,
    mut sigterm: signal::unix::Signal,
    mut sigint: signal::unix::Signal,
    telemetry: &mut Observability,
    dns_handle: &tokio::runtime::Handle,
    tasks: &mut BackgroundTasks,
) -> Result<bool> {
    let Startup { loaded, mut remote } = startup;
    let reload_source = loaded.config.delivery.source;
    let reload_loaded_from = remote
        .as_ref()
        .map(|source| source.loaded_from())
        .unwrap_or(LoadedFrom::File);
    let reload_lkg_since = remote.as_ref().and_then(|source| source.lkg_since());
    let config = &loaded.config;
    // Profiles need a Tokio runtime for their HTTP exporter.
    telemetry.spawn_profiles();

    // Build the middleware chain. At most three with XDP on (logging, metrics,
    // the XDP cache writer), at most two without.
    let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::with_capacity(4);
    if let Some(metrics) = telemetry.metrics_middleware() {
        middlewares.push(metrics);
    }

    // Reuse the policies validation already compiled: the view catalog, ACL
    // and RRL are built once here and the same artifacts seed the kernel.
    let CompiledRuntime {
        acl: compiled_acl,
        rrl: compiled_rrl,
        views: compiled_views,
    } = loaded.runtime.clone();
    // A reload publishes a replacement through the shared ViewPolicy.
    let view_catalog = Arc::new(compiled_views);
    let views = ViewPolicy::new(Arc::clone(&view_catalog));

    // Initialize the XDP fast path (Linux + `xdp` feature; a stub elsewhere).
    // The handle owns the manager, which must stay alive for the server
    // lifetime — dropping it detaches the XDP program from the interface.
    let mut xdp = xdp::init(
        config,
        &mut middlewares,
        &view_catalog,
        &compiled_acl,
        &compiled_rrl,
    );

    tasks.xdp_task = xdp::start_stats(
        &mut xdp,
        telemetry.xdp_metrics(),
        Duration::from_secs(config.observability.metrics.interval_secs.max(1)),
    );

    // Build authority chain from plugins. The watchers stay alive for the
    // control plane's live signals, the cache handles go to the flush_cache
    // admin, and the SQL authorities move into the snapshot collector.
    let mut build =
        plugins::build_authority_chain(config, plugins::Resources::new(), &views, dns_handle)
            .await?;
    let watchers = std::mem::take(&mut build.watchers);
    let sql = std::mem::take(&mut build.sql);
    let recursive = std::mem::take(&mut build.recursive);
    let runtimes = std::mem::take(&mut build.runtimes);
    {
        let mut runtime_refs: Vec<(&tokio::runtime::Handle, &'static str)> =
            Vec::with_capacity(1 + runtimes.len());
        runtime_refs.push((dns_handle, "dns"));
        for (handle, label) in &runtimes {
            runtime_refs.push((handle, *label));
        }
        telemetry.register_tokio_runtimes(&runtime_refs);
    }
    let has_sql = !sql.is_empty();

    // One snapshot per interval, shared by `/readyz` and the OTLP recorder.
    // Start it only when one of them is enabled.
    let (sql_store, sql_task) = if config.control.enabled || telemetry.sql_metrics().is_some() {
        let (store, task) = sql_metrics::start(
            sql,
            telemetry.sql_metrics(),
            config.observability.metrics.per_zone_sql,
            Duration::from_secs(config.observability.metrics.interval_secs.max(1)),
        )
        .await;
        (Some(store), task)
    } else {
        (None, None)
    };
    tasks.sql_task = sql_task;

    // The runtime ACL is built once and shared: the handler reads it on every
    // query, and the control plane's `set_acl` tool swaps the policy inside
    // this same instance, so a change affects the next query.
    let acl = doggy_dns_core::security::Acl::from_compiled(config.acl.clone(), compiled_acl);
    // Mirror the policy into the XDP maps before any query can arrive. A missing
    // sink (no fast path) leaves userspace enforcing the policy alone.
    if let Some(sink) = xdp.take_acl_sink() {
        acl.attach_kernel(sink);
    }

    // RRL is process state: the config is validated once here, the handler reads
    // the shared limiter on every client UDP response, and the kernel
    // sync sink below covers XDP cache hits.
    let rrl = doggy_dns_core::security::Rrl::from_compiled(config.rrl.clone(), compiled_rrl);
    // Mirror the RRL policy into the kernel maps. Without a sink (no fast
    // path) the userspace limiter alone covers every response.
    if let Some(sink) = xdp.take_rrl_sink() {
        rrl.attach_kernel(sink);
    }

    let kernel = xdp.take_kernel_port();
    let reload_state = ReloadState::new(
        reload_source,
        reload_loaded_from,
        kernel.clone(),
        reload_lkg_since,
    );
    let factory = reload::Factory {
        middleware: middlewares,
        acl: acl.clone(),
        rrl: rrl.clone(),
        views,
        kernel,
        xdp_enabled: xdp.enabled(),
        purge: xdp.take_cache_purge(),
        rotation: AnswerRotation::new(config.response.rotate_answers),
        dns_handle: dns_handle.clone(),
    };
    let mut coordinator = reload::Coordinator::new(
        factory,
        loaded,
        build,
        view_catalog,
        Arc::clone(&reload_state),
    );
    let config = coordinator.config();

    // The kernel answers a cache hit without asking userspace again, so the
    // record order frozen into the cached reply is the one every hit replays
    // until the entry expires. Say it once, at startup, rather than letting it
    // look like rotation is broken.
    if xdp.enabled() && config.response.rotate_answers {
        tracing::warn!(
            "answer rotation applies to userspace answers only: an XDP cache hit replays the \
             order captured when the entry was written until its TTL expires"
        );
    }
    if xdp.enabled() && config.rrl.enabled {
        tracing::info!(
            "RRL is enforced in userspace and, for XDP cache hits, in the kernel; the two \
             tables keep separate budgets, and the kernel side is a per-CPU approximation"
        );
    }
    if xdp.enabled() && has_sql {
        tracing::warn!(
            "the XDP cache is not invalidated by SQL zone commits: a sql plugin's entries are \
             replayed until their own deadline (min(answer TTL, xdp.positive_ttl), or \
             xdp.negative_ttl for a negative), so a committed change converges after one entry \
             lifetime; flush_cache clears the kernel map at once"
        );
    }

    // Bind and serve on the DNS runtime. This returns only once every DNS
    // socket is listening, so a bind failure is still a startup error.
    let dns::ServerHandle {
        stop: server_stop,
        mut done,
    } = dns::start_server(
        dns_handle,
        config.server.clone(),
        coordinator.runtime.clone(),
    )
    .await?;

    tracing::info!("doggy-dns is ready");

    // The probe starts only after the port is bound: startup (and its logs)
    // reads as "serving, probing the roots", never "probing while unbindable".
    let mut live = control_plane::build_live_state(&watchers, sql_store.as_ref(), xdp.enabled());
    let config_metrics = telemetry.config_metrics();
    if let Some(source) = &mut remote {
        let on_persist_failure = config_metrics.as_ref().map(|metrics| {
            let metrics = Arc::clone(metrics);
            Arc::new(move |delta: u64| metrics.record_persist_failures(delta))
                as crate::remote::PersistFailureRecorder
        });
        tasks.lkg = Some(source.start(&mut live, on_persist_failure));
        if let Some(probe) = source.persisted_probe() {
            reload_state.set_persisted_probe(probe);
        }
    }
    if let Some(metrics) = config_metrics {
        reload_state.attach_metrics(metrics);
    }
    {
        let reload_state = Arc::clone(&reload_state);
        live.register("reload", move || {
            serde_json::to_value(reload_state.snapshot()).expect("reload status is serializable")
        });
    }
    let mut probes = Vec::with_capacity(recursive.len());
    for plugin in recursive {
        plugin.register(&mut live);
        probes.push(plugin.start());
    }
    // Owned by the cleanup guard so every exit path aborts the probes before
    // the recursor instances (and their pools) drop.
    tasks.prime_tasks = PrimeTasks(probes);
    let live = Arc::new(live);

    // Start the control plane if enabled, keeping its port if the previous
    // process has not released it yet (non-fatal either way). The XDP
    // attach flag is fixed after startup — the manager lives as long as this
    // function and dropping it detaches the program.
    let runtime = coordinator.runtime.clone();
    let (reload_tx, reload_rx) = mpsc::channel(8);
    let reload_admin = Arc::new(ReloadAdminHandle::new(
        Arc::clone(&reload_state),
        reload_tx.clone(),
    ));
    tasks.mcp_handle = control_plane::start_control_plane(
        config,
        Arc::new(move || runtime.tools()),
        live,
        telemetry.log_level(),
        reload_admin,
        Arc::clone(&reload_state),
        control_plane::acl_admin(acl.clone(), Arc::clone(&reload_state)),
        control_plane::rrl_admin(rrl.clone(), Arc::clone(&reload_state)),
    );
    let _reload_tx = reload_tx;

    // Run server until shutdown signal
    let shutdown_timeout = Duration::from_secs(config.server.shutdown_timeout);

    // Wait for SIGINT or SIGTERM, then cancel the server. Both signals were
    // registered before startup, so a signal that arrived earlier is queued
    // here rather than terminating the process without cleanup.
    tokio::select! {
        result = run_reloads(
            remote.as_mut(),
            &mut hup,
            &mut coordinator,
            dns_handle,
            reload_rx,
            Arc::clone(&reload_state),
        ) => result?,
        _ = sigint.recv() => tracing::info!("received SIGINT, shutting down..."),
        _ = sigterm.recv() => tracing::info!("received SIGTERM, shutting down..."),
        result = done.recv() => {
            // Server stopped on its own (socket error, etc.)
            match result {
                Some(server_result) => server_result?,
                None => anyhow::bail!("dns server task exited without reporting its result"),
            }
            tracing::info!("server stopped");
            return Ok(true);
        }
    }

    // Signal received — ask the DNS server to drain, bounded by the timeout
    let _ = server_stop.send(true);
    let drained = match tokio::time::timeout(shutdown_timeout, done.recv()).await {
        Ok(Some(server_result)) => {
            server_result?;
            tracing::info!("doggy-dns shut down gracefully");
            true
        }
        Ok(None) => anyhow::bail!("dns server task exited without reporting its result"),
        Err(_) => {
            tracing::warn!(
                "shutdown drain timed out after {}s, forcing exit",
                shutdown_timeout.as_secs()
            );
            false
        }
    };

    Ok(drained)
}

/// Await a background task's shutdown with a fixed 2-second grace, logging the
/// three outcomes (clean stop / error / timeout) under a shared label.
async fn await_shutdown<F, E>(label: &str, task: F)
where
    F: Future<Output = std::result::Result<(), E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(BACKGROUND_TASK_SHUTDOWN_GRACE, task).await {
        Ok(Ok(())) => tracing::info!("{label} shut down"),
        Ok(Err(error)) => tracing::warn!(%error, "{label} task failed during shutdown"),
        Err(_) => {
            tracing::warn!("{label} shutdown timed out after {BACKGROUND_TASK_SHUTDOWN_GRACE:?}")
        }
    }
}
