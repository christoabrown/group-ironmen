//! Logging, tracing and metrics.
//!
//! * Logs always go to stderr (filtered by `[logger] level`, overridable with
//!   `RUST_LOG`).
//! * When `[telemetry] enabled = true`, spans, metrics and logs are also
//!   exported over OTLP/HTTP (e.g. to OpenObserve). Every exporter batches on
//!   its own background thread, so request handlers never wait on export.
//! * Requests and update-batcher flushes are head-sampled
//!   (`trace_sample_ratio`) *before* any span is created: an unsampled request
//!   creates no spans at all (child spans are made with [`child_span!`](crate::child_span!),
//!   which checks for a sampled trace first, and stderr only sees events), so
//!   its only telemetry cost is the metric updates. Metrics count every
//!   request regardless of sampling.
//! * The two background jobs run a few dozen times a day, so they are traced
//!   on every run whenever tracing is on (`trace_sample_ratio > 0`).
//! * A per-request access log is available at DEBUG under the `server::access`
//!   target (e.g. `RUST_LOG=warn,server::access=debug`). It is off by default
//!   and costs nothing unless enabled.

use crate::config::{Config, TelemetryConfig};
use actix_web::{
    body::MessageBody,
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
    Error,
};
use opentelemetry::{
    global,
    metrics::{Counter, Histogram, Meter, UpDownCounter},
    trace::{Status, TraceContextExt as _, TracerProvider as _},
    KeyValue,
};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider,
    metrics::{PeriodicReader, SdkMeterProvider},
    trace::{Sampler, SdkTracerProvider},
    Resource,
};
use std::{
    cell::Cell,
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock,
    },
    time::{Duration, Instant},
};
use tracing::{field::Empty, Instrument, Level};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::{
    filter::{dynamic_filter_fn, filter_fn, EnvFilter, FilterExt, LevelFilter},
    layer::SubscriberExt,
    util::SubscriberInitExt,
    Layer,
};

const SCOPE: &str = "group-ironmen";
/// Timeout of each OTLP export request. Fixed: it is passed to the exporter
/// builders (which makes opentelemetry-otlp ignore `OTEL_EXPORTER_OTLP_TIMEOUT`
/// and `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_TIMEOUT`) and to the ureq
/// client itself, so those environment variables have no effect.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Crates whose events must never be exported over OTLP: they run inside the
/// exporter itself, so exporting them would feed back into the pipeline.
/// The exporter's HTTP client (ureq) needs no entry: it sends on the SDK's
/// export threads, where telemetry is suppressed, so its events are dropped
/// there while warnings from the app's own ureq calls are still exported.
const EXPORTER_TARGETS: [&str; 4] = [
    "opentelemetry",
    "opentelemetry_sdk",
    "opentelemetry_otlp",
    "opentelemetry_http",
];

/// Target of spans that may start a trace; create them with [`root_span!`](crate::root_span!).
/// Every other span is exported only if it is created inside one of these.
pub const ROOT_TARGET: &str = "server::root";

/// Target prefix of everything this crate logs or traces.
const CRATE_TARGET: &str = "server";

