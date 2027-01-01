//! One publication point for DNS requests and the query-facing MCP tools.

mod coordinator;
mod plan;
mod report;
#[cfg(test)]
mod tests;

pub(crate) use coordinator::{Coordinator, Factory, ReloadError, Runtime};

use std::time::Duration;

/// Local bootstrap read budget.
pub(crate) const CONFIG_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Candidate construction budget: covers a metadata round (30 s) plus one
/// snapshot build (300 s) with overhead.
pub(crate) const PREPARE_TIMEOUT: Duration = Duration::from_secs(330);
/// One kernel bypass or map publication call.
pub(crate) const KERNEL_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
/// Total budget for one reload attempt, including remote retry rounds.
pub(crate) const RELOAD_BUDGET: Duration = Duration::from_secs(365);
/// Upper bound on one MCP `reload_config` call, above the reload budget so
/// the driver reports a bounded failure before the caller times out.
pub(crate) const MCP_RELOAD_TIMEOUT: Duration = Duration::from_secs(375);

/// Per-attempt deadline shared by every reload phase and retry round.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(tokio::time::Instant);

impl Deadline {
    pub(crate) fn new() -> Self {
        Self(tokio::time::Instant::now() + RELOAD_BUDGET)
    }

    #[cfg(test)]
    pub(crate) fn with_budget(budget: Duration) -> Self {
        Self(tokio::time::Instant::now() + budget)
    }

    pub(crate) fn remaining(&self, stage: &'static str) -> Result<Duration, ReloadError> {
        let now = tokio::time::Instant::now();
        if now >= self.0 {
            return Err(ReloadError::failed(anyhow::anyhow!(
                "reload deadline exceeded during {stage}"
            )));
        }
        Ok(self.0.saturating_duration_since(now))
    }

    pub(crate) fn bounded(
        &self,
        stage: &'static str,
        cap: Duration,
    ) -> Result<Duration, ReloadError> {
        Ok(self.remaining(stage)?.min(cap))
    }

    #[cfg(feature = "nacos")]
    pub(crate) fn check(&self, stage: &'static str) -> Result<(), ReloadError> {
        self.remaining(stage).map(|_| ())
    }
}
