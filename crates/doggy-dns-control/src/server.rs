use std::sync::Arc;

use rmcp::{
    ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ErrorData, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use serde::Serialize;

use crate::ConfigSnapshot;
use crate::PluginSnapshot;
use crate::cache_control::{
    CacheAdminError, CacheFlushOutcome, DEFAULT_FLUSH_RECORD_TYPES, RefreshedName,
};
use crate::explain_control::{ExplainAdminError, ExplainRequest};
use crate::live::LiveState;
use crate::reload_control::{ReloadAdminError, ReloadOutcome, ReloadStatus};
use crate::state::McpState;

#[derive(Clone)]
pub struct DoggyMcpServer {
    state: Arc<McpState>,
    live: Arc<LiveState>,
}

/// `get_status` body.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse<'a> {
    instance_id: &'a str,
    host: &'a str,
    version: &'a str,
    pid: u32,
    uptime_seconds: u64,
    started_at: String,
    listen_addr: &'a str,
    protocols: &'a [String],
    status: &'static str,
}

/// `list_plugins` body.
#[derive(Serialize)]
struct PluginsResponse<'a> {
    plugins: &'a [PluginSnapshot],
}

/// `get_config` body for a successfully captured config.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigResponse<'a> {
    format: &'static str,
    content: &'a str,
    redacted_keys: &'a [String],
    overrides: Vec<String>,
}

/// `flush_cache` body: the cache admin's outcome with the XDP counter nested,
/// so an absent count reads as `null` next to the resolver layers it qualifies.
#[derive(Serialize)]
struct FlushCacheResponse<'a> {
    strategy: FlushStrategy,
    record_types: &'a [String],
    /// The view a refresh resolved through; absent for `clear` and `all`.
    #[serde(skip_serializing_if = "Option::is_none")]
    view: Option<&'a str>,
    xdp: Option<XdpPurge>,
    resolvers: &'a [String],
    refreshed: &'a [RefreshedName],
}

/// The XDP layer's share of a flush: how many entries it deleted.
#[derive(Serialize)]
struct XdpPurge {
    entries_removed: u64,
}

impl<'a> FlushCacheResponse<'a> {
    fn from_outcome(outcome: &'a CacheFlushOutcome) -> Self {
        Self {
            strategy: outcome.strategy,
            record_types: &outcome.record_types,
            view: outcome.view.as_deref(),
            xdp: outcome
                .xdp_entries_removed
                .map(|entries_removed| XdpPurge { entries_removed }),
            resolvers: &outcome.resolvers_flushed,
            refreshed: &outcome.refreshed,
        }
    }
}

/// `error` member of a failed tool result.
#[derive(Serialize)]
struct ErrorDetail<'a> {
    code: &'a str,
    message: &'a str,
}

/// Body returned when the config could not be captured.
#[derive(Serialize)]
struct ErrorBody<'a> {
    error: ErrorDetail<'a>,
}

// The `JsonSchema` derive's generated impl calls `unwrap`, which this
// workspace bans; the allow covers that impl and nothing hand-written.
mod args {
    #![allow(clippy::disallowed_methods)]

    use rmcp::schemars;

