//! Runtime wiring for the doggy-dns binary: management runtime, listener
//! lifecycle, reload coordination and the control-plane adapters.

use anyhow::{Context, Result};
use doggy_dns_basic::{StartupFile, read_startup};
use doggy_dns_observability::Observability;
use remote::Startup;
use std::time::Duration;
use tokio::signal;

mod admin_parse;
mod app;
mod cache_admin;
mod control_plane;
mod dns;
mod explain_admin;
mod kernel;
mod plugins;
mod reload;
mod reload_admin;
mod reload_driver;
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

/// The allocator the binary links, under the same condition as the
/// `#[global_allocator]` in `src/main.rs`. Logged at startup so an image built
/// with the feature can be told apart at runtime.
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
pub(crate) const BACKGROUND_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Run the DNS server until shutdown. The binary keeps only the global
/// allocator wiring and delegates the runtime to this crate.
pub fn run() -> Result<()> {
    // Load config before initializing tracing so log format and OTLP settings
    // are available to the subscriber.
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/doggy-dns.toml".to_string());
    let management = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build the management runtime")?;
    // Install before the first SDK request. Without these handlers a signal
    // arriving during a slow configuration source connect or startup build
    // would terminate the process before telemetry, LKG and the control plane
    // can clean up.
    let (hup, mut sigterm, mut sigint) = {
        let _guard = management.enter();
        (
            signal::unix::signal(signal::unix::SignalKind::hangup())?,
            signal::unix::signal(signal::unix::SignalKind::terminate())?,
            signal::unix::signal(signal::unix::SignalKind::interrupt())?,
        )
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
    let startup = match management.block_on(async {
        tokio::select! {
            result = Startup::connect(startup_file) => Some(result),
            _ = sigterm.recv() => None,
            _ = sigint.recv() => None,
        }
    }) {
        Some(Ok(startup)) => startup,
        Some(Err(error)) => {
            telemetry.shutdown();
            return Err(error).with_context(|| format!("failed to load config from {config_path}"));
        }
        None => {
            tracing::info!("shutdown requested during startup");
            telemetry.shutdown();
            management.shutdown_timeout(BACKGROUND_TASK_SHUTDOWN_GRACE);
            return Ok(());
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
            name = %plugin.name(),
            kind = ?plugin.kind(),
            enabled = plugin.enabled(),
            "plugin configured"
        );
    }

    // The DNS sockets are bound and served on the DNS runtime's workers; the
    // management runtime on this thread carries everything else.
    let dns_runtime = match dns::build_runtime(&config.server) {
        Ok(runtime) => runtime,
        Err(error) => {
            telemetry.shutdown();
            return Err(error);
        }
    };
    let dns_handle = dns_runtime.handle();

    tracing::info!("management runtime built");

    // Runtime gauges are registered in `async_main`, once the authority chain
    // has revealed any dedicated recursive pools.

    let result = management.block_on(async {
        let mut tasks = app::BackgroundTasks::default();
        let result = app::async_main(
            startup,
            hup,
            sigterm,
            sigint,
            &mut telemetry,
            dns_handle,
            &mut tasks,
        )
        .await;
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
