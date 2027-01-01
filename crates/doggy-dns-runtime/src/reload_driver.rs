//! Serialized reload loop: SIGHUP, remote notifications and MCP requests.

use crate::reload;
use crate::reload_admin;
use crate::remote;
use anyhow::Result;
use doggy_dns_control::reload_control::{ReloadAdminError, ReloadOutcome};
use std::sync::Arc;
use tokio::signal;
use tokio::sync::mpsc;

enum ReloadEvent {
    Local,
    Remote {
        notified: Option<Arc<str>>,
        periodic: bool,
    },
    Request(reload_admin::ReloadRequest),
}

pub(crate) async fn run_reloads(
    mut remote: Option<&mut remote::Remote>,
    hup: &mut signal::unix::Signal,
    coordinator: &mut reload::Coordinator,
    dns_handle: &tokio::runtime::Handle,
    mut requests: mpsc::Receiver<reload_admin::ReloadRequest>,
    state: Arc<reload_admin::ReloadState>,
) -> Result<()> {
    if let Some(source) = remote.as_deref_mut() {
        state.record_started();
        let result = source.reload(None, None, coordinator, dns_handle).await;
        finish_remote_reload(&state, result, source, false);
    }
    loop {
        let event = if remote.is_some() {
            let source = remote.as_deref_mut().expect("remote checked");
            tokio::select! {
                signal = hup.recv() => {
                    if signal.is_none() {
                        anyhow::bail!("SIGHUP listener stopped");
                    }
                    hup_event(true)
                }
                wake = source.wait() => remote_event(wake),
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
                    hup_event(false)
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
                let result = coordinator.reload(dns_handle, None).await;
                finish_local_reload(&state, result);
            }
            ReloadEvent::Remote { notified, periodic } => {
                let source = remote.as_deref_mut().expect("remote checked");
                if periodic {
                    state.record_poll_started();
                } else {
                    state.record_started();
                }
                let result = source.reload(notified, None, coordinator, dns_handle).await;
                finish_remote_reload(&state, result, source, periodic);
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

/// SIGHUP re-reads the startup source: the remote ConfigService document for
/// a Nacos bootstrap, or the local file otherwise.
fn hup_event(remote: bool) -> ReloadEvent {
    if remote {
        ReloadEvent::Remote {
            notified: None,
            periodic: false,
        }
    } else {
        ReloadEvent::Local
    }
}

fn remote_event(wake: remote::Wake) -> ReloadEvent {
    match wake {
        remote::Wake::Notified(notified) => ReloadEvent::Remote {
            notified,
            periodic: false,
        },
        remote::Wake::Poll => ReloadEvent::Remote {
            notified: None,
            periodic: true,
        },
    }
}

fn dry_run_result(result: &str) -> &'static str {
    match result {
        "planned" => "planned",
        "unchanged" => "unchanged",
        "rejected" => "rejected",
        "restart_required" => "restart_required",
        _ => "failed",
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
    periodic: bool,
) {
    match result {
        Ok(updated) => {
            state.record_remote_success();
            state.set_loaded_from(source.loaded_from());
            if !updated {
                if periodic {
                    state.record_poll_unchanged();
                } else {
                    state.record_unchanged();
                }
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
    if request.reply.is_closed() {
        return;
    }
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
        let started = tokio::time::Instant::now();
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
        state.record_dry_run(
            dry_run_result(&outcome.result),
            started.elapsed().as_secs_f64() * 1000.0,
        );
        let _ = request.reply.send(Ok(outcome));
        return;
    }
    state.record_started();
    let _ = coordinator.take_last_changes();
    let result: Result<bool, reload::ReloadError> = if let Some(source) = remote.as_deref_mut() {
        source
            .reload(None, request.expected_generation, coordinator, dns_handle)
            .await
    } else {
        coordinator
            .reload(dns_handle, request.expected_generation)
            .await
            .map(|()| true)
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
                changes: coordinator.take_last_changes(),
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
                restart_required: error.restart_reasons(),
                message: Some(error.message()),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sighup_targets_the_startup_configuration_source() {
        assert!(matches!(hup_event(false), ReloadEvent::Local));
        assert!(matches!(
            hup_event(true),
            ReloadEvent::Remote {
                notified: None,
                periodic: false
            }
        ));
        assert!(matches!(
            remote_event(remote::Wake::Notified(Some(Arc::from("x")))),
            ReloadEvent::Remote {
                notified: Some(_),
                periodic: false
            }
        ));
        assert!(matches!(
            remote_event(remote::Wake::Poll),
            ReloadEvent::Remote {
                notified: None,
                periodic: true
            }
        ));
    }

    #[test]
    fn dry_run_results_keep_failed_and_rejected_labels() {
        assert_eq!(dry_run_result("planned"), "planned");
        assert_eq!(dry_run_result("failed"), "failed");
        assert_eq!(dry_run_result("rejected"), "rejected");
        assert_eq!(dry_run_result("unexpected"), "failed");
    }

    #[test]
    fn finish_local_reload_records_failed_and_rejected_status() {
        let state = reload_admin::ReloadState::new(
            doggy_dns_basic::Source::Local,
            doggy_dns_control::reload_control::LoadedFrom::File,
            None,
            None,
        );
        finish_local_reload(
            &state,
            Err(reload::ReloadError::failed(anyhow::anyhow!(
                "could not read the configuration file"
            ))),
        );
        let failed = state.snapshot();
        assert_eq!(failed.last_result.as_deref(), Some("failed"));
        assert_eq!(
            failed.last_error.as_deref(),
            Some("could not read the configuration file")
        );
        assert_eq!(failed.generation, 1);
        assert!(!failed.in_progress);

        finish_local_reload(
            &state,
            Err(reload::ReloadError::rejected(anyhow::anyhow!(
                "could not parse or validate the configuration file"
            ))),
        );
        let rejected = state.snapshot();
        assert_eq!(rejected.last_result.as_deref(), Some("rejected"));
        assert_eq!(
            rejected.last_error.as_deref(),
            Some("could not parse or validate the configuration file")
        );
        assert_eq!(rejected.generation, 1);
        assert!(!rejected.in_progress);
    }

    #[test]
    fn a_periodic_unchanged_poll_keeps_the_last_result() {
        let state = reload_admin::ReloadState::new(
            doggy_dns_basic::Source::Local,
            doggy_dns_control::reload_control::LoadedFrom::File,
            None,
            None,
        );
        assert_eq!(state.snapshot().last_result.as_deref(), Some("applied"));
        state.record_poll_unchanged();
        let status = state.snapshot();
        assert_eq!(status.last_result.as_deref(), Some("applied"));
        assert!(!status.in_progress);
    }

    #[tokio::test]
    async fn a_closed_caller_is_skipped_before_acting() {
        use crate::plugins::Resources;
        use crate::reload::Factory;
        use crate::reload_admin::ReloadRequest;
        use doggy_dns_basic::{ViewCatalog, ViewPolicy};
        use doggy_dns_control::reload_control::LoadedFrom;
        use doggy_dns_core::handler::AnswerRotation;

        let dir = doggy_dns_testutil::TempDir::new().expect("temp dir");
        let path = dir.path().join("doggy-dns.toml");
        std::fs::write(
            &path,
            "[server]\nlisten_addr='127.0.0.1'\nport=15353\nworker_threads=1\n\
             [[plugins]]\nname='upstream'\nkind='forward'\n\
             upstream=['127.0.0.1:9']\n",
        )
        .expect("write config");
        let loaded = doggy_dns_basic::load_config(&path).expect("load config");
        let view_catalog = Arc::new(ViewCatalog::compile(&loaded.config.views).expect("views"));
        let views = ViewPolicy::new(Arc::clone(&view_catalog));
        let handle = tokio::runtime::Handle::current();
        let build = crate::plugins::build_authority_chain(
            &loaded.config,
            Resources::new(),
            &views,
            &handle,
        )
        .await
        .expect("build chain");
        let factory = Factory {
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
        let state = Arc::new(reload_admin::ReloadState::new(
            loaded.config.delivery.source,
            LoadedFrom::File,
            None,
            None,
        ));
        let mut coordinator =
            reload::Coordinator::new(factory, loaded, build, view_catalog, Arc::clone(&state));
        let (reply, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        let request = ReloadRequest {
            dry_run: false,
            expected_generation: None,
            reply,
        };
        handle_reload_request(request, None, &mut coordinator, &handle, &state).await;
        assert_eq!(state.generation(), 1, "a skipped request must not publish");
        assert_eq!(
            state.snapshot().last_result.as_deref(),
            Some("applied"),
            "a skipped request must not record a reload result"
        );
    }
}
