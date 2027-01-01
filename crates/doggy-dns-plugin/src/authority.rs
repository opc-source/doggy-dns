//! Plugin-level authority contract and the hickory adapter.

use crate::explain::AuthorityExplain;
use crate::response::AuthorityResponse;
use crate::zone_scope::ZoneSet;
use async_trait::async_trait;
use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::{LowerName, RData, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneHandler,
};
use std::sync::Arc;

/// The id of the implicit `default` view, selected when no client rule matches.
///
/// `doggy-dns-basic` defines its own copy because the two crates have no
/// dependency edge; the two must stay in sync.
pub const DEFAULT_VIEW_ID: u32 = 0;

/// One entry of the authority chain: a whole plugin, possibly owning several zones.
#[async_trait]
pub trait AuthorityHandler: Send + Sync {
    /// `view` is the client view selected once per request; a plugin that does
    /// not serve per-view data ignores it.
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError>;

    /// Only the error path needs this: successful responses carry their own
    /// AA/RA class, while `Err` has no response variant to read it from.
    fn is_authoritative(&self) -> bool;

    /// Whether this entry is a recursive resolver (`native`/`forward`/
    /// `recursive`). The handler uses it for the RA bit on errors that never
    /// reach a handler.
    fn is_recursive(&self) -> bool {
        false
    }

    /// The AA/RA class for a *failed* lookup of `name`. A handler that owns
    /// several zones with different modes overrides this; the plugin-level
    /// default would misreport the zone that actually failed.
    fn is_authoritative_for(&self, _name: &LowerName) -> bool {
        self.is_authoritative()
    }

    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        None
    }
}

enum Kind {
    /// The adapter owns its zone; every negative carries this SOA.
    Authoritative { soa: Arc<Record> },
    /// Resolver-backed (native/forward): AA=0, RA=1. `owns_negatives` is the
    /// configured mode: `false` hands an upstream negative to the next plugin.
    External { owns_negatives: bool },
    /// A non-authoritative zone owner: positives and referrals break, every
    /// negative falls through to a later resolver (AA=0, RA=1).
    Overlay,
}

/// Adapts one hickory [`ZoneHandler`] to [`AuthorityHandler`].
pub struct ZoneAuthority {
    handler: Arc<dyn ZoneHandler>,
    kind: Kind,
    /// Optional zone scope; empty claims every name, matching a bare resolver.
    zones: ZoneSet,
}

impl ZoneAuthority {
    /// A zone-owning handler. Every negative answer carries `soa`, clamped once
    /// here to `negative_ttl` so the record on the wire can never outlive the
    /// negative TTL the response reports.
    pub fn authoritative(
        handler: Arc<dyn ZoneHandler>,
        soa: Arc<Record>,
        negative_ttl: u32,
    ) -> Self {
        Self {
            handler,
            kind: Kind::Authoritative {
                soa: Arc::new(clamp_soa(&soa, negative_ttl)),
            },
            zones: ZoneSet::default(),
        }
    }

    /// A resolver-backed handler (native/forward): AA=0, RA=1.
    pub fn external(handler: Arc<dyn ZoneHandler>) -> Self {
        Self::external_with_authoritative(handler, true)
    }

    /// A resolver-backed handler with the configured negative mode: `false`
    /// hands an upstream negative to the next plugin instead of answering it.
    pub fn external_with_authoritative(handler: Arc<dyn ZoneHandler>, authoritative: bool) -> Self {
        Self {
            handler,
            kind: Kind::External {
                owns_negatives: authoritative,
            },
            zones: ZoneSet::default(),
        }
    }

    /// A non-authoritative zone owner: a positive answer or referral still wins
    /// over later plugins, but every negative or empty answer falls through to
    /// them. Needs no SOA, because an overlay never emits one.
    pub fn overlay(handler: Arc<dyn ZoneHandler>) -> Self {
        Self {
            handler,
            kind: Kind::Overlay,
            zones: ZoneSet::default(),
        }
    }

    /// Restrict this adapter to a configured zone suffix set.
    pub fn in_zones(mut self, zones: ZoneSet) -> Self {
        self.zones = zones;
        self
    }

    fn claims(&self, name: &LowerName) -> bool {
        self.zones.contains(name)
    }

