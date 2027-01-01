#![allow(dead_code)]
#![allow(clippy::disallowed_methods)]

//! Shared fixtures for the `doggy-dns-control` test targets.
//!
//! The three local copies this replaces differed only in the plugin list and the
//! raw config text, so those are arguments; the instance identity, the endpoint
//! list and the registered live signal are what every target reports.

use chrono::Utc;
use doggy_dns_control::cache_control::{
    AnswerRecord, CacheAdmin, CacheAdminError, CacheFlushOutcome, FlushStrategy, RefreshedName,
};
use doggy_dns_control::explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome, SqlOutcome,
    XdpOutcome,
};
use doggy_dns_control::live::LiveState;
use doggy_dns_control::state::McpState;
use doggy_dns_control::{
    AclAdmin, AclAdminError, AclPolicy, AclState, LogLevelAdmin, LogLevelAdminError, LogLevelState,
    PluginSnapshot, RrlAdmin, RrlAdminError, RrlPolicy, RrlState,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The running instance every control test reports.
pub fn test_state(plugins: Vec<PluginSnapshot>, config_text: &str) -> McpState {
    test_state_with_logs(plugins, config_text, FakeLogs::new("info"))
}

/// Like [`test_state`], with the log control the fixture reports.
pub fn test_state_with_logs(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    log_control: Arc<dyn LogLevelAdmin>,
) -> McpState {
    McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        log_control,
        FakeCaches::new(),
        FakeAcl::new(),
        FakeRrl::new(),
    )
}

/// Like [`test_state`], with the cache admin the fixture reports.
pub fn test_state_with_caches(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    cache_control: Arc<dyn CacheAdmin>,
) -> McpState {
    McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        FakeLogs::new("info"),
        cache_control,
        FakeAcl::new(),
        FakeRrl::new(),
    )
}

/// A log control with one recorded output, so the tools' wiring can be tested
/// without installing a subscriber.
pub struct FakeLogs {
    baseline: String,
    directives: Mutex<String>,
}

impl FakeLogs {
    pub fn new(directives: &str) -> Arc<Self> {
        Arc::new(Self {
            baseline: directives.to_string(),
            directives: Mutex::new(directives.to_string()),
        })
    }

    fn state(&self) -> LogLevelState {
        LogLevelState {
            stdout: Some(self.directives.lock().unwrap().clone()),
            otlp: None,
        }
    }
}

impl LogLevelAdmin for FakeLogs {
    fn current(&self) -> LogLevelState {
        self.state()
    }

    fn set(&self, directives: &str) -> Result<LogLevelState, LogLevelAdminError> {
        if directives == "bogus" {
            return Err(LogLevelAdminError::Invalid(
                "invalid filter directive".to_string(),
            ));
        }
        *self.directives.lock().unwrap() = directives.to_string();
        Ok(self.state())
    }

    fn reset(&self) -> Result<LogLevelState, LogLevelAdminError> {
        *self.directives.lock().unwrap() = self.baseline.clone();
        Ok(self.state())
    }
}

/// One recorded `flush_names` call.
#[derive(Clone, Debug)]
pub struct CacheCall {
    pub names: Vec<String>,
    pub record_types: Vec<String>,
    pub strategy: FlushStrategy,
    pub view: Option<String>,
}

/// A cache admin that records calls and reports a fixed per-layer outcome, so
/// the tools' wiring can be tested without an XDP map or a resolver.
pub struct FakeCaches {
    pub calls: Mutex<Vec<CacheCall>>,
    pub all_calls: Mutex<u32>,
}

impl FakeCaches {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            all_calls: Mutex::new(0),
        })
    }
}

