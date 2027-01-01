use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use hickory_server::server::Request;

pub struct LoggingMiddleware;

impl Middleware for LoggingMiddleware {
    fn before_request(&self, request: &Request) -> MiddlewareAction {
        if !tracing::enabled!(tracing::Level::INFO) {
            return MiddlewareAction::Continue;
        }
        let request_id = request.metadata.id;
        if let Ok(info) = request.request_info() {
            tracing::info!(
                request_id = request_id,
                src = %info.src,
                query_name = %info.query.name(),
                query_type = ?info.query.query_type(),
                protocol = ?info.protocol,
                "dns query received"
            );
        }
        MiddlewareAction::Continue
    }

    fn after_request(&self, request: &Request, duration_ms: u64, outcome: &RequestOutcome) {
        if !tracing::enabled!(tracing::Level::INFO) {
            return;
        }
        let request_id = request.metadata.id;
        if let Ok(info) = request.request_info() {
            tracing::info!(
                request_id = request_id,
                query_name = %info.query.name(),
                duration_ms = duration_ms,
                response_code = ?outcome.response_code,
                authority = outcome.authority.as_deref().unwrap_or("none"),
                answers = outcome.answers,
                "dns query completed"
            );
        }
    }
}
