use crate::builtin::resolver_support;
use anyhow::{Context, Result};
use hickory_proto::op::{Message, Query, ResponseCode};
use hickory_proto::rr::{LowerName, Name, RecordType, TSigResponseContext};
use hickory_resolver::TtlConfig;
use hickory_resolver::config::ResolverOpts;
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::recursor::{Recursor, RecursorError, RecursorOptions};
use hickory_server::net::NoRecords;
use hickory_server::server::{Request, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, ZoneHandler, ZoneType,
};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;

pub mod executor;
pub mod prime;
pub mod roots;

pub use executor::{RecursionExecutor, RecursionPool};
pub use prime::PrimeState;

/// Negatives are clamped to `max_ttl` as well: `TtlConfig` defaults
/// `negative_max_ttl` to one day, so without the explicit value a negative
/// answer would outlive the configured ceiling.
pub fn recursor_options(
    cache_size: u64,
    min_ttl: Duration,
    max_ttl: Duration,
    case_randomization: bool,
) -> RecursorOptions {
    // `TtlConfig`/`TtlBounds` fields are private; `from_opts` is the public
    // constructor.
    let mut opts = ResolverOpts::default();
    opts.positive_min_ttl = Some(min_ttl);
    opts.positive_max_ttl = Some(max_ttl);
    opts.negative_max_ttl = Some(max_ttl);
    let cache_policy = TtlConfig::from_opts(&opts);
    RecursorOptions {
        response_cache_size: cache_size,
        cache_policy,
        case_randomization,
        ..Default::default()
    }
}

/// Upper bound on one recursive lookup. A hung recursion holds a lookup permit
/// for at most this long, so a stalled delegation cannot exhaust concurrency.
pub const RECURSIVE_LOOKUP_DEADLINE: Duration = Duration::from_secs(20);

/// One configured `kind = "recursive"` plugin, minus the chain plumbing. Where
/// it runs is supplied separately, as a [`RecursionExecutor`].
pub struct RecursiveConfig {
    /// The `recursive[<i>]` label, used in logs and live signals.
    pub label: String,
    pub roots_path: PathBuf,
    pub cache_size: u64,
    pub min_ttl: Duration,
    pub max_ttl: Duration,
    pub case_randomization: bool,
    pub max_inflight: usize,
}

pub struct RecursiveAuthority {
    label: String,
    /// `arc-swap` implements its ref-count trait only for sized targets, so the
    /// swapped value is itself an `Arc`: a lookup clones the inner handle into
    /// its spawned task while `clear_all` swaps a fresh one in.
    current: arc_swap::ArcSwap<Arc<dyn RecursiveLookup>>,
    /// Captures the parsed roots and options for a whole-cache rebuild; the
    /// struct keeps no second copy that could drift.
    rebuild: Arc<dyn Fn() -> Result<Arc<dyn RecursiveLookup>, RecursorError> + Send + Sync>,
    executor: RecursionExecutor,
    gate: Arc<tokio::sync::Semaphore>,
    prime: Arc<PrimeState>,
    deadline: Duration,
    max_ttl: Duration,
    origin: LowerName,
}

impl RecursiveAuthority {
    pub fn new(config: RecursiveConfig, executor: RecursionExecutor) -> Result<Self> {
        let roots = roots::parse_roots(&config.roots_path)?;
        let options = recursor_options(
            config.cache_size,
            config.min_ttl,
            config.max_ttl,
            config.case_randomization,
        );
        let factory = {
            let roots = roots.clone();
            let options = options.clone();
            move || build_recursor(&roots, &options)
        };
        let current = factory().context("building the recursor")?;
        Ok(Self {
            label: config.label,
            current: arc_swap::ArcSwap::from(Arc::new(current)),
            rebuild: Arc::new(factory),
            executor,
            gate: Arc::new(tokio::sync::Semaphore::new(config.max_inflight)),
            prime: Arc::new(PrimeState::default()),
            deadline: RECURSIVE_LOOKUP_DEADLINE,
            max_ttl: config.max_ttl,
            origin: LowerName::from(Name::root()),
        })
    }
}

/// `RecursorDnsHandle::new` asserts on an empty root list, so this is only
/// reached after `parse_roots` has rejected an empty file.
fn build_recursor(
    roots: &[IpAddr],
    options: &RecursorOptions,
) -> Result<Arc<dyn RecursiveLookup>, RecursorError> {
    let recursor = Recursor::with_options(roots, options.clone(), TokioRuntimeProvider::default())?;
    Ok(Arc::new(recursor))
}

/// The one operation the authority needs from a recursor.
///
/// hickory's `Recursor` is a concrete type, so a trait keeps a scripted lookup
/// able to drive the chain in tests and leaves the swap/rebuild seam in one
/// place. The timestamp is the workspace's `tokio::time::Instant`; only the
/// hickory call converts it to the `std` type its signature demands.
#[async_trait::async_trait]
pub trait RecursiveLookup: Send + Sync {
    async fn resolve(
        &self,
        query: Query,
        now: tokio::time::Instant,
    ) -> Result<Message, RecursorError>;
}

#[async_trait::async_trait]
impl RecursiveLookup for Recursor<TokioRuntimeProvider> {
    async fn resolve(
        &self,
        query: Query,
        now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        Recursor::resolve(self, query, now.into_std(), false).await
    }
}

