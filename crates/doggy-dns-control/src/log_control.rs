//! Runtime log-filter control, exposed through the MCP `set_log_level` tool.

use serde::Serialize;

/// The directives in force on each log output; `None` means that output is off.
/// Returned by `set_log_level` and nested under `logs` in `get_runtime_status`.
#[derive(Debug, Serialize)]
pub struct LogLevelState {
    pub stdout: Option<String>,
    pub otlp: Option<String>,
}

/// Why a log-control call failed: the caller's directives or the server
/// refusing for its own reasons.
pub use crate::admin::AdminError as LogLevelAdminError;

/// Live log-filter control, implemented by the binary over the observability
/// layer's subscriber handle.
pub trait LogLevelAdmin: Send + Sync {
    fn current(&self) -> LogLevelState;
    /// Replace the directives on every enabled output; nothing changes when
    /// the directives do not parse or name an `opentelemetry*` target.
    fn set(&self, directives: &str) -> Result<LogLevelState, LogLevelAdminError>;
    /// Restore each output to the directives it started with.
    fn reset(&self) -> Result<LogLevelState, LogLevelAdminError>;

    fn set_cancellable(
        &self,
        directives: &str,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        if !cancel.begin_apply() {
            return Err(LogLevelAdminError::Internal(
                "log level override was cancelled before it applied".to_string(),
            ));
        }
        self.set(directives)
    }

    fn reset_cancellable(
        &self,
        cancel: &crate::admin::OverrideCancel,
    ) -> Result<LogLevelState, LogLevelAdminError> {
        if !cancel.begin_apply() {
            return Err(LogLevelAdminError::Internal(
                "log level override was cancelled before it applied".to_string(),
            ));
        }
        self.reset()
    }
}