/// Whether `target` is this crate or one of its modules. A plain prefix match
/// would also take other crates named `server*` (such as `server_fn`).
fn is_crate_target(target: &str) -> bool {
    target
        .strip_prefix(CRATE_TARGET)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

/// A root span (see [`ROOT_TARGET`]) if `$enabled`, else a disabled span.
/// Pass [`should_sample()`] for head-sampled work, or [`tracing_enabled()`]
/// for rare work that is traced on every run.
#[macro_export]
macro_rules! root_span {
    ($enabled:expr, $name:literal $($fields:tt)*) => {
        if $enabled {
            ::tracing::info_span!(target: $crate::telemetry::ROOT_TARGET, $name $($fields)*)
        } else {
            ::tracing::Span::none()
        }
    };
}

/// A child span, created only inside a sampled trace (see [`in_trace`]);
/// otherwise a disabled span. Use this instead of `#[tracing::instrument]`
/// so unsampled requests create no spans at all: a per-layer filter cannot
/// reliably stop the registry from building a span once its callsite is
/// dynamic, so the decision has to be made before the span is created.
#[macro_export]
macro_rules! child_span {
    ($name:literal $($fields:tt)*) => {
        if $crate::telemetry::in_trace() {
            ::tracing::info_span!($name $($fields)*)
        } else {
            ::tracing::Span::none()
        }
    };
}

/// A [`child_span!`](crate::child_span!) for one database call, tagged as a
/// PostgreSQL client span.
#[macro_export]
macro_rules! db_span {
    ($name:literal) => {
        $crate::child_span!($name, otel.kind = "client", db.system.name = "postgresql")
    };
}

/// Run `$fut` inside a [`db_span!`](crate::db_span!) named `$name`, with
/// [`traced`] marking the span failed if it returns a failure.
#[macro_export]
macro_rules! db_traced {
    ($name:literal, $fut:expr $(,)?) => {
        $crate::telemetry::traced($crate::db_span!($name), $fut)
    };
}

/// Mark `span` as failed (OTel status ERROR) with `err` as the status
/// description. A no-op on a disabled (unsampled) span, so the message is
/// only formatted when the span is actually exported.
fn mark_span_error(span: &tracing::Span, err: &dyn std::fmt::Display) {
    if !span.is_disabled() {
        span.set_status(Status::error(err.to_string()));
    }
}

/// Events the trace layer sees: this crate's ERROR events. tracing-opentelemetry
/// marks the span each is logged in as failed (status ERROR) and attaches the
/// event, with its message and `error` field, to that span. Other events are
/// exported only as logs.
pub fn is_traced_event(meta: &tracing::Metadata<'_>) -> bool {
    meta.is_event() && *meta.level() == Level::ERROR && is_crate_target(meta.target())
}

/// Run `fut` inside `span` (as [`Instrument::instrument`] does) and mark the
/// span as failed if `fut` returns a server error. Errors that only reject a
/// request (a 4xx: bad input, a full group) are not failures of this service
/// and leave the span status unset.
pub fn traced<T, E, F>(span: tracing::Span, fut: F) -> Traced<F>
where
    E: actix_web::ResponseError,
    F: std::future::Future<Output = Result<T, E>>,
{
    Traced {
        inner: fut.instrument(span),
    }
}

/// The future [`traced`] returns.
///
/// A hand-written future rather than an `async` block: an `async` block would
/// hold both the moved-in future and the pinned `Instrumented` built from it,
/// doubling its size at every level of nesting (a db call that makes other
/// db calls grew from ~1.4 KB to ~5 KB). This one is exactly the size of the
/// `Instrumented` it wraps.
pub struct Traced<F> {
    inner: tracing::instrument::Instrumented<F>,
}

impl<T, E, F> std::future::Future for Traced<F>
where
    E: actix_web::ResponseError,
    F: std::future::Future<Output = Result<T, E>>,
{
    type Output = Result<T, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // SAFETY: `inner` is structurally pinned: it is never moved out of
        // `Traced`, `Traced` has no `Drop` impl, and `Traced` is `Unpin` only
        // when `Instrumented<F>` is.
        let mut inner = unsafe { self.map_unchecked_mut(|s| &mut s.inner) };
        let result = std::task::ready!(inner.as_mut().poll(cx));
        // Mark `span` itself, not `Span::current()`: entering a disabled span
        // leaves the enclosing span current, which must not be marked instead.
        if let Err(err) = &result {
            if err.status_code().is_server_error() {
                mark_span_error(inner.span(), err);
            }
        }
        std::task::Poll::Ready(result)
    }
}

/// Whether we are inside a sampled trace: the trace layer attaches an active
/// OpenTelemetry span context while a sampled span is entered. Checking that
/// (rather than "is any tracing span current") stays correct even if another
/// layer creates spans of its own. One thread-local read, no allocation.
#[inline]
pub fn in_trace() -> bool {
    opentelemetry::Context::map_current(|cx| cx.has_active_span())
}

