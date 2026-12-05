//! `telemetry::init` against a fake OTLP/HTTP collector.
//!
//! Runs in its own test binary because it installs the global subscriber.

use server::{config::Config, telemetry};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::level_filters::LevelFilter;

#[derive(Debug, Clone)]
struct Received {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Minimal HTTP/1.1 server that records every request and answers 200.
fn fake_collector() -> (String, Arc<Mutex<Vec<Received>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let sink = sink.clone();
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let mut headers = HashMap::new();
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let len = headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    sink.lock().unwrap().push(Received {
                        path,
                        headers,
                        body,
                    });
                    writer
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                }
            });
        }
    });
    (addr, received)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[test]
fn init_filters_and_flush_on_drop() {
    let (endpoint, received) = fake_collector();
    let config: Config = basic_toml::from_str(&format!(
        r#"
[pg]
[logger]
level = "Warn"
[telemetry]
enabled = true
endpoint = "{endpoint}"
trace_sample_ratio = 1.0
metrics_interval_secs = 3600
logs_stream = ""
"#
    ))
    .unwrap();

    let telemetry = telemetry::init(&config);

    // The span filter must not lift the global max level: with stderr at WARN
    // and exported logs at INFO, nothing should ever ask for DEBUG/TRACE.
    assert_eq!(LevelFilter::current(), LevelFilter::INFO);
    assert!(log::max_level() <= log::LevelFilter::Info);

    {
        let root = tracing::info_span!(target: telemetry::ROOT_TARGET, "job.skills");
        let _root = root.enter();
        // Inside a sampled trace (here: the entered root), `child_span!` creates spans.
        assert!(telemetry::in_trace());
        let child = tracing::info_span!(target: "server::db", "db.child_span");
        let _child = child.enter();
        tracing::info!(target: "server::unauthed", "hello from test");
    }
    // An ERROR log marks the span it is logged in and is attached to it as a
    // span event.
    server::root_span!(true, "job.logged_failure").in_scope(|| {
        tracing::error!(target: "server::unauthed", error = "kaboom", "logged job failed");
    });
    // Outside a trace (an unsampled request) `child_span!` creates nothing,
    // so unsampled requests pay for no spans at all.
    assert!(!telemetry::in_trace());
    assert!(
        server::child_span!("gated_orphan", otel.kind = "client").is_disabled(),
        "a child span outside a sampled root must not be created"
    );
    // A span created some other way outside a trace is still never exported.
    tracing::info_span!(target: "server::db", "db.orphan_span").in_scope(|| {});

    // Dropping the handle (as on any exit path of main) must flush exporters.
    // The grace period is well below the batch processors' own timers (1s for
    // logs, 5s for spans), so only a flush on drop can deliver in time.
    drop(telemetry);

    let deadline = Instant::now() + Duration::from_millis(500);
    let (traces, logs) = loop {
        let got = received.lock().unwrap().clone();
        let traces: Vec<_> = got
            .iter()
            .filter(|r| r.path.ends_with("/v1/traces"))
            .cloned()
            .collect();
        let logs: Vec<_> = got
            .iter()
            .filter(|r| r.path.ends_with("/v1/logs"))
            .cloned()
            .collect();
        if (!traces.is_empty() && !logs.is_empty()) || Instant::now() > deadline {
            break (traces, logs);
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(!traces.is_empty(), "spans were not flushed on drop");
    let trace_body: Vec<u8> = traces.iter().flat_map(|r| r.body.clone()).collect();
    assert!(contains(&trace_body, "job.skills"));
    assert!(contains(&trace_body, "db.child_span"));
    assert!(!contains(&trace_body, "db.orphan_span"));
    assert!(
        contains(&trace_body, "logged job failed") && contains(&trace_body, "kaboom"),
        "an ERROR log must be attached to its span"
    );
    assert!(
        !contains(&trace_body, "hello from test"),
        "non-ERROR events are exported only as logs"
    );

    assert!(!logs.is_empty(), "logs were not flushed on drop");
    assert!(logs.iter().any(|r| contains(&r.body, "hello from test")));
    assert!(
        logs.iter().all(|r| !r.headers.contains_key("stream-name")),
        "empty logs_stream must not send a stream-name header"
    );
}
