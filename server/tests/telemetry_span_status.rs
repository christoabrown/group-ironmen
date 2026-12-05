//! Span status: failures mark spans ERROR, rejections and successes leave
//! them unset.

use actix_web::{http::StatusCode, ResponseError};
use opentelemetry::trace::{Status, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use server::telemetry;
use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, Layer};

#[derive(Debug)]
struct TestError {
    failure: bool,
}

impl std::fmt::Display for TestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("boom")
    }
}

impl ResponseError for TestError {
    fn status_code(&self) -> StatusCode {
        if self.failure {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        }
    }
}

/// Run `f` under a subscriber that exports spans to memory; return them.
async fn capture<F: std::future::Future<Output = ()>>(f: impl FnOnce() -> F) -> Vec<SpanData> {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    // Spans, and of events only those production traces (this crate's ERRORs).
    let subscriber = tracing_subscriber::registry().with(
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("test"))
            .with_filter(filter_fn(|meta| {
                meta.is_span() || telemetry::is_traced_event(meta)
            })),
    );
    let guard = tracing::subscriber::set_default(subscriber);
    f().await;
    drop(guard);
    provider.force_flush().unwrap();
    exporter.get_finished_spans().unwrap()
}

fn span<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("span {name} not exported"))
}

/// Whether span `name` has an event `event` carrying `error = "boom"`.
fn has_error_event(spans: &[SpanData], name: &str, event: &str) -> bool {
    span(spans, name).events.iter().any(|e| {
        e.name == event
            && e.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "error" && kv.value.as_str() == "boom")
    })
}

#[actix_web::test]
async fn traced_marks_failures_only() {
    let spans = capture(|| async {
        let _ = telemetry::traced(tracing::info_span!("failed"), async {
            Err::<(), _>(TestError { failure: true })
        })
        .await;
        let _ = telemetry::traced(tracing::info_span!("rejected"), async {
            Err::<(), _>(TestError { failure: false })
        })
        .await;
        let _ = telemetry::traced(tracing::info_span!("succeeded"), async {
            Ok::<(), TestError>(())
        })
        .await;
    })
    .await;

    assert_eq!(span(&spans, "failed").status, Status::error("boom"));
    assert_eq!(span(&spans, "rejected").status, Status::Unset);
    assert_eq!(span(&spans, "succeeded").status, Status::Unset);
}

#[actix_web::test]
async fn failed_job_marks_its_span() {
    let spans = capture(|| async {
        telemetry::run_job(
            "test_job",
            "job failed",
            server::root_span!(true, "job.failing"),
            async { Err::<(), _>(TestError { failure: true }) },
        )
        .await;
        telemetry::run_job(
            "test_job",
            "job failed",
            server::root_span!(true, "job.passing"),
            async { Ok::<(), TestError>(()) },
        )
        .await;
    })
    .await;

    assert_eq!(span(&spans, "job.failing").status, Status::error(""));
    assert!(has_error_event(&spans, "job.failing", "job failed"));
    assert_eq!(span(&spans, "job.passing").status, Status::Unset);
}

#[actix_web::test]
async fn error_log_marks_its_span() {
    let spans = capture(|| async {
        server::root_span!(true, "with_error_field").in_scope(|| {
            tracing::error!(target: "server::test", error = "boom", "it failed");
        });
        server::root_span!(true, "message_only").in_scope(|| {
            tracing::error!(target: "server::test", "it failed");
        });
        server::root_span!(true, "warned").in_scope(|| {
            tracing::warn!(target: "server::test", error = "boom", "not a failure");
        });
        server::root_span!(true, "other_crate").in_scope(|| {
            tracing::error!(target: "other_crate", error = "boom", "not ours");
        });
    })
    .await;

    assert_eq!(span(&spans, "with_error_field").status, Status::error(""));
    assert!(has_error_event(&spans, "with_error_field", "it failed"));
    assert_eq!(span(&spans, "message_only").status, Status::error(""));
    assert_eq!(span(&spans, "warned").status, Status::Unset);
    assert_eq!(span(&spans, "other_crate").status, Status::Unset);
}