impl RecursiveAuthority {
    /// Test/utility seam: the recursor and its rebuild are supplied, so a
    /// scripted lookup can drive the chain without a network.
    pub fn from_parts(
        current: Arc<dyn RecursiveLookup>,
        rebuild: Arc<dyn Fn() -> Result<Arc<dyn RecursiveLookup>, RecursorError> + Send + Sync>,
        executor: RecursionExecutor,
        max_inflight: usize,
        max_ttl: Duration,
        deadline: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            label: String::from("recursive"),
            current: arc_swap::ArcSwap::from(Arc::new(current)),
            rebuild,
            executor,
            gate: Arc::new(tokio::sync::Semaphore::new(max_inflight)),
            prime: Arc::new(PrimeState::default()),
            deadline,
            max_ttl,
            origin: LowerName::from(Name::root()),
        })
    }

    pub fn prime_state(&self) -> &Arc<PrimeState> {
        &self.prime
    }

    /// The dedicated pool's handle and worker count, or `None` on the shared
    /// DNS runtime.
    pub fn dedicated(&self) -> Option<(&tokio::runtime::Handle, usize)> {
        match &self.executor {
            RecursionExecutor::Dedicated(pool) => Some((pool.handle(), pool.worker_threads())),
            RecursionExecutor::Shared(_) => None,
        }
    }

    fn error_code(&self, error: &RecursorError) -> ResponseCode {
        match error {
            RecursorError::Negative(data) => {
                if data.is_nx_domain() {
                    ResponseCode::NXDomain
                } else {
                    ResponseCode::NoError
                }
            }
            RecursorError::Net(error) => resolver_support::classify_error(error).0,
            _ => ResponseCode::ServFail,
        }
    }

    fn lookup_error_from(&self, error: RecursorError) -> LookupError {
        match error {
            RecursorError::Negative(data) => {
                let mut no_records = NoRecords::from(data);
                if no_records.soa.is_some() {
                    resolver_support::clamp_negative_soa(&mut no_records, self.max_ttl);
                }
                resolver_support::no_records_error(no_records).1
            }
            RecursorError::Net(error) => {
                let (_, lookup_error) = resolver_support::classify_error(&error);
                resolver_support::carry_negative_soa(error, lookup_error, self.max_ttl)
            }
            _ => LookupError::ResponseCode(ResponseCode::ServFail),
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for RecursiveAuthority {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
    }

    fn metrics_label(&self) -> &'static str {
        "recursive"
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn origin(&self) -> &LowerName {
        &self.origin
    }

    async fn lookup(
        &self,
        name: &LowerName,
        rtype: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        let span = tracing::info_span!(
            "dns.recursive",
            otel.kind = "client",
            "dns.question.name" = %name,
            "dns.question.type" = tracing::field::display(rtype),
            "dns.answers.count" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        // Keep the permit until the child actually exits, even on cancellation.
        let Some(permit) = self.gate.clone().try_acquire_owned().ok() else {
            span.record("otel.status_code", "ERROR");
            return LookupControlFlow::Continue(Err(LookupError::ResponseCode(
                ResponseCode::ServFail,
            )));
        };
        let recursor = (*self.current.load()).clone();
        let query = Query::query(crate::builtin::wire_query_name(name), rtype);
        let now = tokio::time::Instant::now();
        let deadline = now + self.deadline;
        let mut joined = self.executor.spawn(async move {
            let _permit = permit;
            recursor.resolve(query, now).await
        });
        struct Cancel(tokio::task::AbortHandle);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _cancel = Cancel(joined.abort_handle());
        match tokio::time::timeout_at(deadline, &mut joined)
            .instrument(span.clone())
            .await
        {
            Err(_) => {
                // Cancel on return. The child owns its permit until cleanup
                // finishes, but cleanup must not extend the caller's deadline.
                span.record("otel.status_code", "ERROR");
                tracing::warn!(query = %name, qtype = ?rtype, "recursion deadline exceeded");
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
            Ok(Err(error)) => {
                span.record("otel.status_code", "ERROR");
                tracing::warn!(query = %name, error = %error, "recursion task failed");
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
            Ok(Ok(Err(error))) => {
                let code = self.error_code(&error);
                let negative = resolver_support::is_negative(code);
                span.record("otel.status_code", if negative { "OK" } else { "ERROR" });
                if negative {
                    tracing::debug!(query = %name, qtype = ?rtype, response_code = ?code, detail = %error, "recursive negative answer");
                } else if code == ResponseCode::ServFail {
                    tracing::warn!(query = %name, qtype = ?rtype, error = %error, "recursive lookup failed");
                } else {
                    tracing::warn!(query = %name, qtype = ?rtype, response_code = ?code, "recursive upstream error");
                }
                let lookup_error = self.lookup_error_from(error);
                resolver_support::resolver_flow(code, lookup_error)
            }
            Ok(Ok(Ok(message))) => {
                let answers = message.answers.len();
                span.record("dns.answers.count", tracing::field::display(answers));
                span.record("otel.status_code", "OK");
                if answers == 0 {
                    tracing::debug!(query = %name, qtype = ?rtype, "recursive returned an empty answer");
                    LookupControlFlow::Break(Err(LookupError::NameExists))
                } else {
                    LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
                }
            }
        }
    }

    async fn search(
        &self,
        request: &Request,
        lookup_options: LookupOptions,
    ) -> (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>) {
        crate::zone_handler::search_via_lookup(self, request, lookup_options).await
    }

    async fn nsec_records(
        &self,
        _name: &LowerName,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }
}

impl crate::CachePurge for RecursiveAuthority {
    fn clear_all(&self) {
        match (*self.rebuild)() {
            Ok(next) => {
                self.current.store(Arc::new(next));
                self.prime.reset_for_new_generation();
            }
            Err(error) => {
                tracing::warn!(%error, "failed to rebuild the recursor; keeping the previous instance");
            }
        }
    }

    fn clear_name(&self, _name: &Name, _record_types: &[RecordType]) {}

    fn flushes_by_name(&self) -> bool {
        false
    }
}