    /// Map one handler result into the chain's response. A non-authoritative
    /// entry keeps the lookup class; the authoritative adapter attaches its
    /// zone SOA to every negative verdict.
    fn convert(
        &self,
        result: Result<AuthLookup, LookupError>,
        record_type: RecordType,
    ) -> Result<AuthorityResponse, LookupError> {
        let Kind::Authoritative { soa } = &self.kind else {
            return result.map(AuthorityResponse::External);
        };
        match result {
            Ok(AuthLookup::Response(message)) => authoritative_message(soa, message, record_type),
            Ok(lookup) => {
                if let AuthLookup::Resolved(resolved) = &lookup
                    && is_negative_message(resolved.message(), record_type)
                {
                    let message = resolved.message();
                    return Ok(negative_response(
                        soa,
                        message.metadata.response_code,
                        message.answers.to_vec(),
                    ));
                }
                let (answers, additionals) = split_lookup(lookup);
                if answers.is_empty() {
                    return Ok(negative(soa, ResponseCode::NoError));
                }
                Ok(AuthorityResponse::Answer {
                    answers,
                    additionals,
                })
            }
            // Only the narrow zone-owner verdict is a negative here. Any other
            // `LookupError` (including a nested `NetError`) is a failure and
            // must not be turned into a negative with this zone's SOA.
            Err(error) => match zone_negative(&error) {
                Some(code) => Ok(negative(soa, code)),
                None => Err(error),
            },
        }
    }

    /// Preserve the handler's `Skip`/`Continue`/`Break` decision while
    /// converting the payload into the chain's response.
    fn convert_flow(
        &self,
        result: LookupControlFlow<AuthLookup>,
        record_type: RecordType,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match result {
            LookupControlFlow::Skip => LookupControlFlow::Skip,
            LookupControlFlow::Continue(result) => {
                LookupControlFlow::Continue(self.convert(result, record_type))
            }
            LookupControlFlow::Break(result) => {
                LookupControlFlow::Break(self.convert(result, record_type))
            }
        }
    }

    /// A zone owner's verdict is final: a `Continue` from the wrapped handler
    /// would let a later plugin override the owner's negative or failure.
    fn authoritative_flow(
        &self,
        result: LookupControlFlow<AuthLookup>,
        record_type: RecordType,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match result {
            LookupControlFlow::Skip => LookupControlFlow::Skip,
            LookupControlFlow::Continue(result) | LookupControlFlow::Break(result) => {
                LookupControlFlow::Break(self.convert(result, record_type))
            }
        }
    }

    /// Map one overlay result: a non-empty positive is final, and every
    /// negative or empty answer is left to a later handler so a resolver behind
    /// the overlay answers it. A backend failure stays provisional so it can
    /// fall back the same way; only when nothing else answers is it SERVFAIL.
    fn overlay_result(
        result: Result<AuthLookup, LookupError>,
        record_type: RecordType,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match result {
            Ok(AuthLookup::Response(message)) => {
                if is_negative_message(&message, record_type) {
                    return LookupControlFlow::Skip;
                }
                if !message.answers.is_empty() {
                    return LookupControlFlow::Break(Ok(AuthorityResponse::Overlay {
                        answers: message.answers.into(),
                        additionals: message.additionals.into(),
                    }));
                }
                if is_referral(&message) {
                    return LookupControlFlow::Break(Ok(AuthorityResponse::Referral {
                        authorities: message.authorities.into(),
                        additionals: message.additionals.into(),
                    }));
                }
                match message.metadata.response_code {
                    ResponseCode::NoError | ResponseCode::NXDomain => LookupControlFlow::Skip,
                    code => LookupControlFlow::Continue(Err(LookupError::ResponseCode(code))),
                }
            }
            Ok(lookup) => {
                if is_negative_lookup(&lookup, record_type) {
                    return LookupControlFlow::Skip;
                }
                let (answers, additionals) = split_lookup(lookup);
                if answers.is_empty() {
                    return LookupControlFlow::Skip;
                }
                LookupControlFlow::Break(Ok(AuthorityResponse::Overlay {
                    answers,
                    additionals,
                }))
            }
            Err(error) if is_negative_error(&error) => LookupControlFlow::Skip,
            Err(error) => LookupControlFlow::Continue(Err(error)),
        }
    }
}