/// `trace_sample_ratio` scaled to `u64::MAX`; 0 = tracing off.
static SAMPLE_THRESHOLD: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static RNG: Cell<u64> = Cell::new(RandomState::new().hash_one(0u64) | 1);
}

/// Target of the opt-in per-request access log.
pub const ACCESS_LOG_TARGET: &str = "server::access";

/// Set the head-sampling ratio (0.0 disables tracing). Called by [`init`].
fn set_sample_ratio(ratio: f64) {
    let ratio = if ratio.is_nan() {
        0.0
    } else {
        ratio.clamp(0.0, 1.0)
    };
    let threshold = if ratio >= 1.0 {
        u64::MAX
    } else {
        (ratio * u64::MAX as f64) as u64
    };
    SAMPLE_THRESHOLD.store(threshold, Ordering::Relaxed);
}

/// Whether trace export is on at all (`trace_sample_ratio > 0`). Used for
/// rare work that is traced on every run, such as the background jobs.
#[inline]
pub fn tracing_enabled() -> bool {
    SAMPLE_THRESHOLD.load(Ordering::Relaxed) != 0
}

/// Head-sampling decision for a new trace. A few nanoseconds: one atomic load
/// plus a thread-local xorshift.
#[inline]
pub fn should_sample() -> bool {
    let threshold = SAMPLE_THRESHOLD.load(Ordering::Relaxed);
    if threshold == 0 {
        return false;
    }
    if threshold == u64::MAX {
        return true;
    }
    RNG.with(|rng| {
        let mut x = rng.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        rng.set(x);
        x < threshold
    })
}

/// Holds the OTLP providers. Dropping it flushes and stops every exporter,
/// so buffered telemetry is delivered on every exit path of `main`, including
/// early returns with an error.
#[derive(Default)]
pub struct Telemetry {
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    logger_provider: Option<SdkLoggerProvider>,
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        // Stop creating spans for anything still running while we flush.
        set_sample_ratio(0.0);
        if let Some(p) = self.tracer_provider.take() {
            let _ = p.shutdown();
        }
        if let Some(p) = self.meter_provider.take() {
            let _ = p.shutdown();
        }
        if let Some(p) = self.logger_provider.take() {
            let _ = p.shutdown();
        }
    }
}

