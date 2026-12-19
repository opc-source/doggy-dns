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
    Remote(Option<Arc<str>>),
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
    let _ = coordinator.take_last_changes();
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
                restart_required: Vec::new(),
                message: Some(error.message()),
            }));
        }
    }
}
