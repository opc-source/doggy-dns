//! Shared reload status plus the MCP adapter that forwards reload requests to
//! the single management loop.

use crate::kernel::KernelPort;
use anyhow::Result;
use async_trait::async_trait;
use doggy_dns_control::reload_control::{
    ReloadAdmin, ReloadAdminError, ReloadOutcome, ReloadStatus,
};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

pub(crate) struct ReloadState {
    inner: Mutex<ReloadStatus>,
    kernel: Option<Arc<dyn KernelPort>>,
    persisted_probe: Mutex<Option<Box<dyn Fn() -> bool + Send + Sync>>>,
}

impl ReloadState {
    pub(crate) fn new(
        source: &str,
        loaded_from: &str,
        kernel: Option<Arc<dyn KernelPort>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(ReloadStatus {
                source: source.to_string(),
                loaded_from: loaded_from.to_string(),
                generation: 1,
                persisted: source == "local",
                ..ReloadStatus::default()
            }),
            kernel,
            persisted_probe: Mutex::new(None),
        })
    }

    pub(crate) fn set_persisted_probe(&self, probe: Box<dyn Fn() -> bool + Send + Sync>) {
        *self
            .persisted_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(probe);
    }

    pub(crate) fn snapshot(&self) -> ReloadStatus {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(kernel) = &self.kernel {
            status.kernel_pending = kernel.pending();
        }
        if let Some(probe) = self
            .persisted_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            status.persisted = probe();
        }
        status
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    pub(crate) fn record_started(&self) {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = true;
        status.last_error = None;
    }

    pub(crate) fn record_applied(&self) -> u64 {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = false;
        status.last_result = Some("applied".to_string());
        status.last_applied = u64::try_from(doggy_dns_core::config::time::unix_now_secs()).ok();
        status.last_error = None;
        status.generation += 1;
        status.generation
    }

    pub(crate) fn record_unchanged(&self) {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = false;
        status.last_result = Some("unchanged".to_string());
        status.last_error = None;
    }

    pub(crate) fn record_error(&self, result: &str, message: String) {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.in_progress = false;
        status.last_result = Some(result.to_string());
        status.last_error = Some(message);
    }

    pub(crate) fn record_remote_success(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_remote_success =
            u64::try_from(doggy_dns_core::config::time::unix_now_secs()).ok();
    }

    pub(crate) fn set_loaded_from(&self, loaded_from: &str) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .loaded_from = loaded_from.to_string();
    }

    pub(crate) fn set_override(&self, field: &str, active: bool) -> u64 {
        let mut status = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.overrides.retain(|name| name != field);
        if active {
            status.overrides.push(field.to_string());
            status.overrides.sort();
        }
        status.generation += 1;
        status.generation
    }
}

pub(crate) struct ReloadRequest {
    pub(crate) dry_run: bool,
    pub(crate) expected_generation: Option<u64>,
    pub(crate) reply: oneshot::Sender<Result<ReloadOutcome, ReloadAdminError>>,
}

pub(crate) struct ReloadAdminHandle {
    state: Arc<ReloadState>,
    requests: mpsc::Sender<ReloadRequest>,
}

impl ReloadAdminHandle {
    pub(crate) fn new(state: Arc<ReloadState>, requests: mpsc::Sender<ReloadRequest>) -> Self {
        Self { state, requests }
    }
}

#[async_trait]
impl ReloadAdmin for ReloadAdminHandle {
    async fn reload_config(
        &self,
        dry_run: bool,
        expected_generation: Option<u64>,
    ) -> Result<ReloadOutcome, ReloadAdminError> {
        let (reply, response) = oneshot::channel();
        self.requests
            .send(ReloadRequest {
                dry_run,
                expected_generation,
                reply,
            })
            .await
            .map_err(|_| ReloadAdminError::Internal("reload loop is not running".to_string()))?;
        response
            .await
            .map_err(|_| ReloadAdminError::Internal("reload request was cancelled".to_string()))?
    }

    fn reload_status(&self) -> ReloadStatus {
        self.state.snapshot()
    }
}