/// Install the global tracing subscriber (and, if enabled, OTLP exporters).
/// Must run before anything touches [`metrics()`], otherwise instruments bind
/// to the no-op meter provider.
pub fn init(config: &Config) -> Telemetry {
    let stderr_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::default().add_directive(config.logger.level.as_level().into())
    });
    // Events only: stderr never needs spans, so instrumented functions
    // create none unless a sampled trace wants them.
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(stderr_filter.and(events_only()));

    let tc = &config.telemetry;
    if !tc.enabled {
        tracing_subscriber::registry().with(stderr_layer).init();
        return Telemetry::default();
    }

    let resource = Resource::builder()
        .with_service_name(tc.service_name.clone())
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();

    let tracer_provider = build_tracer_provider(tc, resource.clone());
    let meter_provider = build_meter_provider(tc, resource.clone());
    let logger_provider = build_logger_provider(tc, resource);

    // Only this crate's spans, and only roots or spans under a (sampled) root.
    // Of events, only this crate's ERRORs (see `is_traced_event`); the rest
    // are exported as logs, not duplicated as span events.
    // The callsite filter and level hint keep every other callsite (other
    // events, other crates, DEBUG/TRACE) statically disabled for this layer;
    // without them tracing re-checks every callsite at runtime and lifts the
    // global (and `log`) max level to TRACE.
    // Safety net: child spans are already gated by `child_span!`, but a span
    // created any other way outside a trace must not become its own root.
    let trace_filter = dynamic_filter_fn(|meta, cx| {
        is_traced_event(meta)
            || meta.is_span() && (meta.target() == ROOT_TARGET || cx.lookup_current().is_some())
    })
    .with_callsite_filter(|meta| {
        if is_traced_event(meta) {
            tracing::subscriber::Interest::always()
        } else if is_exportable_span(meta) {
            // Root/parent checks need the current span, so ask per span.
            tracing::subscriber::Interest::sometimes()
        } else {
            tracing::subscriber::Interest::never()
        }
    })
    .with_max_level_hint(LevelFilter::INFO);

    let trace_layer = tracer_provider.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer(SCOPE))
            .with_location(false)
            .with_threads(false)
            .with_level(false)
            .with_target(false)
            .with_tracked_inactivity(false)
            .with_filter(trace_filter)
    });
    // Events only: enabling `server` spans here would force the registry to
    // build db.*/update_batcher.* spans for unsampled requests even though
    // nothing exports them. Log/trace correlation does not need spans here;
    // it reads the OTel context that the trace layer attaches for sampled
    // spans.
    let crate_level = tc.log_level.as_level();
    let log_filter = filter_fn(move |meta| {
        meta.is_event() && is_exported_log(meta.target(), *meta.level(), crate_level)
    })
    .with_max_level_hint(LevelFilter::from_level(crate_level.max(Level::WARN)));
    let log_layer = logger_provider.as_ref().map(|provider| {
        opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(provider)
            .with_filter(log_filter)
    });

    tracing_subscriber::registry()
        .with(stderr_layer)
        .with(trace_layer)
        .with(log_layer)
        .init();

    if let Some(provider) = &meter_provider {
        global::set_meter_provider(provider.clone());
    }
    if tracer_provider.is_some() {
        set_sample_ratio(tc.trace_sample_ratio);
    }

    tracing::info!(
        endpoint = %tc.endpoint,
        sample_ratio = tc.trace_sample_ratio,
        "telemetry export enabled"
    );

    Telemetry {
        tracer_provider,
        meter_provider,
        logger_provider,
    }
}

/// Per-layer filter that passes events and rejects spans. Combine it with a
/// level filter via `and`: its TRACE hint means "no level limit of its own",
/// so the combined hint is the other filter's; without it `and` reports no
/// hint, lifting the global max level back to TRACE.
fn events_only<S>() -> impl tracing_subscriber::layer::Filter<S> {
    filter_fn(|meta| meta.is_event()).with_max_level_hint(LevelFilter::TRACE)
}

/// Whether an event is exported as a log: this crate's (matched exactly, see
/// [`is_crate_target`]) at `crate_level`, the exporter's own never, and
/// everything else at WARN.
fn is_exported_log(target: &str, level: Level, crate_level: Level) -> bool {
    if is_crate_target(target) {
        level <= crate_level
    } else if EXPORTER_TARGETS.iter().any(|t| target.starts_with(t)) {
        false
    } else {
        level <= Level::WARN
    }
}

/// Callsites the trace layer may ever export: this crate's INFO-or-higher spans.
fn is_exportable_span(meta: &tracing::Metadata<'_>) -> bool {
    meta.is_span() && is_crate_target(meta.target()) && *meta.level() <= Level::INFO
}

fn headers(tc: &TelemetryConfig) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    if let Some(auth) = &tc.authorization {
        headers.insert("Authorization".to_owned(), auth.clone());
    }
    headers
}

fn signal_endpoint(tc: &TelemetryConfig, signal: &str) -> String {
    format!("{}/v1/{}", tc.endpoint.trim_end_matches('/'), signal)
}

/// Largest OTLP response body read back; the collector's reply is tiny.
const MAX_EXPORT_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// The OTLP exporters' HTTP client. Blocking: each exporter calls it from its
/// own background thread, never from the async runtime.
#[derive(Debug, Clone)]
struct UreqHttpClient {
    agent: ureq::Agent,
}

impl UreqHttpClient {
    fn new(timeout: Duration) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            // The exporter decides what to do with a failure status (retry
            // or drop), so hand it the response instead of an error.
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self { agent }
    }

    fn send(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let (parts, body) = request.into_parts();
        let response = self.agent.run(Request::from_parts(parts, &body[..]))?;
        let (parts, mut body) = response.into_parts();
        let body = body
            .with_config()
            .limit(MAX_EXPORT_RESPONSE_BYTES)
            .read_to_vec()?;
        Ok(Response::from_parts(parts, Bytes::from(body)))
    }
}

