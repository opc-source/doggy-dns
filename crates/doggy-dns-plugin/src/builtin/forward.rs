use crate::builtin::wire_query_name;
use anyhow::Result;
use async_trait::async_trait;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType, TSigResponseContext};
use hickory_resolver::Resolver;
use hickory_resolver::config::{
    ConnectionConfig, NameServerConfig, ResolveHosts, ResolverConfig, ResolverOpts,
};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::server::{Request, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, ZoneHandler, ZoneType,
};
use std::net::SocketAddr;
use std::time::Duration;
use tracing::Instrument;

pub struct ForwardAuthority {
    resolver: Resolver<TokioRuntimeProvider>,
    origin: LowerName,
    upstream_count: usize,
    max_ttl: Duration,
}

impl ForwardAuthority {
    pub async fn new(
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

        let config = ResolverConfig::from_parts(None, vec![], name_servers);

        let mut opts = ResolverOpts::default();
        opts.cache_size = cache_size;
        opts.positive_min_ttl = Some(min_ttl);
        opts.positive_max_ttl = Some(max_ttl);
        opts.negative_max_ttl = Some(max_ttl);
        // A forwarder answers from its upstreams; letting the daemon host's
        // /etc/hosts silently override a public name is never what the operator
        // asked for.
        opts.use_hosts_file = ResolveHosts::Never;

        let resolver = Resolver::builder_with_config(config, TokioRuntimeProvider::default())
            .with_options(opts)
            .build()?;

        Ok(Self::from_resolver(resolver, upstream_count, max_ttl))
    }

    /// Build from a caller-supplied resolver.
    ///
    /// `new` builds one around the configured upstreams; this is the seam for
    /// tests that need specific resolver options such as a short timeout.
    /// `max_ttl` is the ceiling the plugin applies to an upstream negative SOA
    /// it carries out, so the seam also has to know the configured window.
    pub fn from_resolver(
        resolver: Resolver<TokioRuntimeProvider>,
        upstream_count: usize,
        max_ttl: Duration,
    ) -> Self {
        Self {
            resolver,
            origin: LowerName::from(Name::root()),
            upstream_count,
            max_ttl,
        }
    }
}

impl crate::CachePurge for ForwardAuthority {
    fn clear_all(&self) {
        self.resolver.clear_cache();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        crate::cache_purge::clear_resolver_name(&self.resolver, name, record_types);
    }
}

/// Clamp an upstream negative so the emitted SOA cannot outlive our own
/// `max_ttl`: both the record TTL and the RDATA MINIMUM are capped, so even
/// a client that reads only the MINIMUM field gets our window, not the
/// zone's. `negative_ttl` is already the resolver's remaining time on a
/// cache hit, so this clamps fresh and decayed values alike.
fn clamp_negative_soa(no_records: &mut NoRecords, max_ttl: Duration) {
    let cap = max_ttl.as_secs().min(u64::from(u32::MAX)) as u32;
    let ttl = no_records.negative_ttl.unwrap_or(cap).min(cap);
    if let Some(soa) = no_records.soa.as_mut() {
        soa.ttl = ttl;
        soa.data.minimum = soa.data.minimum.min(ttl);
    }
    no_records.negative_ttl = Some(ttl);
}

/// Map a resolver failure to the DNS result it represents.
fn classify_error(error: &NetError) -> (ResponseCode, LookupError) {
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

#[async_trait]
impl ZoneHandler for ForwardAuthority {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
    }

    fn metrics_label(&self) -> &'static str {
        "forward"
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
        // See `wire_query_name`: a `&str` would make the resolver re-parse the
        // name under IDNA/STD3 rules and reject interior underscores such as
        // Nacos' `DEFAULT_GROUP`.
        let query_name = wire_query_name(name);
        let span = tracing::info_span!(
            "dns.forward",
            otel.kind = "client",
            "dns.question.name" = %name,
            "dns.question.type" = tracing::field::display(rtype),
            "dns.upstream.count" = self.upstream_count as u64,
            "dns.answers.count" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        match self
            .resolver
            .lookup(query_name, rtype)
            .instrument(span.clone())
            .await
        {
            Ok(lookup) => {
                let answers = lookup.answers().len();
                span.record("dns.answers.count", tracing::field::display(answers));
                span.record("otel.status_code", "OK");
                if answers == 0 {
                    tracing::debug!(
                        query = %name,
                        qtype = ?rtype,
                        "upstream returned an empty answer"
                    );
                    LookupControlFlow::Break(Err(LookupError::NameExists))
                } else {
                    LookupControlFlow::Break(Ok(AuthLookup::Resolved(lookup)))
                }
            }
            Err(e) => {
                let (response_code, lookup_error) = classify_error(&e);
                let negative = matches!(
                    response_code,
                    ResponseCode::NoError | ResponseCode::NXDomain
                );
                span.record("otel.status_code", if negative { "OK" } else { "ERROR" });
                if negative {
                    tracing::debug!(
                        query = %name,
                        qtype = ?rtype,
                        response_code = ?response_code,
                        detail = %e,
                        "upstream returned a negative answer"
                    );
                } else {
                    tracing::warn!(
                        query = %name,
                        qtype = ?rtype,
                        response_code = ?response_code,
                        error = %e,
                        "upstream forward lookup failed"
                    );
                }
                // Only SOA-bearing negatives change variant; all others keep the flat mapping.
                let lookup_error = match e {
                    NetError::Dns(DnsError::NoRecordsFound(mut no_records))
                        if no_records.soa.is_some() =>
                    {
                        clamp_negative_soa(&mut no_records, self.max_ttl);
                        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records)))
                    }
                    _ => lookup_error,
                };
                // A SERVFAIL is a failed backend, not a verdict: leave it
                // provisional so a later authority can still answer. Every
                // other upstream response code is final.
                if response_code == ResponseCode::ServFail {
                    LookupControlFlow::Continue(Err(lookup_error))
                } else {
                    LookupControlFlow::Break(Err(lookup_error))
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
