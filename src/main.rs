use anyhow::{Context, Result};
use doggy_dns_control::reload_control::{ReloadAdminError, ReloadOutcome};
use doggy_dns_core::config::{StartupFile, ViewCatalog, ViewPolicy, read_startup};
use doggy_dns_core::handler::AnswerRotation;
use doggy_dns_observability::Observability;
use doggy_dns_plugin::Middleware;
use remote::Startup;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tokio::sync::mpsc;

mod cache_admin;
mod control_plane;
mod dns;
mod explain_admin;
mod kernel;
mod plugins;
mod reload;
mod reload_admin;
mod remote;
mod sql_metrics;

/// XDP fast-path wiring, chosen per platform/feature so `async_main` stays
/// cfg-free: the Linux module owns the real manager, the stub does nothing.
#[cfg(all(feature = "xdp", target_os = "linux"))]
#[path = "xdp/linux.rs"]
mod xdp;
#[cfg(not(all(feature = "xdp", target_os = "linux")))]
#[path = "xdp/stub.rs"]
mod xdp;

// Non-musl, non-MSVC: the dependency lives under the matching target cfg in
// Cargo.toml. musl is excluded conservatively (not among the crate's tested
// targets; background-thread support is disabled there). MSVC is upstream's own
// exclusion (untested target; its README shows the same `not(msvc)` gate).
// Enabling the feature on either is a no-op.
#[cfg(all(
    feature = "jemalloc",
    not(target_env = "msvc"),
    not(target_env = "musl")
))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The allocator this binary links, under the same condition as the
/// `#[global_allocator]` above. Logged at startup so an image built with the
/// feature can be told apart at runtime.
const ALLOCATOR: &str = if cfg!(all(
    feature = "jemalloc",
    not(target_env = "msvc"),
    not(target_env = "musl")
)) {
    "jemalloc"
} else {
    "system"
};

/// How long the background tasks and the DNS runtime's own teardown get to
/// finish before we stop waiting. `server.shutdown_timeout` bounds the DNS
/// drain; this bounds the poller, the control plane and the runtime shutdown
/// behind it.
const BACKGROUND_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

fn main() -> Result<()> {
    // Load config before initializing tracing so log format and OTLP settings
    // are available to the subscriber.
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/doggy-dns.toml".to_string());
    let management = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build the management runtime")?;
    // Install before the first SDK request. SIGHUP otherwise terminates the
    // process while a slow configuration source is still connecting.
    let hup = {
        let _guard = management.enter();
        signal::unix::signal(signal::unix::SignalKind::hangup())?
    };
    let startup_file = read_startup(config_path.as_str())
        .with_context(|| format!("failed to load config from {config_path}"))?;
    let telemetry_config = match &startup_file {
        StartupFile::Local(loaded) => &loaded.config,
        StartupFile::Nacos(bootstrap) => bootstrap.base_config(),
    };
    let mut telemetry =
        Observability::init(telemetry_config).context("failed to initialize observability")?;
    // Initialize telemetry before Nacos connects so SDK logs are captured.
    let startup = match management.block_on(Startup::connect(startup_file)) {
        Ok(startup) => startup,
        Err(error) => {
            telemetry.shutdown();
            return Err(error).with_context(|| format!("failed to load config from {config_path}"));
        }
    };
    let config = &startup.loaded.config;

    tracing::info!("doggy-dns starting...");

    tracing::info!(
        listen_addr = %config.server.listen_addr,
        port = config.server.port,
        worker_threads = config.server.worker_threads,
        reuseport_listen_num = config.server.reuseport_listen_num,
        cpu_affinity = ?config.server.cpu_affinity,
        tcp_timeout = config.server.tcp_timeout,
        shutdown_timeout = config.server.shutdown_timeout,
        tls_enabled = config.server.tls.as_ref().is_some_and(|t| t.enabled),
        https_enabled = config.server.https.as_ref().is_some_and(|h| h.enabled),
        rrl_enabled = config.rrl.enabled,
        logging = config.middleware.logging,
        plugin_count = config.plugins.len(),
        source = ?config.delivery.source,
        observability_enabled = config.observability.enabled,
        allocator = ALLOCATOR,
        "loaded configuration"
    );

    for (i, plugin) in config.plugins.iter().enumerate() {
        tracing::info!(
            index = i,
            name = %plugin.name,
            kind = ?plugin.kind,
            enabled = plugin.enabled,
            "plugin configured"
        );
    }

    // The DNS sockets are bound and served on the DNS runtime's workers; the
    // management runtime on this thread carries everything else.
    let dns_runtime = dns::build_runtime(&config.server)?;
    let dns_handle = dns_runtime.handle();

    tracing::info!("management runtime built");

    // Runtime gauges are registered in `async_main`, once the authority chain
    // has revealed any dedicated recursive pools.

    let result = management.block_on(async {
        let mut tasks = BackgroundTasks::default();
        let result = async_main(startup, hup, &mut telemetry, dns_handle, &mut tasks).await;
        tasks.finish().await;
        result
    });

    // A clean drain ends with every DNS task finished; a forced exit or an
    // error cancels whatever is still running instead of waiting for it.
    if matches!(result, Ok(true)) {
        dns_runtime.shutdown_timeout(BACKGROUND_TASK_SHUTDOWN_GRACE);
    } else {
        dns_runtime.shutdown_background();
    }

    // Flush telemetry while the management runtime is still alive, including
    // when `async_main` returned an error (its `?` used to skip this shutdown).
    telemetry.shutdown();
    management.shutdown_timeout(BACKGROUND_TASK_SHUTDOWN_GRACE);
    result.map(|_| ())
}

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
#[derive(Default)]
struct BackgroundTasks {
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
    async fn finish(&mut self) {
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
async fn async_main(
    startup: Startup,
    mut hup: signal::unix::Signal,
    telemetry: &mut Observability,
    dns_handle: &tokio::runtime::Handle,
    tasks: &mut BackgroundTasks,
) -> Result<bool> {
    let Startup { loaded, mut remote } = startup;
    let reload_source = if remote.is_some() { "nacos" } else { "local" };
    let reload_loaded_from = remote
        .as_ref()
        .map(|source| source.loaded_from())
        .unwrap_or("file");
    let config = &loaded.config;
    // Profiles need a Tokio runtime for their HTTP exporter.
    telemetry.spawn_profiles();

    // Build the middleware chain. At most three with XDP on (logging, metrics,
    // the XDP cache writer), at most two without.
    let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::with_capacity(4);
    if let Some(metrics) = telemetry.metrics_middleware() {
        middlewares.push(metrics);
    }

    // Compile the client-region policy once. The catalog is immutable for the
    // process lifetime: it is built from config before any listener exists, so
    // every request selects from the same rules.
    let view_catalog = Arc::new(ViewCatalog::compile(&config.views)?);
    let views = ViewPolicy::new(Arc::clone(&view_catalog));

    // Initialize the XDP fast path (Linux + `xdp` feature; a stub elsewhere).
    // The handle owns the manager, which must stay alive for the server
    // lifetime — dropping it detaches the XDP program from the interface.
    let mut xdp = xdp::init(config, &mut middlewares, &view_catalog);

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
        );
        (Some(store), task)
    } else {
        (None, None)
    };
    tasks.sql_task = sql_task;