#[async_trait::async_trait]
impl HttpClient for UreqHttpClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        self.send(request)
    }
}

fn build_tracer_provider(tc: &TelemetryConfig, resource: Resource) -> Option<SdkTracerProvider> {
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_http_client(UreqHttpClient::new(EXPORT_TIMEOUT))
        .with_endpoint(signal_endpoint(tc, "traces"))
        .with_headers(headers(tc))
        .with_timeout(EXPORT_TIMEOUT)
        .build()
        .inspect_err(|e| eprintln!("failed to build OTLP span exporter: {e}"))
        .ok()?;
    Some(
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            // Sampling already happened in `should_sample` before the root span
            // was created; anything that reaches the SDK is kept.
            .with_sampler(Sampler::AlwaysOn)
            .with_resource(resource)
            .build(),
    )
}

fn build_meter_provider(tc: &TelemetryConfig, resource: Resource) -> Option<SdkMeterProvider> {
    let exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_http_client(UreqHttpClient::new(EXPORT_TIMEOUT))
        .with_endpoint(signal_endpoint(tc, "metrics"))
        .with_headers(headers(tc))
        .with_timeout(EXPORT_TIMEOUT)
        .build()
        .inspect_err(|e| eprintln!("failed to build OTLP metric exporter: {e}"))
        .ok()?;
    let reader = PeriodicReader::builder(exporter)
        .with_interval(Duration::from_secs(tc.metrics_interval_secs.max(5)))
        .build();
    Some(
        SdkMeterProvider::builder()
            .with_reader(reader)
            .with_resource(resource)
            .build(),
    )
}

/// Headers for the log exporter. OpenObserve routes OTLP logs to the
/// `stream-name` stream (other backends ignore it); an empty `logs_stream`
/// sends no such header.
fn log_headers(tc: &TelemetryConfig) -> HashMap<String, String> {
    let mut headers = headers(tc);
    if !tc.logs_stream.is_empty() {
        headers.insert("stream-name".to_owned(), tc.logs_stream.clone());
    }
    headers
}

fn build_logger_provider(tc: &TelemetryConfig, resource: Resource) -> Option<SdkLoggerProvider> {
    let headers = log_headers(tc);
    let exporter = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_http_client(UreqHttpClient::new(EXPORT_TIMEOUT))
        .with_endpoint(signal_endpoint(tc, "logs"))
        .with_headers(headers)
        .with_timeout(EXPORT_TIMEOUT)
        .build()
        .inspect_err(|e| eprintln!("failed to build OTLP log exporter: {e}"))
        .ok()?;
    Some(
        SdkLoggerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build(),
    )
}

/// Application instruments. Created lazily from the global meter provider,
/// so [`init`] must run first.
pub struct Metrics {
    pub http_duration: Histogram<f64>,
    pub http_active: UpDownCounter<i64>,
    pub batch_items: Histogram<u64>,
    pub batch_duration: Histogram<f64>,
    pub batch_errors: Counter<u64>,
    pub auth_cache_lookups: Counter<u64>,
    pub job_duration: Histogram<f64>,
}

