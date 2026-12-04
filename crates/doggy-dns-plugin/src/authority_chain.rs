use crate::authority::AuthorityHandler;
use crate::response::AuthorityResponse;
use hickory_proto::rr::{LowerName, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;

/// Result of a chain resolution, including which handler responded.
pub struct ResolveResult {
    pub outcome: LookupControlFlow<AuthorityResponse, LookupError>,
    /// Name of the handler that produced the result, or `None` if all skipped.
    pub handler_name: Option<Arc<str>>,
    /// Whether the responding (or provisional) handler owns its zone. Only the
    /// error path still needs it: successful responses carry AA/RA themselves.
    pub authoritative: bool,
}

/// A plugin-level entry in the chain.
struct NamedHandler {
    name: Arc<str>,
    handler: Arc<dyn AuthorityHandler>,
}

/// Iterates through a chain of [`AuthorityHandler`]s.
///
/// Stops at the first `Break`. A `Continue` is provisional: the first one is
/// remembered while later handlers are tried, and returned only if none of
/// them breaks. That lets a failed `native` lookup fall back to `forward`.
pub struct AuthorityChain {
    handlers: Vec<NamedHandler>,
}

impl AuthorityChain {
    pub fn new(handlers: Vec<(String, Arc<dyn AuthorityHandler>)>) -> Self {
        let handlers = handlers
            .into_iter()
            .map(|(name, handler)| NamedHandler {
                name: Arc::from(name),
                handler,
            })
            .collect();
        Self { handlers }
    }

    /// Resolve a query by iterating the chain.
    ///
    /// Returns the first `Break` with the handler name. If no handler breaks,
    /// returns the first `Continue` as a fallback; if every handler skips,
    /// returns `Skip`.
    pub async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
    ) -> ResolveResult {
        // DO is not forwarded in this phase: no authority serves signed data, and
        // the spec scopes DNSSEC out.
        let lookup_options = LookupOptions::default();
        let mut deferred: Option<(
            &NamedHandler,
            LookupControlFlow<AuthorityResponse, LookupError>,
        )> = None;

        for entry in &self.handlers {
            let result = entry
                .handler
                .lookup(name, record_type, request_info, lookup_options)
                .await;

            match result {
                LookupControlFlow::Skip => continue,
                result @ LookupControlFlow::Break(_) => {
                    return ResolveResult {
                        outcome: result,
                        handler_name: Some(Arc::clone(&entry.name)),
                        authoritative: entry.handler.is_authoritative_for(name),
                    };
                }
                // A provisional answer is a fallback, not a verdict.
                result @ LookupControlFlow::Continue(_) => {
                    if deferred.is_none() {
                        deferred = Some((entry, result));
                    }
                }
            }
        }

        match deferred {
            Some((entry, outcome)) => ResolveResult {
                outcome,
                handler_name: Some(Arc::clone(&entry.name)),
                authoritative: entry.handler.is_authoritative_for(name),
            },
            None => ResolveResult {
                outcome: LookupControlFlow::Skip,
                handler_name: None,
                authoritative: false,
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }
}