    /// Arguments of `set_log_level`; exactly one of `directives` and `reset` is required.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    pub struct LogLevelArgs {
        /// EnvFilter-style directives applied to every enabled log output, e.g.
        /// `"doggy_dns_nacos=debug,hickory_proto=info"`. Directives naming an
        /// `opentelemetry*` target are rejected.
        pub directives: Option<String>,
        /// Restore the directives each output started with.
        #[serde(default)]
        pub reset: bool,
    }

    /// Arguments of `flush_cache`; exactly one of `names` and `all` is required.
    ///
    /// `deny_unknown_fields` makes a typo'd top-level key (`veiw`) an error
    /// rather than a refresh that silently resolves the wrong view.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct FlushCacheArgs {
        /// Names to purge; mutually exclusive with `all`.
        pub names: Option<Vec<String>>,
        /// Purge every entry in every cache layer.
        #[serde(default)]
        pub all: bool,
        /// Record types to touch; defaults to A, AAAA.
        pub record_types: Option<Vec<String>>,
        /// `clear` (default) drops entries; `refresh` re-resolves them.
        #[serde(default)]
        pub strategy: FlushStrategy,
        /// Only valid with `strategy = refresh`: which view to resolve.
        /// `default` (the reserved view) is accepted; an unknown name is
        /// rejected.
        pub view: Option<String>,
    }

    /// Refresh resolves each pair through the server. SQL retains the old
    /// entry until a successful lookup replaces it in the selected view.
    #[derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        Default,
        serde::Serialize,
        serde::Deserialize,
        schemars::JsonSchema,
    )]
    #[serde(rename_all = "snake_case")]
    pub enum FlushStrategy {
        #[default]
        Clear,
        Refresh,
    }

    /// Arguments of `set_acl`; exactly one of `policy` and `reset` is required.
    ///
    /// `deny_unknown_fields` makes a typo'd top-level key (`polciy`) an error
    /// rather than a call that silently replaces nothing.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct SetAclArgs {
        /// Full replacement policy; mutually exclusive with `reset`.
        pub policy: Option<crate::acl_control::AclPolicy>,
        /// Restore the policy the process started with.
        #[serde(default)]
        pub reset: bool,
    }

    /// Arguments of `set_rrl`; exactly one of `policy` and `reset` is required.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct SetRrlArgs {
        /// Full replacement policy; mutually exclusive with `reset`.
        pub policy: Option<crate::rrl_control::RrlPolicy>,
        /// Restore the policy the process started with.
        #[serde(default)]
        pub reset: bool,
    }

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct ReloadConfigArgs {
        /// Validate and describe the candidate without building plugins,
        /// touching kernel maps or writing the last-known-good file.
        #[serde(default)]
        pub dry_run: bool,
        /// Fail before acting when the running generation differs.
        pub expected_generation: Option<u64>,
    }

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct ExplainQueryArgs {
        /// Query name, normalized to a canonical FQDN.
        pub name: String,
        /// Record type such as `A`, `AAAA` or `TXT`.
        #[serde(rename = "type")]
        pub record_type: String,
        /// Simulated client address used for view and ACL selection.
        pub client_ip: String,
        /// Perform a real admin resolution and populate `resolution`.
        #[serde(default)]
        pub resolve: bool,
    }
}

pub use args::{
    ExplainQueryArgs, FlushCacheArgs, FlushStrategy, LogLevelArgs, ReloadConfigArgs, SetAclArgs,
    SetRrlArgs,
};

impl DoggyMcpServer {
    pub fn new(state: Arc<McpState>, live: Arc<LiveState>) -> Self {
        Self { state, live }
    }

    pub fn tool_declarations(&self) -> Vec<rmcp::model::Tool> {
        Self::tool_router().list_all()
    }
}

#[tool_router]
impl DoggyMcpServer {
    #[tool(
        name = "get_status",
        description = "Return this doggy-dns instance's identity, version, uptime and enabled protocols.",
        annotations(
            title = "Get DNS instance status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn get_status(&self) -> Result<CallToolResult, ErrorData> {
        let now = chrono::Utc::now();
        let uptime = (now - self.state.started_at).num_seconds().max(0) as u64;
        let body = StatusResponse {
            instance_id: &self.state.instance_id,
            host: &self.state.host,
            version: &self.state.version,
            pid: self.state.pid,
            uptime_seconds: uptime,
            started_at: self.state.started_at.to_rfc3339(),
            listen_addr: &self.state.listen_addr,
            protocols: &self.state.protocols,
            status: "running",
        };
        json_text(&body)
    }

