//! Keep the tracing subscriber isolated from other tests hitting the same callsite.
#![allow(clippy::disallowed_methods)]

#[path = "support/native.rs"]
mod native;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::zone_handler::{LookupOptions, ZoneHandler};
use native::{native_to, spawn_mock_dns};
use std::str::FromStr;

#[tokio::test]
async fn native_span_reports_answers_negatives_and_failures() {
    use std::sync::{Arc, Mutex};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for Capture {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            let mut fields = self.0.lock().unwrap();
            fields.push(attrs.metadata().name().to_owned());
            attrs.record(&mut |k: &tracing::field::Field, v: &dyn std::fmt::Debug| {
                fields.push(format!("{k}={v:?}"));
            });
        }

        fn on_record(&self, _: &Id, values: &Record<'_>, _: Context<'_, S>) {
            let mut fields = self.0.lock().unwrap();
            values.record(&mut |k: &tracing::field::Field, v: &dyn std::fmt::Debug| {
                fields.push(format!("{k}={v:?}"));
            });
        }
    }

    let capture = Capture::default();
    let layer = capture
        .clone()
        .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
            meta.name() == "dns.native"
        }));
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    for (host, code, count, status) in [
        ("www.test.", ResponseCode::NoError, 1, "OK"),
        ("missing.test.", ResponseCode::NXDomain, 0, "OK"),
        ("empty.test.", ResponseCode::NoError, 0, "OK"),
        ("broken.test.", ResponseCode::ServFail, 0, "ERROR"),
    ] {
        let authority = native_to(spawn_mock_dns(code).await).await;
        let name = LowerName::from(Name::from_str(host).unwrap());
        let _ = authority
            .lookup(&name, RecordType::A, None, LookupOptions::default())
            .await;
        let fields = std::mem::take(&mut *capture.0.lock().unwrap());
        assert_eq!(fields.iter().filter(|f| *f == "dns.native").count(), 1);
        for expected in [
            "otel.kind=\"client\"".to_owned(),
            format!("dns.question.name={host}"),
            "dns.question.type=A".to_owned(),
            format!("dns.answers.count={count}"),
            format!("otel.status_code=\"{status}\""),
        ] {
            assert!(fields.contains(&expected), "{host}: {fields:?}");
        }
    }
}
