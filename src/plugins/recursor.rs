use super::Resource;
use anyhow::{Context, Result};
use doggy_dns_control::live::LiveState;
use doggy_dns_core::config::RecursivePluginConfig;
use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursionPool, RecursiveAuthority, RecursiveConfig,
};
use std::sync::Arc;

pub(crate) struct RecursivePlugin {
    name: String,
    authority: Arc<RecursiveAuthority>,
}

impl RecursivePlugin {
    pub(crate) fn register(&self, live: &mut LiveState) {
        let authority = Arc::clone(&self.authority);
        live.register_recursive(self.name.clone(), move || recursive_signal(&authority));
    }

    pub(crate) fn start(&self) -> tokio::task::JoinHandle<()> {
        self.authority.spawn_prime()
    }
}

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

pub(super) struct Built {
    pub resource: Resource,
    pub runtime: Option<(tokio::runtime::Handle, &'static str)>,
    pub probe: Option<RecursivePlugin>,
}

pub(super) fn build(
    settings: &RecursivePluginConfig,
    index: usize,
    name: &str,
    dns_handle: &tokio::runtime::Handle,
) -> Result<Built> {
    let config = RecursiveConfig {
        label: name.to_string(),
        roots_path: std::path::PathBuf::from(settings.roots.as_deref().unwrap_or_default()),
        cache_size: settings.cache_size() as u64,
        min_ttl: std::time::Duration::from_secs(u64::from(settings.min_ttl())),
        max_ttl: std::time::Duration::from_secs(u64::from(settings.max_ttl())),
        case_randomization: settings.case_randomization(),
        max_inflight: settings.max_inflight_lookups(),
    };
    let executor = match settings.worker_threads {
        Some(threads) => RecursionExecutor::Dedicated(
            RecursionPool::new(threads)
                .with_context(|| format!("plugins[{index}].worker_threads"))?,
        ),
        None => RecursionExecutor::Shared(dns_handle.clone()),
    };
    let authority = Arc::new(
        RecursiveAuthority::new(config, executor)
            .with_context(|| format!("plugins[{index}].roots"))?,
    );
    let runtime = authority
        .dedicated()
        .map(|(handle, _)| (handle.clone(), "recursive"));
    let probe = RecursivePlugin {
        name: name.to_string(),
        authority: Arc::clone(&authority),
    };
    Ok(Built {
        resource: Resource::Resolver {
            handler: authority.clone(),
            cache: authority,
        },
        runtime,
        probe: Some(probe),
    })
}