const LATENCY_BUCKETS: [f64; 15] = [
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

pub fn meter() -> Meter {
    global::meter(SCOPE)
}

static METRICS: LazyLock<Metrics> = LazyLock::new(|| {
    let m = meter();
    Metrics {
        http_duration: m
            .f64_histogram("http.server.request.duration")
            .with_unit("s")
            .with_description("Duration of HTTP server requests")
            .with_boundaries(LATENCY_BUCKETS.to_vec())
            .build(),
        http_active: m
            .i64_up_down_counter("http.server.active_requests")
            .with_description("In-flight HTTP server requests")
            .build(),
        batch_items: m
            .u64_histogram("gim.update_batcher.batch.items")
            .with_description("Member updates per batch (before / after deduplication)")
            .with_boundaries(vec![
                1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0,
            ])
            .build(),
        batch_duration: m
            .f64_histogram("gim.update_batcher.batch.duration")
            .with_unit("s")
            .with_description("Time to write one batch to the database")
            .with_boundaries(LATENCY_BUCKETS.to_vec())
            .build(),
        batch_errors: m
            .u64_counter("gim.update_batcher.errors")
            .with_description("Failed batch stages")
            .build(),
        auth_cache_lookups: m
            .u64_counter("gim.auth_cache.lookups")
            .with_description("Authentication cache lookups by result")
            .build(),
        job_duration: m
            .f64_histogram("gim.job.duration")
            .with_unit("s")
            .with_description("Background job run time")
            .with_boundaries(LATENCY_BUCKETS.to_vec())
            .build(),
    }
});

pub fn metrics() -> &'static Metrics {
    &METRICS
}

/// Run one background job inside `span`: record its duration and outcome,
/// and log `failure` with the error (which marks `span` as failed) if it
/// fails.
pub async fn run_job<E: std::fmt::Display>(
    job: &'static str,
    failure: &str,
    span: tracing::Span,
    fut: impl std::future::Future<Output = Result<(), E>>,
) {
    async {
        let started = Instant::now();
        let result = fut.await;
        metrics().job_duration.record(
            started.elapsed().as_secs_f64(),
            &[
                KeyValue::new("job", job),
                KeyValue::new("outcome", if result.is_ok() { "ok" } else { "error" }),
            ],
        );
        if let Err(err) = result {
            tracing::error!(error = %err, "{failure}");
        }
    }
    .instrument(span)
    .await
}

/// Request middleware: one server span per request plus latency/in-flight
/// metrics keyed by route template (bounded cardinality). Replaces the old
/// per-request access log line.
pub async fn http_middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, Error> {
    let method = req.method().clone();
    let route = req
        .match_pattern()
        .unwrap_or_else(|| "unmatched".to_owned());

    let span = crate::root_span!(
        should_sample(),
        "http.request",
        otel.name = %format_args!("{} {}", method, route),
        otel.kind = "server",
        http.request.method = %method,
        http.route = %route,
        http.response.status_code = Empty,
    );

    // Only pay for the access-log fields when that log is enabled.
    let access = if tracing::enabled!(target: ACCESS_LOG_TARGET, Level::DEBUG) {
        Some((req.path().to_owned(), user_agent(&req)))
    } else {
        None
    };

    // Records on drop: actix drops this future when the client disconnects
    // or times out, and that request must still show up in the in-flight
    // gauge, the duration histogram and the access log.
    let mut recorder = RequestRecorder::start(method_str(&method), route, span.clone(), access);
    let result = next.call(req).instrument(span).await;

    let (status, err) = match &result {
        Ok(res) => (res.status(), res.response().error()),
        Err(err) => (err.as_response_error().status_code(), Some(err)),
    };
    // A 4xx is the client's mistake, not a failure of this service.
    if status.is_server_error() {
        let description: &dyn std::fmt::Display = match err {
            Some(err) => err,
            None => &status,
        };
        mark_span_error(&recorder.span, description);
    }
    recorder.status = Some(status);
    result
}

/// Status recorded for a request whose future was dropped before a response
/// existed (client disconnected or timed out). Follows nginx's convention.
pub const CLIENT_CLOSED_REQUEST: u16 = 499;

/// Per-request bookkeeping that runs when dropped, so completion and
/// cancellation are recorded the same way: +1 on the in-flight gauge now;
/// on drop -1, the response status, the access-log line and the duration.
struct RequestRecorder {
    started: Instant,
    method: &'static str,
    route: String,
    span: tracing::Span,
    access: Option<(String, String)>,
    /// Set once the inner service produced a response; `None` on drop means
    /// the request was cancelled.
    status: Option<actix_web::http::StatusCode>,
}

