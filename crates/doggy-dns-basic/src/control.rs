use serde::Deserialize;

/// Node-side service control plane: one HTTP listener exposing the MCP
/// introspection protocol and plain health endpoints for probes.
/// The centralized admin UI lives in the separate doggy-dns-console project,
/// which consumes these endpoints.
#[derive(Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ControlConfig {
    pub enabled: bool,
    pub listen_addr: String,
    pub port: u16,
    /// Bearer token guarding the `/mcp` endpoint only; health endpoints
    /// never require it.
    pub token: Option<String>,
    /// `Host` header values `/mcp` accepts, for DNS-rebinding protection.
    /// Defaults to the loopback names; an explicit empty list disables the
    /// check (any `Host` is accepted).
    pub allowed_hosts: Vec<String>,
    /// Which endpoints the listener serves. Allowed values: `mcp`,
    /// `healthz`, `readyz`. Validated only when the plane is enabled.
    pub endpoints: Vec<String>,
}

impl std::fmt::Debug for ControlConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlConfig")
            .field("enabled", &self.enabled)
            .field("listen_addr", &self.listen_addr)
            .field("port", &self.port)
            .field("token", &self.token.as_deref().map(|_| "***"))
            .field("allowed_hosts", &self.allowed_hosts)
            .field("endpoints", &self.endpoints)
            .finish()
    }
}

/// The endpoint names a control plane listener may expose.
pub const CONTROL_ENDPOINTS: [&str; 3] = ["mcp", "healthz", "readyz"];

/// The `Host` names `/mcp` accepts when the operator does not say otherwise.
/// A control port bound to loopback is reachable by every local process and by
/// any page the local browser renders, so the default has to be the narrow
/// set rather than "any name".
pub const DEFAULT_ALLOWED_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: "127.0.0.1".to_string(),
            port: 19090,
            token: None,
            allowed_hosts: DEFAULT_ALLOWED_HOSTS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            endpoints: CONTROL_ENDPOINTS.iter().map(|s| s.to_string()).collect(),
        }
    }
}
