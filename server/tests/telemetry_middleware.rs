//! Request middleware metrics, exercised through a real actix service.
//!
//! Runs in its own test binary because it installs a global meter provider,
//! which must happen before `telemetry::metrics()` is first touched.

use actix_web::{middleware::from_fn, test, web, App, HttpResponse};
use opentelemetry_sdk::metrics::{
    data::{AggregatedMetrics, HistogramDataPoint, MetricData, ResourceMetrics},
    InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
};
use server::telemetry;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tracing::field::{Field, Visit};
use tracing_subscriber::{layer::SubscriberExt, Layer};

fn install_meter_provider() -> (SdkMeterProvider, InMemoryMetricExporter) {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(
            PeriodicReader::builder(exporter.clone())
                .with_interval(Duration::from_secs(3600))
                .build(),
        )
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());
    (provider, exporter)
}

fn latest(exporter: &InMemoryMetricExporter) -> ResourceMetrics {
    exporter
        .get_finished_metrics()
        .unwrap()
        .pop()
        .expect("no metrics exported")
}

fn active_requests(rm: &ResourceMetrics) -> i64 {
    for m in rm.scope_metrics().flat_map(|s| s.metrics()) {
        if m.name() == "http.server.active_requests" {
            if let AggregatedMetrics::I64(MetricData::Sum(sum)) = m.data() {
                return sum.data_points().map(|p| p.value()).sum();
            }
        }
    }
    panic!("http.server.active_requests not exported");
}

fn request_count(rm: &ResourceMetrics) -> u64 {
    duration_count(rm, |_| true)
}

fn status_count(rm: &ResourceMetrics, status: i64) -> u64 {
    duration_count(rm, |p| {
        p.attributes().any(|kv| {
            kv.key.as_str() == "http.response.status_code"
                && kv.value == opentelemetry::Value::I64(status)
        })
    })
}

/// Total `http.server.request.duration` observations whose data point matches `filter`.
fn duration_count(rm: &ResourceMetrics, filter: impl Fn(&HistogramDataPoint<f64>) -> bool) -> u64 {
    for m in rm.scope_metrics().flat_map(|s| s.metrics()) {
        if m.name() == "http.server.request.duration" {
            if let AggregatedMetrics::F64(MetricData::Histogram(h)) = m.data() {
                return h
                    .data_points()
                    .filter(|p| filter(p))
                    .map(|p| p.count())
                    .sum();
            }
        }
    }
    panic!("http.server.request.duration not exported");
}

/// Captures `server::access` events as "field=value" strings.
#[derive(Clone, Default)]
struct AccessEvents(Arc<Mutex<Vec<String>>>);

struct FieldsToString(String);
impl Visit for FieldsToString {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={:?} ", field.name(), value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push_str(&format!("{}={} ", field.name(), value));
    }
}

impl<S: tracing::Subscriber> Layer<S> for AccessEvents {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == telemetry::ACCESS_LOG_TARGET {
            let mut v = FieldsToString(String::new());
            event.record(&mut v);
            self.0.lock().unwrap().push(v.0);
        }
    }
}

#[actix_web::test]
async fn middleware_metrics_and_access_log() {
    let (provider, exporter) = install_meter_provider();
    let access = AccessEvents::default();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(
            access
                .clone()
                .with_filter(tracing_subscriber::filter::LevelFilter::DEBUG),
        ),
    );

    let app = test::init_service(
        App::new()
            .wrap(from_fn(telemetry::http_middleware))
            .route(
                "/ok",
                web::get().to(|| async { HttpResponse::Ok().finish() }),
            )
            .route(
                "/child",
                web::get().to(|| async {
                    // What a db.* call would do inside this (unsampled) request.
                    let created = !server::child_span!("db.query").is_disabled();
                    HttpResponse::Ok().body(if created { "span" } else { "none" })
                }),
            )
            .route(
                "/hang",
                web::get().to(|| async {
                    std::future::pending::<()>().await;
                    HttpResponse::Ok().finish()
                }),
            ),
    )
    .await;

    let res = test::call_service(&app, test::TestRequest::get().uri("/ok").to_request()).await;
    assert_eq!(res.status(), 200);
    let res = test::call_service(&app, test::TestRequest::get().uri("/missing").to_request()).await;
    assert_eq!(res.status(), 404);

    // Sampling is off here, so the request is unsampled: even though this
    // test's subscriber accepts DEBUG spans, no child span may be created.
    let res = test::call_service(&app, test::TestRequest::get().uri("/child").to_request()).await;
    assert_eq!(test::read_body(res).await, "none");

    // A client that disconnects mid-request: actix drops the in-flight future.
    let hung = tokio::time::timeout(
        Duration::from_millis(50),
        test::call_service(&app, test::TestRequest::get().uri("/hang").to_request()),
    )
    .await;
    assert!(hung.is_err(), "handler should still be pending");

    provider.force_flush().unwrap();
    let rm = latest(&exporter);
    assert_eq!(
        active_requests(&rm),
        0,
        "in-flight gauge must return to 0 after a cancelled request"
    );
    assert_eq!(
        request_count(&rm),
        4,
        "completed and cancelled requests are counted"
    );
    assert_eq!(
        status_count(&rm, 499),
        1,
        "a cancelled request is recorded with status 499"
    );

    // Opt-in access log: one DEBUG event per request, cancelled ones included.
    let events = access.0.lock().unwrap().clone();
    assert_eq!(events.len(), 4, "access events: {events:?}");
    assert!(events[0].contains("method=GET") && events[0].contains("path=/ok"));
    assert!(events[0].contains("status=200"), "{}", events[0]);
    assert!(events[1].contains("path=/missing") && events[1].contains("status=404"));
    assert!(
        events[3].contains("path=/hang") && events[3].contains("status=499"),
        "{}",
        events[3]
    );
}
