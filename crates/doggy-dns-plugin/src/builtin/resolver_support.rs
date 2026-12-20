//! Response handling shared by the resolver-backed authorities (`native`,
//! `forward`, `recursive`): classifying a lookup failure, clamping a carried
//! negative SOA, and deciding whether a failure is final or provisional.

use crate::builtin::wire_query_name;
use anyhow::Result;
use async_trait::async_trait;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType, TSigResponseContext};
use hickory_resolver::Resolver;
use hickory_resolver::config::{ConnectionConfig, NameServerConfig, ResolveHosts, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::server::{Request, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, ZoneHandler, ZoneType,
};
use std::net::SocketAddr;
use std::time::Duration;
use tracing::Instrument;

/// Clamp the emitted SOA's TTL and RDATA MINIMUM to `max_ttl`, so a client
/// reading either field gets our ceiling, not the upstream zone's. A shorter
/// upstream TTL is kept: `max_ttl` is a cap, not the value to emit.
pub(crate) fn clamp_negative_soa(no_records: &mut NoRecords, max_ttl: Duration) {
    let cap = max_ttl.as_secs().min(u64::from(u32::MAX)) as u32;
    let ttl = no_records
        .negative_ttl
        .or_else(|| no_records.soa.as_ref().map(|soa| soa.ttl))
        .unwrap_or(cap)
        .min(cap);
    if let Some(soa) = no_records.soa.as_mut() {
        soa.ttl = ttl;
        soa.data.minimum = soa.data.minimum.min(ttl);
    }
    no_records.negative_ttl = Some(ttl);
}

/// Map a resolver failure to the DNS result it represents.
pub(crate) fn classify_error(error: &NetError) -> (ResponseCode, LookupError) {
    if error.is_nx_domain() {
        return (
            ResponseCode::NXDomain,
            LookupError::ResponseCode(ResponseCode::NXDomain),
        );
    }
    if error.is_no_records_found() {
        return (ResponseCode::NoError, LookupError::NameExists);
    }

    let code = match error {
        NetError::Dns(DnsError::ResponseCode(code)) => *code,
        _ => ResponseCode::ServFail,
    };
    (code, LookupError::ResponseCode(code))
}

/// `classify_error`'s lookup error, except that an SOA-bearing
/// `NoRecordsFound` carries its SOA clamped to `max_ttl`.
pub(crate) fn carry_negative_soa(
    error: NetError,
    lookup_error: LookupError,
    max_ttl: Duration,
) -> LookupError {
    match error {
        NetError::Dns(DnsError::NoRecordsFound(mut no_records)) if no_records.soa.is_some() => {
            clamp_negative_soa(&mut no_records, max_ttl);
            LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records)))
        }
        _ => lookup_error,
    }
}

/// The `(response code, lookup error)` for a negative carried as `NoRecords`.
#[cfg(feature = "recursor")]
pub(crate) fn no_records_error(no_records: NoRecords) -> (ResponseCode, LookupError) {
    (
        no_records.response_code,
        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))),
    )
}

/// Whether `code` is a negative verdict rather than a failure to answer.
pub(crate) fn is_negative(code: ResponseCode) -> bool {
    matches!(code, ResponseCode::NoError | ResponseCode::NXDomain)
}

/// A SERVFAIL is a failed backend, not a verdict: leave it provisional so a
/// later authority can still answer. Every other code is final.
pub(crate) fn resolver_flow(
    code: ResponseCode,
    error: LookupError,
) -> LookupControlFlow<AuthLookup> {
    if code == ResponseCode::ServFail {
        LookupControlFlow::Continue(Err(error))
    } else {
        LookupControlFlow::Break(Err(error))
    }
}

/// Human-readable log messages for one resolver flavor, kept at the call site
/// so the shared lookup path preserves each plugin's existing wording.
pub(crate) struct ResolverMessages {
    pub(crate) empty: &'static str,
    pub(crate) negative: &'static str,
    pub(crate) failure: &'static str,
}

/// Shared lookup flow for the hickory resolver-backed authorities. The caller
/// builds the span (it owns the flavor-specific fields) and decides whether a
/// carried negative SOA is clamped to `max_ttl`.
pub(crate) async fn resolve_lookup(
    resolver: &Resolver<TokioRuntimeProvider>,
    name: &LowerName,
    rtype: RecordType,
    span: tracing::Span,
    max_ttl: Option<Duration>,
    messages: ResolverMessages,
) -> LookupControlFlow<AuthLookup> {
    let query_name = wire_query_name(name);
    match resolver
        .lookup(query_name, rtype)
        .instrument(span.clone())
        .await
    {
        Ok(lookup) => {
            let answers = lookup.answers().len();
            span.record("dns.answers.count", answers);
            span.record("otel.status_code", "OK");
            if answers == 0 {
                tracing::debug!(query = %name, qtype = ?rtype, "{}", messages.empty);
                LookupControlFlow::Break(Err(LookupError::NameExists))
            } else {
                LookupControlFlow::Break(Ok(AuthLookup::Resolved(lookup)))
            }
        }
        Err(error) => {
            let (response_code, lookup_error) = classify_error(&error);
            let negative = is_negative(response_code);
            span.record("dns.answers.count", 0_u64);
            span.record("otel.status_code", if negative { "OK" } else { "ERROR" });
            if negative {
                tracing::debug!(
                    query = %name,
                    qtype = ?rtype,
                    response_code = ?response_code,
                    detail = %error,
                    "{}",
                    messages.negative
                );
            } else {
                tracing::warn!(
                    query = %name,
                    qtype = ?rtype,
                    response_code = ?response_code,
                    error = %error,
                    "{}",
                    messages.failure
                );
            }
            let lookup_error = match max_ttl {
                Some(max_ttl) => carry_negative_soa(error, lookup_error, max_ttl),
                None => lookup_error,
            };
            resolver_flow(response_code, lookup_error)
        }
    }
}