fn negative(soa: &Arc<Record>, response_code: ResponseCode) -> AuthorityResponse {
    AuthorityResponse::Negative {
        response_code,
        soa: Arc::clone(soa),
    }
}

fn negative_response(
    soa: &Arc<Record>,
    response_code: ResponseCode,
    answers: Vec<Record>,
) -> AuthorityResponse {
    if answers.is_empty() {
        return negative(soa, response_code);
    }
    AuthorityResponse::ChainedNegative {
        response_code,
        answers: answers.into(),
        soa: Arc::clone(soa),
    }
}

/// The response code of a zone owner's negative verdict: the name exists
/// without the requested type, or does not exist. A `NetError` is a resolver
/// failure shape and stays out of this narrow set.
fn zone_negative(error: &LookupError) -> Option<ResponseCode> {
    match error {
        LookupError::NameExists => Some(ResponseCode::NoError),
        LookupError::ResponseCode(code @ (ResponseCode::NoError | ResponseCode::NXDomain)) => {
            Some(*code)
        }
        _ => None,
    }
}

/// An `Err` that is a verdict about the name, not a failed lookup. A
/// non-authoritative resolver hands these to the next plugin.
fn is_negative_error(error: &LookupError) -> bool {
    zone_negative(error).is_some()
        || matches!(
            error,
            LookupError::NetError(error)
                if error.is_nx_domain() || error.is_no_records_found()
        )
}

/// Whether an `Ok` lookup still carries a negative verdict: an empty answer
/// set, or a response with an NXDOMAIN/NODATA code that is not a referral.
/// Built-in resolvers map negatives to `Err`; a custom ZoneHandler may return
/// them through `Ok`, and a CNAME chain ending in NXDOMAIN or NODATA still
/// carries answer records.
fn is_negative_lookup(lookup: &AuthLookup, record_type: RecordType) -> bool {
    match lookup {
        AuthLookup::Response(message) => is_negative_message(message, record_type),
        AuthLookup::Resolved(lookup) => is_negative_message(lookup.message(), record_type),
        AuthLookup::Empty | AuthLookup::Records { .. } => lookup.iter().next().is_none(),
        _ => false,
    }
}

fn is_negative_message(message: &Message, record_type: RecordType) -> bool {
    match message.metadata.response_code {
        ResponseCode::NXDomain => true,
        ResponseCode::NoError => {
            !is_referral(message)
                && (message.answers.is_empty()
                    || (record_type != RecordType::CNAME
                        && message
                            .answers
                            .iter()
                            .all(|record| record.record_type() == RecordType::CNAME)
                        && message
                            .authorities
                            .iter()
                            .any(|record| record.record_type() == RecordType::SOA)))
        }
        _ => false,
    }
}

/// Hand a negative verdict to the next plugin; positives and failures keep
/// their control flow.
fn hand_negative_on(
    result: LookupControlFlow<AuthLookup>,
    record_type: RecordType,
) -> LookupControlFlow<AuthLookup> {
    match result {
        LookupControlFlow::Break(Err(error)) | LookupControlFlow::Continue(Err(error))
            if is_negative_error(&error) =>
        {
            LookupControlFlow::Skip
        }
        LookupControlFlow::Break(Ok(lookup)) | LookupControlFlow::Continue(Ok(lookup))
            if is_negative_lookup(&lookup, record_type) =>
        {
            LookupControlFlow::Skip
        }
        other => other,
    }
}

/// Map a zone owner's `AuthLookup::Response` without dropping its verdict: a
/// negative verdict carries the configured SOA (and its CNAME chain, when it
/// has one), a referral keeps its NS section, and any other non-empty answer is
/// positive.
fn authoritative_message(
    soa: &Arc<Record>,
    message: Message,
    record_type: RecordType,
) -> Result<AuthorityResponse, LookupError> {
    if is_negative_message(&message, record_type) {
        return Ok(negative_response(
            soa,
            message.metadata.response_code,
            message.answers,
        ));
    }
    if !message.answers.is_empty() {
        return Ok(AuthorityResponse::Answer {
            answers: message.answers.into(),
            additionals: message.additionals.into(),
        });
    }
    if is_referral(&message) {
        return Ok(AuthorityResponse::Referral {
            authorities: message.authorities.into(),
            additionals: message.additionals.into(),
        });
    }
    match message.metadata.response_code {
        code @ (ResponseCode::NoError | ResponseCode::NXDomain) => Ok(negative(soa, code)),
        code => Err(LookupError::ResponseCode(code)),
    }
}

