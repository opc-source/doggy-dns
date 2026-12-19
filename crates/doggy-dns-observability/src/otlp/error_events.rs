use super::sampler::ERROR_SPAN_NAME;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// Turns every `tracing::error!` event into a force-sampled `dns.error` span.
///
/// The span is a child of the current span, so it keeps the request's trace ID
/// even when the parent was dropped by head sampling. The sampler force-samples
/// this span name. Normal traffic still uses `sample_ratio`; only ERROR events
/// get the extra span. If the event occurs outside any span, it becomes a root.
///
/// OTel SDK internal ERROR logs are ignored to avoid an export-failure feedback
/// loop.
#[derive(Clone, Debug, Default)]
pub(crate) struct ErrorEventLayer {
    budget: Arc<ErrorBudget>,
}

const MAX_ERROR_SPANS_PER_SECOND: u32 = 16;

#[derive(Debug, Default)]
struct ErrorBudget {
    /// Upper 32 bits: current Unix second (low 32 bits). Lower 32 bits: spans
    /// admitted in that second. Keeping both in one atomic makes the rollover
    /// and admission one compare-exchange, so the per-second cap is a strict
    /// upper bound under concurrency.
    state: AtomicU64,
}

impl ErrorBudget {
    fn allow(&self, now: u64) -> bool {
        let window = (now & u64::from(u32::MAX)) << 32;
        loop {
            let current = self.state.load(Ordering::Acquire);
            let next = if current & !0xFFFF_FFFF != window {
                window | 1
            } else {
                let used = current as u32;
                if used >= MAX_ERROR_SPANS_PER_SECOND {
                    return false;
                }
                current + 1
            };
            if self
                .state
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }
}

impl<S: Subscriber> Layer<S> for ErrorEventLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.level() != &Level::ERROR {
            return;
        }
        let target = metadata.target();
        if target.starts_with("opentelemetry") || target.starts_with("tracing_opentelemetry") {
            return;
        }
        let now = u64::try_from(doggy_dns_basic::time::unix_now_secs()).unwrap_or(0);
        if !self.budget.allow(now) {
            return;
        }

        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let message = visitor.message.unwrap_or_else(|| "error event".to_string());

        let span = tracing::error_span!(
            ERROR_SPAN_NAME,
            otel.kind = "server",
            otel.status_code = "ERROR",
            "doggy.force_sample" = true,
            "error.message" = %message,
            "error.target" = %target,
            "code.filepath" = tracing::field::Empty,
            "code.lineno" = tracing::field::Empty,
        );
        if let Some(file) = metadata.file() {
            span.record("code.filepath", tracing::field::display(file));
        }
        if let Some(line) = metadata.line() {
            span.record("code.lineno", u64::from(line));
        }
        drop(span);
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_span_budget_is_capped_per_second() {
        let layer = ErrorEventLayer::default();
        for _ in 0..MAX_ERROR_SPANS_PER_SECOND {
            assert!(layer.budget.allow(100));
        }
        assert!(!layer.budget.allow(100));
        assert!(layer.budget.allow(101));
    }
}
