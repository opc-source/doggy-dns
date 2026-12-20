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
    /// Whether a *failed* result should carry AA. Only the error path reads it
    /// (successful responses carry their own AA/RA); it is `false` on `Ok`.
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

    /// Whether any configured entry is a recursive resolver. Error responses
    /// that never reach the chain advertise RA only when one is present.
    pub fn recursion_available(&self) -> bool {
        self.handlers
            .iter()
            .any(|entry| entry.handler.is_recursive())
    }

    /// Resolve a query by iterating the chain.
    ///
    /// Returns the first `Break` with the handler name. If no handler breaks,
    /// returns the first `Continue` as a fallback; if every handler skips,
    /// returns `Skip`. `view` is the client view the caller selected once for
    /// this request and is handed to every entry unchanged.
    pub async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        view: u32,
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
                .lookup(name, record_type, request_info, lookup_options, view)
                .await;

            match result {
                LookupControlFlow::Skip => continue,
                LookupControlFlow::Break(outcome) => {
                    // A successful variant carries its own class; only an `Err`
                    // needs the handler to supply AA, so skip the zone lookup
                    // on every ordinary answer.
                    let authoritative =
                        outcome.is_err() && entry.handler.is_authoritative_for(name);
                    return ResolveResult {
                        outcome: LookupControlFlow::Break(outcome),
                        handler_name: Some(Arc::clone(&entry.name)),
                        authoritative,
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
            Some((entry, outcome)) => {
                let authoritative = matches!(outcome, LookupControlFlow::Continue(Err(_)))
                    && entry.handler.is_authoritative_for(name);
                ResolveResult {
                    outcome,
                    handler_name: Some(Arc::clone(&entry.name)),
                    authoritative,
                }
            }
            None => ResolveResult {
                outcome: LookupControlFlow::Skip,
                handler_name: None,
                authoritative: false,
            },
        }
    }

    /// Test/bench convenience: whether the chain has no entries.
    #[doc(hidden)]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    pub async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<(Arc<str>, crate::explain::AuthorityExplain)> {
        for entry in &self.handlers {
            if let Some(explain) = entry.handler.explain(name, record_type, view).await {
                return Some((Arc::clone(&entry.name), explain));
            }
        }
        None
    }
}