/// Shared implementation of the two locally configured hickory resolvers.
/// Their constructors and span/log flavor differ; everything else is one path.
pub struct ResolverAuthority {
    resolver: Resolver<TokioRuntimeProvider>,
    origin: LowerName,
    flavor: ResolverFlavor,
}

enum ResolverFlavor {
    Native,
    Forward {
        upstream_count: usize,
        max_ttl: Duration,
    },
}

impl ResolverAuthority {
    pub async fn native_new(cache_size: u64, min_ttl: Duration, max_ttl: Duration) -> Result<Self> {
        let mut builder = Resolver::builder_tokio()?;
        let opts = builder.options_mut();
        opts.cache_size = cache_size;
        opts.positive_min_ttl = Some(min_ttl);
        opts.positive_max_ttl = Some(max_ttl);
        opts.negative_max_ttl = Some(max_ttl);
        opts.use_hosts_file = ResolveHosts::Always;
        let resolver = builder.build()?;
        Ok(Self::native_from_resolver(resolver))
    }

    pub fn native_from_resolver(resolver: Resolver<TokioRuntimeProvider>) -> Self {
        Self {
            resolver,
            origin: LowerName::from(Name::root()),
            flavor: ResolverFlavor::Native,
        }
    }

    pub async fn forward_new(
        upstream: Vec<SocketAddr>,
        cache_size: u64,
        min_ttl: Duration,
        max_ttl: Duration,
    ) -> Result<Self> {
        if upstream.is_empty() {
            anyhow::bail!("forward authority requires at least one upstream server");
        }
        let upstream_count = upstream.len();
        let name_servers: Vec<NameServerConfig> = upstream
            .iter()
            .map(|socket_addr| {
                let mut udp = ConnectionConfig::udp();
                udp.port = socket_addr.port();
                let mut tcp = ConnectionConfig::tcp();
                tcp.port = socket_addr.port();
                NameServerConfig::new(socket_addr.ip(), true, vec![udp, tcp])
            })
            .collect();
        let mut builder = Resolver::builder_with_config(
            ResolverConfig::from_name_servers(name_servers),
            TokioRuntimeProvider::default(),
        );
        let opts = builder.options_mut();
        opts.cache_size = cache_size;
        opts.positive_min_ttl = Some(min_ttl);
        opts.positive_max_ttl = Some(max_ttl);
        opts.negative_max_ttl = Some(max_ttl);
        opts.use_hosts_file = ResolveHosts::Never;
        let resolver = builder.build()?;
        Ok(Self::forward_from_resolver(
            resolver,
            upstream_count,
            max_ttl,
        ))
    }

    pub fn forward_from_resolver(
        resolver: Resolver<TokioRuntimeProvider>,
        upstream_count: usize,
        max_ttl: Duration,
    ) -> Self {
        Self {
            resolver,
            origin: LowerName::from(Name::root()),
            flavor: ResolverFlavor::Forward {
                upstream_count,
                max_ttl,
            },
        }
    }
}

impl crate::CachePurge for ResolverAuthority {
    fn clear_all(&self) {
        self.resolver.clear_cache();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        crate::cache_purge::clear_resolver_name(&self.resolver, name, record_types);
    }
}

#[async_trait]
impl ZoneHandler for ResolverAuthority {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
    }

    fn metrics_label(&self) -> &'static str {
        match self.flavor {
            ResolverFlavor::Native => "native",
            ResolverFlavor::Forward { .. } => "forward",
        }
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
        match &self.flavor {
            ResolverFlavor::Native => {
                let span = tracing::info_span!(
                    "dns.native",
                    otel.kind = "client",
                    "dns.question.name" = %name,
                    "dns.question.type" = tracing::field::display(rtype),
                    "dns.answers.count" = tracing::field::Empty,
                    otel.status_code = tracing::field::Empty,
                );
                resolve_lookup(
                    &self.resolver,
                    name,
                    rtype,
                    span,
                    None,
                    ResolverMessages {
                        empty: "system resolver returned an empty answer",
                        negative: "system resolver returned a negative answer",
                        failure: "system resolver lookup failed",
                    },
                )
                .await
            }
            ResolverFlavor::Forward {
                upstream_count,
                max_ttl,
            } => {
                let span = tracing::info_span!(
                    "dns.forward",
                    otel.kind = "client",
                    "dns.question.name" = %name,
                    "dns.question.type" = tracing::field::display(rtype),
                    "dns.upstream.count" = *upstream_count as u64,
                    "dns.answers.count" = tracing::field::Empty,
                    otel.status_code = tracing::field::Empty,
                );
                resolve_lookup(
                    &self.resolver,
                    name,
                    rtype,
                    span,
                    Some(*max_ttl),
                    ResolverMessages {
                        empty: "upstream returned an empty answer",
                        negative: "upstream returned a negative answer",
                        failure: "upstream forward lookup failed",
                    },
                )
                .await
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