    // The runtime ACL is built once and shared: the handler reads it on every
    // query, and the control plane's `set_acl` tool swaps the policy inside
    // this same instance, so a change affects the next query.
    let acl = doggy_dns_core::security::Acl::new(config.acl.clone())
        .map_err(|error| anyhow::anyhow!("invalid acl config: {error}"))?;
    // Mirror the policy into the XDP maps before any query can arrive. A missing
    // sink (no fast path) leaves userspace enforcing the policy alone.
    if let Some(sink) = xdp.take_acl_sink() {
        acl.attach_kernel(sink);
    }

    // RRL is process state: the config is validated once here, the handler reads
    // the shared limiter on every client UDP response, and the kernel
    // sync sink below covers XDP cache hits.
    let rrl = doggy_dns_core::security::Rrl::new(config.rrl.clone())
        .map_err(|error| anyhow::anyhow!("invalid rrl config: {error}"))?;
    // Mirror the RRL policy into the kernel maps. Without a sink (no fast
    // path) the userspace limiter alone covers every response.
    if let Some(sink) = xdp.take_rrl_sink() {
        rrl.attach_kernel(sink);
    }

    let kernel = xdp.take_kernel_port();
    let reload_state =
        reload_admin::ReloadState::new(reload_source, reload_loaded_from, kernel.clone());
    if let Some(metrics) = telemetry.config_metrics() {
        reload_state.attach_metrics(metrics);
    }
    let factory = reload::Factory {
        middleware: middlewares,
        acl: acl.clone(),
        rrl: rrl.clone(),
        views,
        kernel,
        xdp_enabled: xdp.enabled(),
        purge: xdp.take_cache_purge(),
        rotation: AnswerRotation::new(config.response.rotate_answers),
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
    if let Some(source) = &mut remote {
        tasks.lkg = Some(source.start(&mut live));
        if let Some(probe) = source.persisted_probe() {
            reload_state.set_persisted_probe(probe);
        }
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
    let reload_admin = Arc::new(reload_admin::ReloadAdminHandle::new(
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

    // Wait for SIGINT or SIGTERM, then cancel the server
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .expect("failed to register SIGTERM handler");

    tokio::select! {
        result = run_reloads(
            remote.as_mut(),
            &mut hup,
            &mut coordinator,
            dns_handle,
            reload_rx,
            Arc::clone(&reload_state),
        ) => result?,
        _ = signal::ctrl_c() => tracing::info!("received SIGINT, shutting down..."),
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

enum ReloadEvent {
    Local,
    Remote(Option<Arc<str>>),
    Request(reload_admin::ReloadRequest),
}

async fn run_reloads(
    mut remote: Option<&mut remote::Remote>,
    hup: &mut signal::unix::Signal,
    coordinator: &mut reload::Coordinator,
    dns_handle: &tokio::runtime::Handle,
    mut requests: mpsc::Receiver<reload_admin::ReloadRequest>,
    state: Arc<reload_admin::ReloadState>,
) -> Result<()> {
    if let Some(source) = remote.as_deref_mut() {
        state.record_started();
        let result = source.reload(None, coordinator, dns_handle).await;
        finish_remote_reload(&state, result, source);
    }
    loop {
        let event = if remote.is_some() {
            let source = remote.as_deref_mut().expect("remote checked");
            tokio::select! {
                signal = hup.recv() => {
                    if signal.is_none() {
                        anyhow::bail!("SIGHUP listener stopped");
                    }
                    ReloadEvent::Local
                }
                notified = source.wait() => ReloadEvent::Remote(notified),
                request = requests.recv() => match request {
                    Some(request) => ReloadEvent::Request(request),
                    None => anyhow::bail!("reload request channel closed"),
                },
            }
        } else {
            tokio::select! {
                signal = hup.recv() => {
                    if signal.is_none() {
                        anyhow::bail!("SIGHUP listener stopped");
                    }
                    ReloadEvent::Local
                }
                request = requests.recv() => match request {
                    Some(request) => ReloadEvent::Request(request),
                    None => anyhow::bail!("reload request channel closed"),
                },
            }
        };
        match event {
            ReloadEvent::Local => {
                state.record_started();
                let result = coordinator.reload(dns_handle).await;
                finish_local_reload(&state, result);
            }
            ReloadEvent::Remote(notified) => {
                let source = remote.as_deref_mut().expect("remote checked");
                state.record_started();
                let result = source.reload(notified, coordinator, dns_handle).await;
                finish_remote_reload(&state, result, source);
            }
            ReloadEvent::Request(request) => {
                handle_reload_request(
                    request,
                    remote.as_deref_mut(),
                    coordinator,
                    dns_handle,
                    &state,
                )
                .await;
            }
        }
    }
}

fn finish_local_reload(state: &reload_admin::ReloadState, result: Result<(), reload::ReloadError>) {
    if let Err(error) = result {
        error.log();
        state.record_error(error.kind(), error.message());
    }
}

fn finish_remote_reload(
    state: &reload_admin::ReloadState,
    result: Result<bool, reload::ReloadError>,
    source: &remote::Remote,
) {
    match result {
        Ok(updated) => {
            state.record_remote_success();
            state.set_loaded_from(source.loaded_from());
            if !updated {
                state.record_unchanged();
            }
        }
        Err(error) => {
            error.log();
            state.record_error(error.kind(), error.message());
        }
    }
}

async fn handle_reload_request(
    request: reload_admin::ReloadRequest,
    mut remote: Option<&mut remote::Remote>,
    coordinator: &mut reload::Coordinator,
    dns_handle: &tokio::runtime::Handle,
    state: &reload_admin::ReloadState,
) {
    let generation = state.generation();
    if let Some(expected) = request.expected_generation
        && expected != generation
    {
        let _ = request.reply.send(Err(ReloadAdminError::Conflict(format!(
            "expected generation {expected}, current generation {generation}"
        ))));
        return;
    }
    if request.dry_run {
        let outcome = if let Some(source) = remote {
            match source.dry_run_candidate().await {
                Ok(loaded) => coordinator.dry_run(loaded),
                Err(error) => ReloadOutcome {
                    result: error.kind().to_string(),
                    dry_run: true,
                    generation,
                    changes: Vec::new(),
                    restart_required: Vec::new(),
                    message: Some(error.message()),
                },
            }
        } else {
            coordinator.dry_run_local().await
        };
        let _ = request.reply.send(Ok(outcome));
        return;
    }
    state.record_started();
    let result: Result<bool, reload::ReloadError> = if let Some(source) = remote.as_deref_mut() {
        source.reload(None, coordinator, dns_handle).await
    } else {
        coordinator.reload(dns_handle).await.map(|()| true)
    };
    match result {
        Ok(updated) => {
            if let Some(source) = remote.as_deref() {
                state.record_remote_success();
                state.set_loaded_from(source.loaded_from());
                if !updated {
                    state.record_unchanged();
                }
            }
            let status = state.snapshot();
            let _ = request.reply.send(Ok(ReloadOutcome {
                result: status
                    .last_result
                    .unwrap_or_else(|| "unchanged".to_string()),
                dry_run: false,
                generation: status.generation,
                changes: Vec::new(),
                restart_required: Vec::new(),
                message: None,
            }));
        }
        Err(error) => {
            error.log();
            state.record_error(error.kind(), error.message());
            let _ = request.reply.send(Ok(ReloadOutcome {
                result: error.kind().to_string(),
                dry_run: false,
                generation: state.generation(),
                changes: Vec::new(),
                restart_required: Vec::new(),
                message: Some(error.message()),
            }));
        }
    }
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