#[async_trait::async_trait]
impl CacheAdmin for FakeCaches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        *self.all_calls.lock().unwrap() += 1;
        Ok(CacheFlushOutcome {
            strategy: FlushStrategy::Clear,
            record_types: Vec::new(),
            view: None,
            xdp_entries_removed: Some(0),
            resolvers_flushed: vec!["fake".to_string()],
            refreshed: Vec::new(),
        })
    }

    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
        view: Option<&str>,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        self.calls.lock().unwrap().push(CacheCall {
            names: names.to_vec(),
            record_types: record_types.to_vec(),
            strategy,
            view: view.map(str::to_string),
        });
        let refreshed = if strategy == FlushStrategy::Refresh {
            names
                .iter()
                .flat_map(|name| {
                    record_types.iter().map(move |rtype| RefreshedName {
                        name: name.clone(),
                        record_type: rtype.clone(),
                        status: "NOERROR".to_string(),
                        answers: 1,
                        records: vec![AnswerRecord {
                            name: name.clone(),
                            record_type: rtype.clone(),
                            ttl: 30,
                            data: "192.0.2.9".to_string(),
                        }],
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(CacheFlushOutcome {
            strategy,
            record_types: record_types.to_vec(),
            // Mirrors the real admin: a refresh reports the view it resolved
            // through (`default` when the call named none), clear reports none.
            view: (strategy == FlushStrategy::Refresh).then(|| {
                view.unwrap_or(doggy_dns_basic::DEFAULT_VIEW_NAME)
                    .to_string()
            }),
            // A refresh resolves through the handler instead of deleting
            // entries, so the contract reports no XDP count for it.
            xdp_entries_removed: (strategy == FlushStrategy::Clear).then_some(0),
            resolvers_flushed: vec!["fake".to_string()],
            refreshed,
        })
    }
}

/// Records `explain_query` requests and returns a canned nested SQL result.
pub struct FakeExplain {
    pub calls: Mutex<Vec<ExplainRequest>>,
}

impl FakeExplain {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl ExplainAdmin for FakeExplain {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        self.calls.lock().unwrap().push(request.clone());
        if request.name == "bad" {
            return Err(ExplainAdminError::Invalid("invalid name `bad`".into()));
        }
        Ok(ExplainOutcome {
            query: QueryOutcome {
                name: "api.example.com.".into(),
                record_type: request.record_type,
                client_ip: request.client_ip,
            },
            view: "internal".into(),
            acl: AclOutcome {
                decision: "allow",
                action: None,
            },
            xdp: XdpOutcome { enabled: true },
            route: Some(RouteOutcome {
                plugin: "sql[0]".into(),
                kind: "sql",
                matched_zone: Some("example.com.".into()),
                authoritative: Some(true),
                detail: RouteDetailOutcome::Sql {
                    sql: SqlOutcome {
                        mode: Some("lazy"),
                        cache: Some(CacheOutcome {
                            state: "hit",
                            remaining_ttl_secs: Some(25),
                        }),
                        soa_serial: Some(2026121801),
                        result: Some(ResultOutcome {
                            status: "NOERROR".into(),
                            aa: 1,
                            ra: 0,
                        }),
                    },
                },
            }),
            resolution: request.resolve.then(|| ResolutionOutcome {
                status: "NOERROR".into(),
                aa: 1,
                ra: 0,
                answered_by: Some("sql[0]".into()),
                answers: 1,
            }),
            reason: None,
        })
    }
}

/// The one forward plugin the fixtures list.
pub fn forward_plugins() -> Vec<PluginSnapshot> {
    vec![PluginSnapshot {
        name: "services".into(),
        order: 0,
        kind: "forward".into(),
        enabled: true,
        details: serde_json::json!({"upstream": ["8.8.8.8:53"]}),
    }]
}

/// One registered signal, so the ready-time report has something to show.
pub fn test_live() -> Arc<LiveState> {
    let mut live = LiveState::new();
    live.register("nacos[0]", || serde_json::json!({"subscribedServices": 3}));
    Arc::new(live)
}

/// An ACL admin whose policy starts at the compiled-in default and whose `set`
/// validates the CIDR lists the way the binary's adapter does, so the tool's
/// error mapping can be tested without a query path.
pub struct FakeAcl {
    baseline: AclPolicy,
    current: Mutex<AclPolicy>,
    denied: AtomicU64,
    dropped: AtomicU64,
}

impl FakeAcl {
    pub fn new() -> Arc<Self> {
        let policy = AclPolicy::default();
        Arc::new(Self {
            baseline: policy.clone(),
            current: Mutex::new(policy),
            denied: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        })
    }

    fn state(&self) -> AclState {
        AclState {
            policy: self.current.lock().unwrap().clone(),
            denied: self.denied.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

impl AclAdmin for FakeAcl {
    fn current(&self) -> AclState {
        self.state()
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError> {
        for value in policy.allow.iter().chain(policy.deny.iter()) {
            doggy_dns_basic::acl::Cidr::parse(value).map_err(AclAdminError::Invalid)?;
        }
        *self.current.lock().unwrap() = policy;
        Ok(self.state())
    }

    fn reset(&self) -> Result<AclState, AclAdminError> {
        *self.current.lock().unwrap() = self.baseline.clone();
        Ok(self.state())
    }
}

/// Like [`test_state`], with the ACL admin the fixture reports.
pub fn test_state_with_acl(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    acl_control: Arc<dyn AclAdmin>,
) -> McpState {
    McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        FakeLogs::new("info"),
        FakeCaches::new(),
        acl_control,
        FakeRrl::new(),
    )
}

/// Like [`test_state`], with the RRL admin the fixture reports.
pub fn test_state_with_rrl(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    rrl_control: Arc<dyn RrlAdmin>,
) -> McpState {
    McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        FakeLogs::new("info"),
        FakeCaches::new(),
        FakeAcl::new(),
        rrl_control,
    )
}

/// An RRL admin whose policy starts at the compiled-in default and whose `set`
/// validates as much as the binary adapter does, so the tool's error mapping
/// can be tested without a query path.
pub struct FakeRrl {
    baseline: RrlPolicy,
    current: Mutex<RrlPolicy>,
}

impl FakeRrl {
    pub fn new() -> Arc<Self> {
        let policy = RrlPolicy::default();
        Arc::new(Self {
            baseline: policy.clone(),
            current: Mutex::new(policy),
        })
    }

    fn state(&self) -> RrlState {
        RrlState {
            policy: self.current.lock().unwrap().clone(),
            candidates: 10,
            exempt: 0,
            over_limit: 0,
            dropped: 0,
            truncated: 0,
            logged: 0,
        }
    }
}

impl RrlAdmin for FakeRrl {
    fn current(&self) -> RrlState {
        self.state()
    }

    fn set(&self, policy: RrlPolicy) -> Result<RrlState, RrlAdminError> {
        if policy.ipv4_prefix_len > 32 {
            return Err(RrlAdminError::Invalid(
                "rrl.ipv4_prefix_len must be at most 32".to_string(),
            ));
        }
        if policy.ipv6_prefix_len > 128 {
            return Err(RrlAdminError::Invalid(
                "rrl.ipv6_prefix_len must be at most 128".to_string(),
            ));
        }
        if policy.window_secs == 0 {
            return Err(RrlAdminError::Invalid(
                "rrl.window_secs must be greater than 0".to_string(),
            ));
        }
        for value in &policy.exempt_clients {
            doggy_dns_basic::acl::Cidr::parse(value).map_err(RrlAdminError::Invalid)?;
        }
        *self.current.lock().unwrap() = policy;
        Ok(self.state())
    }

    fn reset(&self) -> Result<RrlState, RrlAdminError> {
        *self.current.lock().unwrap() = self.baseline.clone();
        Ok(self.state())
    }
}