/// A referral names the child's servers instead of carrying the parent's
/// verdict; an SOA in the authority section makes it a negative instead.
fn is_referral(message: &Message) -> bool {
    message.metadata.response_code == ResponseCode::NoError
        && crate::response::authorities_form_referral(message.authorities.iter())
}

/// RFC 2308 caps a negative answer at `min(SOA.TTL, SOA.MINIMUM)`; clamping
/// both fields once at construction keeps the carried record and the reported
/// negative TTL consistent without touching the hot path.
fn clamp_soa(soa: &Record, negative_ttl: u32) -> Record {
    let mut clamped = soa.clone();
    clamped.ttl = clamped.ttl.min(negative_ttl);
    if let RData::SOA(inner) = &mut clamped.data {
        inner.minimum = inner.minimum.min(negative_ttl);
    }
    clamped
}

/// Split an authoritative lookup into answers and additionals, moving every
/// section the handler produced instead of cloning its records.
///
/// An external handler never reaches this: it is wrapped by
/// [`ZoneAuthority::external`] and returns before the split. An
/// `AuthLookup::Response` is classified before this split, because its
/// authority section and RCODE have no slot here.
fn split_lookup(lookup: AuthLookup) -> (Arc<[Record]>, Arc<[Record]>) {
    match lookup {
        AuthLookup::Records {
            answers,
            additionals,
        } => (
            lookup_records_into_arc(answers),
            additionals.map(lookup_records_into_arc).unwrap_or_default(),
        ),
        // The resolver `Lookup` owns its answers as a message section; moving
        // it keeps the record set without cloning each record. Additionals
        // were never split out of a `Resolved` lookup here, which stays true.
        AuthLookup::Resolved(lookup) => {
            let message = Message::from(lookup);
            (message.answers.into(), Arc::from([]))
        }
        AuthLookup::Response(_) => {
            unreachable!("callers classify AuthLookup::Response before split_lookup")
        }
        AuthLookup::Empty => (Arc::from([]), Arc::from([])),
        // RecordSet-backed shapes expose only borrowed iteration; owning an
        // Arc<[Record]> still requires cloning these custom-handler records.
        other => (other.iter().cloned().collect(), Arc::from([])),
    }
}

fn lookup_records_into_arc(records: LookupRecords) -> Arc<[Record]> {
    match records {
        LookupRecords::Section(records) => records.into(),
        LookupRecords::Empty => Arc::from([]),
        other => other.iter().cloned().collect(),
    }
}

#[async_trait]
impl AuthorityHandler for ZoneAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.claims(name) {
            return LookupControlFlow::Skip;
        }
        // `self.handler` is hickory's `ZoneHandler`, whose `lookup` has no view
        // argument: nothing behind this adapter is view-aware yet.
        let result = self
            .handler
            .lookup(name, record_type, request_info, options)
            .await;
        match self.kind {
            Kind::Overlay => match result {
                LookupControlFlow::Skip => LookupControlFlow::Skip,
                LookupControlFlow::Continue(result) | LookupControlFlow::Break(result) => {
                    Self::overlay_result(result, record_type)
                }
            },
            Kind::External {
                owns_negatives: false,
            } => self.convert_flow(hand_negative_on(result, record_type), record_type),
            Kind::Authoritative { .. } => self.authoritative_flow(result, record_type),
            Kind::External {
                owns_negatives: true,
            } => self.convert_flow(result, record_type),
        }
    }

    fn is_authoritative(&self) -> bool {
        matches!(self.kind, Kind::Authoritative { .. })
    }

    fn is_recursive(&self) -> bool {
        matches!(self.kind, Kind::External { .. })
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        self.claims(name) && self.is_authoritative()
    }

    async fn explain(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.claims(name) {
            return None;
        }
        let authoritative = match &self.kind {
            Kind::Authoritative { .. } => true,
            Kind::Overlay => false,
            Kind::External { owns_negatives } => *owns_negatives,
        };
        let mut explain = AuthorityExplain::unsupported(Some(authoritative));
        explain.matched_zone = self.zones.longest_match(name).cloned();
        Some(explain)
    }
}