    #[tool(
        name = "list_plugins",
        description = "List all configured DNS authority plugins in evaluation order.",
        annotations(
            title = "List DNS plugins",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn list_plugins(&self) -> Result<CallToolResult, ErrorData> {
        let body = PluginsResponse {
            plugins: &(self.state.current)().plugins,
        };
        json_text(&body)
    }

    #[tool(
        name = "get_config",
        description = "Return the doggy-dns TOML configuration file with sensitive values redacted.",
        annotations(
            title = "Get redacted configuration",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn get_config(&self) -> Result<CallToolResult, ErrorData> {
        let overrides = self.state.reload_control.reload_status().overrides;
        match &(self.state.current)().config {
            ConfigSnapshot::Redacted {
                content,
                redacted_keys,
            } => json_text(&ConfigResponse {
                format: "toml",
                content,
                redacted_keys,
                overrides,
            }),
            ConfigSnapshot::Error { code, message } => json_text(&ErrorBody {
                error: ErrorDetail { code, message },
            }),
        }
    }

    #[tool(
        name = "reload_config",
        description = "Read and apply the current configuration source, or dry-run validation and the field plan without changing running state.",
        annotations(
            title = "Reload configuration",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn reload_config(
        &self,
        Parameters(args): Parameters<ReloadConfigArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let outcome: ReloadOutcome = self
            .state
            .reload_control
            .reload_config(args.dry_run, args.expected_generation)
            .await
            .map_err(reload_error)?;
        json_text(&outcome)
    }

    #[tool(
        name = "get_reload_status",
        description = "Return configuration source, generation, last result, overrides and persistence/kernel status.",
        annotations(
            title = "Get reload status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn get_reload_status(&self) -> Result<CallToolResult, ErrorData> {
        let status: ReloadStatus = self.state.reload_control.reload_status();
        json_text(&status)
    }

    #[tool(
        name = "get_runtime_status",
        description = "Return live runtime signals (per-zone subscription counts, fast-path state), the current log filter directives and the effective ACL policy, sampled at call time.",
        annotations(
            title = "Get live runtime signals",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn get_runtime_status(&self) -> Result<CallToolResult, ErrorData> {
        let logs = self.state.log_control.current();
        let acl = self.state.acl_control.current();
        let rrl = self.state.rrl_control.current();
        json_text(&self.live.snapshot_with_controls(logs, acl, rrl))
    }

    #[tool(
        name = "set_log_level",
        description = "Replace or restore the process's log filters at runtime; a change applies to stdout and OTLP logs until reset or the next call.",
        annotations(
            title = "Set runtime log level",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn set_log_level(
        &self,
        Parameters(args): Parameters<LogLevelArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = match (args.directives, args.reset) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `directives` or `reset`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params(
                    "pass `directives` or `reset`; read the current filters with `get_runtime_status`",
                    None,
                ));
            }
            (Some(directives), false) => {
                let current = self.state.log_control.current();
                if current.stdout.is_none() && current.otlp.is_none() {
                    return Err(ErrorData::internal_error(
                        "no log output is enabled; check the observability.logs settings",
                        None,
                    ));
                }
                let control = Arc::clone(&self.state.log_control);
                // The override takes the reload mutation writer; a commit can
                // hold it while awaiting a kernel task, so never block the
                // management runtime here.
                tokio::task::spawn_blocking(move || control.set(&directives))
                    .await
                    .map_err(|error| {
                        ErrorData::internal_error(format!("log level task failed: {error}"), None)
                    })?
                    .map_err(|message| ErrorData::invalid_params(message, None))?
            }
            (None, true) => {
                let current = self.state.log_control.current();
                if current.stdout.is_none() && current.otlp.is_none() {
                    return Err(ErrorData::internal_error(
                        "no log output is enabled; check the observability.logs settings",
                        None,
                    ));
                }
                let control = Arc::clone(&self.state.log_control);
                tokio::task::spawn_blocking(move || control.reset())
                    .await
                    .map_err(|error| {
                        ErrorData::internal_error(format!("log level task failed: {error}"), None)
                    })?
                    .map_err(|message| ErrorData::internal_error(message, None))?
            }
        };

        if state.stdout.is_none() && state.otlp.is_none() {
            return Err(ErrorData::internal_error(
                "no log output is enabled; check the observability.logs settings",
                None,
            ));
        }
        json_text(&state)
    }

    #[tool(
        name = "set_acl",
        description = "Replace or restore the DNS access-control policy at runtime; a change applies until reset or the next call and does not modify the configuration file.",
        annotations(
            title = "Set DNS access control",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn set_acl(
        &self,
        Parameters(args): Parameters<SetAclArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = match (args.policy, args.reset) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `policy` or `reset`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params(
                    "pass `policy` or `reset`; read the current policy with `get_runtime_status`",
                    None,
                ));
            }
            (Some(policy), false) => {
                let control = Arc::clone(&self.state.acl_control);
                run_policy_task("ACL", move || control.set(policy)).await?
            }
            (None, true) => {
                let control = Arc::clone(&self.state.acl_control);
                run_policy_task("ACL", move || control.reset()).await?
            }
        };
        json_text(&state)
    }