impl RequestRecorder {
    fn start(
        method: &'static str,
        route: String,
        span: tracing::Span,
        access: Option<(String, String)>,
    ) -> Self {
        metrics().http_active.add(1, &[]);
        RequestRecorder {
            started: Instant::now(),
            method,
            route,
            span,
            access,
            status: None,
        }
    }
}

impl Drop for RequestRecorder {
    fn drop(&mut self) {
        let m = metrics();
        m.http_active.add(-1, &[]);

        let status = self.status.map_or(CLIENT_CLOSED_REQUEST, |s| s.as_u16());
        self.span.record("http.response.status_code", status);

        let elapsed = self.started.elapsed();
        if let Some((path, user_agent)) = self.access.take() {
            tracing::debug!(
                target: ACCESS_LOG_TARGET,
                method = self.method,
                path = %path,
                status = status,
                duration_us = elapsed.as_micros() as u64,
                user_agent = %user_agent,
                "request",
            );
        }

        m.http_duration.record(
            elapsed.as_secs_f64(),
            &[
                KeyValue::new("http.request.method", self.method),
                KeyValue::new("http.route", std::mem::take(&mut self.route)),
                KeyValue::new("http.response.status_code", status as i64),
            ],
        );
    }
}

fn user_agent(req: &ServiceRequest) -> String {
    req.headers()
        .get(actix_web::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_owned()
}

/// Static method names, so the metric attribute does not allocate.
fn method_str(method: &actix_web::http::Method) -> &'static str {
    use actix_web::http::Method;
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::HEAD => "HEAD",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// Serve one HTTP/1.1 request on a local port with `respond`, returning
    /// the endpoint and a handle yielding (request head, request body).
    fn one_shot_server(
        respond: &'static [u8],
    ) -> (String, std::thread::JoinHandle<(String, Vec<u8>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/traces", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let len = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            writer.write_all(respond).unwrap();
            (head, body)
        });
        (endpoint, handle)
    }

    fn export_request(endpoint: &str, body: &'static [u8]) -> Request<Bytes> {
        Request::post(endpoint)
            .header("content-type", "application/x-protobuf")
            .header("authorization", "Basic abc")
            .body(Bytes::from_static(body))
            .unwrap()
    }

    #[test]
    fn ureq_client_sends_request_and_returns_response() {
        let (endpoint, server) =
            one_shot_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nx-test: yes\r\n\r\nok");
        let client = UreqHttpClient::new(Duration::from_secs(5));
        let res = client
            .send(export_request(&endpoint, b"\x0a\x01payload"))
            .unwrap();

        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["x-test"], "yes");
        assert_eq!(res.body().as_ref(), b"ok");

        let (head, body) = server.join().unwrap();
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /v1/traces http/1.1"), "{head}");
        assert!(
            head.contains("content-type: application/x-protobuf"),
            "{head}"
        );
        assert!(head.contains("authorization: basic abc"), "{head}");
        assert_eq!(body, b"\x0a\x01payload");
    }

    /// The exporter decides whether to retry from the status, so a failure
    /// status must come back as a response, not an error.
    #[test]
    fn ureq_client_returns_error_statuses_as_responses() {
        let (endpoint, server) = one_shot_server(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nRetry-After: 1\r\n\r\nbusy",
        );
        let client = UreqHttpClient::new(Duration::from_secs(5));
        let res = client.send(export_request(&endpoint, b"x")).unwrap();
        assert_eq!(res.status(), 503);
        assert_eq!(res.headers()["retry-after"], "1");
        assert_eq!(res.body().as_ref(), b"busy");
        server.join().unwrap();
    }

    #[test]
    fn ureq_client_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/logs", listener.local_addr().unwrap());
        // Accept the connection but never answer.
        let _server = std::thread::spawn(move || {
            let conn = listener.accept();
            std::thread::sleep(Duration::from_secs(5));
            drop(conn);
        });
        let client = UreqHttpClient::new(Duration::from_millis(200));
        let started = Instant::now();
        let res = client.send(export_request(&endpoint, b"x"));
        assert!(res.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn exported_logs_match_this_crate_exactly() {
        let debug = Level::DEBUG;
        assert!(is_exported_log("server", debug, debug));
        assert!(is_exported_log("server::db", debug, debug));
        // Other crates named `server*` get the default WARN, not our level.
        assert!(!is_exported_log("server_fn", debug, debug));
        assert!(is_exported_log("server_fn", Level::WARN, debug));
        assert!(!is_exported_log("serverless", Level::INFO, debug));
        // The exporter's own events are never exported.
        assert!(!is_exported_log("opentelemetry_sdk", Level::ERROR, debug));
        // The app's own HTTP client warnings are exported; during export the
        // SDK's suppressed context drops them instead.
        assert!(is_exported_log(
            "ureq::unversioned::transport",
            Level::WARN,
            debug
        ));
        assert!(!is_exported_log("rustls::conn", Level::INFO, debug));
    }

    #[test]
    fn sample_ratio_controls_sampling_and_tracing_enabled() {
        // One test: these share the process-wide threshold.
        set_sample_ratio(0.0);
        assert!(!tracing_enabled());
        assert!((0..1000).all(|_| !should_sample()));

        set_sample_ratio(1.0);
        assert!(tracing_enabled());
        assert!((0..1000).all(|_| should_sample()));

        set_sample_ratio(0.25);
        assert!(tracing_enabled());
        let hits = (0..100_000).filter(|_| should_sample()).count();
        assert!((22_000..28_000).contains(&hits), "{hits} hits for 25%");

        // Out-of-range and NaN values are clamped rather than misbehaving.
        set_sample_ratio(f64::NAN);
        assert!(!tracing_enabled());
        set_sample_ratio(7.0);
        assert!((0..1000).all(|_| should_sample()));
        set_sample_ratio(-1.0);
        assert!(!tracing_enabled());
    }

    #[test]
    fn empty_logs_stream_sends_no_stream_header() {
        let mut tc = TelemetryConfig {
            authorization: Some("Basic abc".to_owned()),
            ..TelemetryConfig::default()
        };
        assert_eq!(
            log_headers(&tc).get("stream-name").map(String::as_str),
            Some("groupironmen")
        );

        tc.logs_stream = String::new();
        let headers = log_headers(&tc);
        assert!(!headers.contains_key("stream-name"));
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Basic abc")
        );
    }

    #[test]
    fn only_this_crates_info_spans_are_exportable() {
        use tracing::callsite::Identifier;
        use tracing::field::FieldSet;
        use tracing::metadata::Kind;

        struct Cs;
        impl tracing::Callsite for Cs {
            fn set_interest(&self, _: tracing::subscriber::Interest) {}
            fn metadata(&self) -> &tracing::Metadata<'_> {
                unimplemented!()
            }
        }
        static CS: Cs = Cs;
        let meta = |target: &'static str, level, kind| {
            tracing::Metadata::new(
                "x",
                target,
                level,
                None,
                None,
                None,
                FieldSet::new(&[], Identifier(&CS)),
                kind,
            )
        };
        assert!(is_exportable_span(&meta(
            "server::db",
            Level::INFO,
            Kind::SPAN
        )));
        assert!(!is_exportable_span(&meta(
            "server::db",
            Level::DEBUG,
            Kind::SPAN
        )));
        assert!(!is_exportable_span(&meta(
            "server::db",
            Level::INFO,
            Kind::EVENT
        )));
        assert!(!is_exportable_span(&meta(
            "hyper_util::client",
            Level::INFO,
            Kind::SPAN
        )));
        assert!(is_exportable_span(&meta("server", Level::INFO, Kind::SPAN)));
        assert!(!is_exportable_span(&meta(
            "server_fn::client",
            Level::INFO,
            Kind::SPAN
        )));
        assert!(!is_traced_event(&meta(
            "server_utils",
            Level::ERROR,
            Kind::EVENT
        )));
        assert!(is_traced_event(&meta(
            "server::db",
            Level::ERROR,
            Kind::EVENT
        )));
    }
}
