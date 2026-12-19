//! Configuration reload status and trigger contract behind `reload_config`
//! and `get_reload_status`.

use async_trait::async_trait;
use doggy_dns_basic::Source;
use serde::{Deserialize, Serialize};

/// Point-in-time reload state for this process.
/// Where the running configuration came from for reload reporting.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoadedFrom {
    #[default]
    File,
    Nacos,
    Lkg,
}

impl LoadedFrom {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Nacos => "nacos",
            Self::Lkg => "lkg",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReloadStatus {
    pub source: Source,
    pub loaded_from: LoadedFrom,
    pub generation: u64,
    pub last_result: Option<String>,
    pub last_remote_success: Option<u64>,
    pub last_applied: Option<u64>,
    pub in_progress: bool,
    pub persisted: bool,
    pub kernel_pending: bool,
    pub overrides: Vec<String>,
    pub last_error: Option<String>,
}

/// One planned resource or field change, produced by a dry run.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlannedChange {
    pub plugin: String,
    pub kind: String,
    pub action: String,
    pub fields: Vec<String>,
    pub cache: String,
}

/// Result of `reload_config`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReloadOutcome {
    pub result: String,
    pub dry_run: bool,
    pub generation: u64,
    pub changes: Vec<PlannedChange>,
    pub restart_required: Vec<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadAdminError {
    Invalid(String),
    Conflict(String),
    Internal(String),
}

#[async_trait]
pub trait ReloadAdmin: Send + Sync {
    async fn reload_config(
        &self,
        dry_run: bool,
        expected_generation: Option<u64>,
    ) -> Result<ReloadOutcome, ReloadAdminError>;
    fn reload_status(&self) -> ReloadStatus;
}

/// Adapter used when a control plane has no reload wiring.
pub struct UnsupportedReload;

#[async_trait]
impl ReloadAdmin for UnsupportedReload {
    async fn reload_config(
        &self,
        _dry_run: bool,
        _expected_generation: Option<u64>,
    ) -> Result<ReloadOutcome, ReloadAdminError> {
        Err(ReloadAdminError::Internal(
            "reload control is not wired".to_string(),
        ))
    }

    fn reload_status(&self) -> ReloadStatus {
        ReloadStatus::default()
    }
}