    #[tool(
        name = "set_rrl",
        description = "Replace or restore the Response Rate Limiting policy at runtime; a change applies until reset or the next call and does not modify the configuration file.",
        annotations(
            title = "Set response rate limiting",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn set_rrl(
        &self,
        Parameters(args): Parameters<SetRrlArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = match (args.policy, args.reset) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `policy` or `reset`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params(
                    "pass `policy` or `reset`; read the current policy with `get_runtime_status`",
                    None,
                ));
            }
            (Some(policy), false) => {
                let control = Arc::clone(&self.state.rrl_control);
                run_policy_task("RRL", move || control.set(policy)).await?
            }
            (None, true) => {
                let control = Arc::clone(&self.state.rrl_control);
                run_policy_task("RRL", move || control.reset()).await?
            }
        };
        json_text(&state)
    }

    #[tool(
        name = "flush_cache",
        description = "Clear lazy SQL, native, forward and XDP entries across views for selected names and record_types. Clear all to include recursive caches. Refresh requires names and resolves one view (default if omitted), bypassing ACL and RRL. It clears native and forward entries first, replaces lazy SQL data on success and writes cacheable plain XDP replies.",
        annotations(
            title = "Flush DNS caches",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn flush_cache(
        &self,
        Parameters(args): Parameters<FlushCacheArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        // `view` only means something to a refresh of explicit names: with
        // `all` there is nothing to resolve, and `clear` touches no view.
        crate::cache_control::validate_flush_view(args.strategy, args.view.as_deref(), args.all)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let outcome = match (args.names, args.all) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `names` or `all`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params("pass `names` or `all`", None));
            }
            (None, true) => {
                if args.strategy == FlushStrategy::Refresh {
                    return Err(ErrorData::invalid_params(
                        "`strategy = refresh` requires `names`",
                        None,
                    ));
                }
                if args.record_types.is_some() {
                    return Err(ErrorData::invalid_params(
                        "`record_types` cannot be combined with `all`",
                        None,
                    ));
                }
                (self.state.current)().cache_control.flush_all().await
            }
            (Some(names), false) => {
                if names.is_empty() {
                    return Err(ErrorData::invalid_params("`names` must not be empty", None));
                }
                let record_types = args.record_types.unwrap_or_else(|| {
                    DEFAULT_FLUSH_RECORD_TYPES
                        .iter()
                        .map(|t| t.to_string())
                        .collect()
                });
                if record_types.is_empty() {
                    return Err(ErrorData::invalid_params(
                        "`record_types` must not be empty",
                        None,
                    ));
                }
                (self.state.current)()
                    .cache_control
                    .flush_names(&names, &record_types, args.strategy, args.view.as_deref())
                    .await
            }
        };
        let outcome = outcome.map_err(|error| match error {
            CacheAdminError::Invalid(message) => ErrorData::invalid_params(message, None),
            CacheAdminError::Internal(message) => ErrorData::internal_error(message, None),
        })?;
        json_text(&FlushCacheResponse::from_outcome(&outcome))
    }

    #[tool(
        name = "explain_query",
        description = "Explain how a hypothetical DNS query is handled: view, ACL, first matching plugin/zone and SQL cache detail. Read-only by default; resolve=true performs a real admin resolution and may write caches.",
        annotations(
            title = "Explain DNS query handling",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn explain_query(
        &self,
        Parameters(args): Parameters<ExplainQueryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = ExplainRequest {
            name: args.name,
            record_type: args.record_type,
            client_ip: args.client_ip,
            resolve: args.resolve,
        };
        let outcome = (self.state.current)()
            .explain_control
            .explain(request)
            .await
            .map_err(|error| match error {
                ExplainAdminError::Invalid(message) => ErrorData::invalid_params(message, None),
                ExplainAdminError::Internal(message) => ErrorData::internal_error(message, None),
            })?;
        json_text(&outcome)
    }
}

fn json_text<T: Serialize>(body: &T) -> Result<CallToolResult, ErrorData> {
    let json = serde_json::to_string(body).expect("tool response is serializable");
    Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
}

/// A caller-supplied policy is `invalid_params`; the server refusing for its
/// own reasons is `internal_error`. ACL and RRL share the error shape.
fn reload_error(error: ReloadAdminError) -> ErrorData {
    match error {
        ReloadAdminError::Invalid(message) | ReloadAdminError::Conflict(message) => {
            ErrorData::invalid_params(message, None)
        }
        ReloadAdminError::Internal(message) => ErrorData::internal_error(message, None),
    }
}

fn admin_error(error: crate::admin::AdminError) -> ErrorData {
    match error {
        crate::admin::AdminError::Invalid(message) => ErrorData::invalid_params(message, None),
        crate::admin::AdminError::Internal(message) => ErrorData::internal_error(message, None),
    }
}

/// Policy replacement touches kernel maps and can block, so run it off the
/// async worker and map both join failures and policy errors.
async fn run_policy_task<T, F>(label: &'static str, task: F) -> Result<T, ErrorData>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, crate::admin::AdminError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| {
            ErrorData::internal_error(format!("{label} policy task failed: {error}"), None)
        })?
        .map_err(admin_error)
}

#[tool_handler(name = "doggy-dns-control", version = "0.1.0")]
impl ServerHandler for DoggyMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                "doggy-dns-control",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions("Introspection and runtime controls of a doggy-dns instance.")
    }
}
