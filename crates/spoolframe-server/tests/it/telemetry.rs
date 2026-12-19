//! OTLP export (P3-14) against in-process stand-in collectors: one over
//! HTTP/protobuf, one over gRPC, and one that never answers. Nothing here
//! reaches a real collector.

use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::Span;
use spoolframe_protocol::resource::{ResourceRequest, ResourceResponse};
use spoolframe_protocol::{MediaRead, PlaybackHandle, Reply, Request, Response, SessionId};
use spoolframe_server::metrics::Metrics;
use spoolframe_server::network::ServerName;
use spoolframe_server::telemetry::{
    Config, OtelLayer, Protocol, Sampling, Signal, Swap, Telemetry, Timings, Tracer, spans_layer,
};
use spoolframe_telemetry::testing::Collector;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::support::{self, ServerOptions, TestClient, TestServer};

fn timings() -> Timings {
    Timings {
        queue: 64,
        batch: 16,
        flush_every: Duration::from_millis(100),
        metrics_every: Duration::from_millis(200),
        export_timeout: Duration::from_secs(2),
        warn_every: Duration::from_secs(60),
    }
}

/// An export for a server called Den, and the subscriber it sends from,
/// as the server's is made: used on the test's thread only, so nothing
/// else is exported.
fn telemetry(
    metrics: Arc<Metrics>,
    timings: Timings,
) -> (Telemetry, impl tracing::Subscriber + Send + Sync) {
    let (slot, handle) = tracing_subscriber::reload::Layer::new(None::<OtelLayer>);
    // Gone with the test's subscriber, once it has done its part.
    let swap: Swap = Box::new(move |layer| {
        let _ = handle.reload(layer);
    });
    let tracer = Tracer::default();
    let subscriber = tracing_subscriber::registry()
        .with(slot)
        .with(spans_layer(&tracer));
    let telemetry = Telemetry::with_timings(
        swap,
        tracer,
        metrics,
        ServerName::new("Den"),
        "f00dfeed".into(),
        timings,
    );
    (telemetry, subscriber)
}

fn settings(endpoint: String, protocol: Protocol) -> Config {
    Config {
        endpoint,
        protocol,
        headers: vec![("x-scope-orgid".into(), "home".into())],
        traces: true,
        metrics: true,
        logs: true,
        sampling: Sampling::ParentBasedAlwaysOn,
    }
}

/// A playback start's span, and a warning in it. As the server's own:
/// another crate's span is not exported.
fn activity() {
    let span = tracing::info_span!(
        target: "spoolframe_server::client",
        "client request",
        request = "StartPlayback"
    );
    span.in_scope(|| tracing::warn!(server = "plex", "Plex server unavailable"));
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let within = Duration::from_secs(20);
    tokio::time::timeout(within, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not within {within:?}: {what}"));
}

/// The resource's attributes, as strings.
fn attributes(resource: Option<&Resource>) -> Vec<(String, String)> {
    let mut found: Vec<_> = resource
        .expect("a resource")
        .attributes
        .iter()
        .filter_map(|kv| match kv.value.as_ref()?.value.as_ref()? {
            any_value::Value::StringValue(s) => Some((kv.key.clone(), s.clone())),
            _ => None,
        })
        .collect();
    found.sort();
    found
}

fn expected_resource() -> Vec<(String, String)> {
    let mut expected = vec![
        ("service.name".to_owned(), "spoolframe-server".to_owned()),
        (
            "service.version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        ),
        (
            "spoolframe.server.endpoint_id".to_owned(),
            "f00dfeed".to_owned(),
        ),
        ("spoolframe.server.name".to_owned(), "Den".to_owned()),
    ];
    expected.sort();
    expected
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spans_metrics_and_logs_reach_an_http_collector_with_the_resource() {
    let collector = Collector::http().await;
    let metrics = Arc::new(Metrics::default());
    let (telemetry, subscriber) = telemetry(metrics, timings());
    telemetry.apply(Some(settings(collector.endpoint(), Protocol::Http)));
    tracing::subscriber::with_default(subscriber, activity);
    telemetry.flush().await;
    until("a span, a log record and metrics arrive", || {
        !collector.traces().is_empty()
            && !collector.logs().is_empty()
            && !collector.metrics().is_empty()
    })
    .await;

    let traces = collector.traces();
    let spans = &traces[0].resource_spans[0];
    assert_eq!(attributes(spans.resource.as_ref()), expected_resource());
    let names: Vec<_> = spans
        .scope_spans
        .iter()
        .flat_map(|s| &s.spans)
        .map(|s| s.name.as_str())
        .collect();
    assert!(names.contains(&"client request"), "{names:?}");

    let logs = collector.logs();
    let records = &logs[0].resource_logs[0];
    assert_eq!(attributes(records.resource.as_ref()), expected_resource());
    let bodies: Vec<_> = records
        .scope_logs
        .iter()
        .flat_map(|s| &s.log_records)
        .filter_map(|r| match r.body.as_ref()?.value.as_ref()? {
            any_value::Value::StringValue(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(bodies.contains(&"Plex server unavailable"), "{bodies:?}");

    let exported = collector.metrics();
    let resource_metrics = &exported[0].resource_metrics[0];
    assert_eq!(
        attributes(resource_metrics.resource.as_ref()),
        expected_resource()
    );
    let names: Vec<_> = resource_metrics
        .scope_metrics
        .iter()
        .flat_map(|s| &s.metrics)
        .map(|m| m.name.as_str())
        .collect();
    for name in [
        "spoolframe_process_uptime_seconds",
        "spoolframe_process_memory_bytes",
        "spoolframe_cache_memory_bytes",
        "spoolframe_cache_disk_bytes",
        "spoolframe_cache_requests",
        "spoolframe_cache_evictions",
        "spoolframe_plex_replies_invalidated",
        // A counter goes without `_total`, which Prometheus adds back.
        "spoolframe_playbacks_started",
        "spoolframe_telemetry_dropped",
    ] {
        assert!(names.contains(&name), "{name} not in {names:?}");
    }
    let (_, status) = telemetry.status().unwrap();
    assert!(status.last_export_at.is_some());
    assert_eq!((status.dropped, status.last_error), (0, None));
    telemetry.shutdown().await;
    assert!(telemetry.status().is_none());
}

/// PX-09 finding 20: the setup code takes over a server with no users
/// yet, so it is never sent to the collector, where whoever reads the
/// logs would see it. It stays in the server's own log.
/// A histogram goes out as one, with the bounds `/metrics` has, so the
/// collector can tell a p95 and not only a mean.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plex_request_s_time_is_exported_as_a_histogram_with_buckets() {
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    use spoolframe_server::catalog::{Composite, LiveCatalog};

    let collector = Collector::http().await;
    let metrics = Arc::new(Metrics::default());
    // Nothing listens there: the request fails at once, and is timed.
    let plex =
        spoolframe_plex::PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
    let live = Arc::new(LiveCatalog::new(Some(Arc::new(Composite::single(
        "Tower", plex,
    )))));
    metrics.observe_catalog(live.clone());
    let (telemetry, _subscriber) = telemetry(metrics, timings());
    telemetry.apply(Some(Config {
        traces: false,
        logs: false,
        ..settings(collector.endpoint(), Protocol::Http)
    }));
    let _ = live.plex().unwrap().server_name().await;

    let histogram = || {
        collector.metrics().iter().rev().find_map(|request| {
            request
                .resource_metrics
                .iter()
                .flat_map(|r| &r.scope_metrics)
                .flat_map(|s| &s.metrics)
                .find(|m| m.name == "spoolframe_plex_request_duration_seconds")
                .and_then(|m| match &m.data {
                    Some(Data::Histogram(h)) => Some(h.clone()),
                    _ => None,
                })
        })
    };
    until("the histogram arrives", || {
        histogram().is_some_and(|h| !h.data_points.is_empty())
    })
    .await;
    let names: Vec<_> = collector
        .metrics()
        .iter()
        .flat_map(|r| &r.resource_metrics)
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .map(|m| m.name.clone())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.ends_with("_sum") || n.ends_with("_count")),
        "{names:?}"
    );
    let point = histogram().unwrap().data_points[0].clone();
    assert_eq!(point.count, 1);
    assert_eq!(
        point.explicit_bounds,
        spoolframe_plex::stats::LATENCY_BUCKETS
    );
    assert_eq!(point.bucket_counts.len(), point.explicit_bounds.len() + 1);
    let server: Vec<_> = point
        .attributes
        .iter()
        .map(|kv| (kv.key.as_str(), format!("{:?}", kv.value)))
        .collect();
    assert_eq!(server.len(), 1, "{server:?}");
    assert_eq!(server[0].0, "server");
    assert!(server[0].1.contains("\"plex\""), "{server:?}");
    telemetry.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_setup_code_is_never_exported() {
    let collector = Collector::http().await;
    let (telemetry, subscriber) = telemetry(Arc::new(Metrics::default()), timings());
    telemetry.apply(Some(settings(collector.endpoint(), Protocol::Http)));
    let code = spoolframe_server::admin::SetupCode::generate().unwrap();
    tracing::subscriber::with_default(subscriber, || {
        spoolframe_server::admin::log_setup_code(&["http://127.0.0.1:7421/".into()], &code);
        activity();
    });
    telemetry.flush().await;
    until("the warning after it arrives", || {
        !collector.logs().is_empty()
    })
    .await;
    let logs = format!("{:?}", collector.logs());
    assert!(logs.contains("Plex server unavailable"), "{logs}");
    assert!(!logs.contains(&code.to_string()), "{logs}");
    assert!(!logs.contains("setup code"), "{logs}");
    telemetry.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spans_reach_a_grpc_collector() {
    let collector = Collector::grpc().await;
    let (telemetry, subscriber) = telemetry(Arc::new(Metrics::default()), timings());
    telemetry.apply(Some(Config {
        metrics: false,
        logs: false,
        ..settings(collector.endpoint(), Protocol::Grpc)
    }));
    tracing::subscriber::with_default(subscriber, activity);
    telemetry.flush().await;
    until("a span arrives", || !collector.traces().is_empty()).await;
    let traces = collector.traces();
    assert_eq!(
        attributes(traces[0].resource_spans[0].resource.as_ref()),
        expected_resource()
    );
    telemetry.shutdown().await;
}

/// A collector that never answers costs a request nothing: records are
/// queued without waiting, dropped when the queue is full, and counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collector_that_never_answers_slows_nothing_and_drops_are_counted() {
    let collector = Collector::silent().await;
    let metrics = Arc::new(Metrics::default());
    let (telemetry, subscriber) = telemetry(
        metrics.clone(),
        Timings {
            queue: 4,
            batch: 2,
            ..timings()
        },
    );
    telemetry.apply(Some(Config {
        metrics: false,
        ..settings(collector.endpoint(), Protocol::Http)
    }));
    let started = Instant::now();
    tracing::subscriber::with_default(subscriber, || {
        for _ in 0..200 {
            activity();
        }
    });
    // Far under one export's timeout: nothing waited on the collector.
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert!(metrics.telemetry_dropped_count(Signal::Traces) > 0);
    assert!(metrics.telemetry_dropped_count(Signal::Logs) > 0);
    let (_, status) = telemetry.status().unwrap();
    assert!(status.dropped > 0 && status.dropping_since.is_some());
    until("the export times out and says so", || {
        telemetry.status().unwrap().1.last_error.is_some()
    })
    .await;
    let families = metrics.families();
    let failures = families
        .iter()
        .find(|f| f.name == "spoolframe_telemetry_export_failures_total")
        .unwrap();
    assert!(failures.total() > 0.0);
}

/// The value of attribute `key`, as text.
fn attribute(attributes: &[KeyValue], key: &str) -> Option<String> {
    let value = attributes.iter().find(|kv| kv.key == key)?.value.as_ref()?;
    match value.value.as_ref()? {
        any_value::Value::StringValue(s) => Some(s.clone()),
        any_value::Value::IntValue(i) => Some(i.to_string()),
        any_value::Value::BoolValue(b) => Some(b.to_string()),
        any_value::Value::DoubleValue(d) => Some(d.to_string()),
        _ => None,
    }
}

/// The spans called `name`.
fn named<'a>(spans: &'a [Span], name: &str) -> Vec<&'a Span> {
    spans.iter().filter(|s| s.name == name).collect()
}

/// The `client request` span of request type `request`.
fn request<'a>(spans: &'a [Span], request: &str) -> &'a Span {
    named(spans, "client request")
        .into_iter()
        .find(|s| attribute(&s.attributes, "request").as_deref() == Some(request))
        .unwrap_or_else(|| panic!("no {request} request in {:?}", names(spans)))
}

fn names(spans: &[Span]) -> Vec<&str> {
    spans.iter().map(|s| s.name.as_str()).collect()
}

/// A span the server opens inside a library's is a root, with a duration.
/// iroh's socket span stays open as long as the endpoint does, so Tempo
/// never got it, and the traces of its `poll_send` spans, every few
/// seconds, had no root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_server_s_own_spans_are_exported_and_each_has_its_root() {
    let collector = Collector::http().await;
    let (telemetry, subscriber) = telemetry(Arc::new(Metrics::default()), timings());
    telemetry.apply(Some(Config {
        metrics: false,
        logs: false,
        ..settings(collector.endpoint(), Protocol::Http)
    }));
    tracing::subscriber::with_default(subscriber, || {
        let socket = tracing::info_span!(target: "iroh::socket::transports", "poll_send");
        socket.in_scope(activity);
    });
    telemetry.flush().await;
    until("a span arrives", || !collector.spans().is_empty()).await;
    let spans = collector.spans();
    assert_eq!(names(&spans), ["client request"]);
    let request = &spans[0];
    assert!(request.parent_span_id.is_empty(), "{request:?}");
    assert!(
        request.end_time_unix_nano > request.start_time_unix_nano,
        "{request:?}"
    );
    // Its warning is a log record, not an event of the span.
    assert!(request.events.is_empty(), "{request:?}");
    telemetry.shutdown().await;
}

/// A server whose spans go to a stand-in collector. Its subscriber is the
/// test thread's, and a `#[tokio::test]` runs the server's tasks on that
/// thread; so, as a log capture, only in a test run [`support::alone`].
struct Traced {
    server: TestServer,
    telemetry: Telemetry,
    collector: Collector,
    _subscriber: tracing::subscriber::DefaultGuard,
}

impl Traced {
    async fn start(test: &str) -> Self {
        Self::start_with(test, ServerOptions::default()).await
    }

    async fn start_with(test: &str, options: ServerOptions) -> Self {
        let collector = Collector::http().await;
        let (telemetry, subscriber) = telemetry(Arc::new(Metrics::default()), timings());
        let subscriber = tracing::subscriber::set_default(subscriber);
        telemetry.apply(Some(Config {
            metrics: false,
            ..settings(collector.endpoint(), Protocol::Http)
        }));
        let server = TestServer::start_with(support::fresh_dir(test).await, options).await;
        Self {
            server,
            telemetry,
            collector,
            _subscriber: subscriber,
        }
    }

    /// Alice, signed in on a client that plays the stand-in MKV.
    async fn alice(&self) -> (TestClient, SessionId) {
        self.alice_on(support::mkv_capabilities()).await
    }

    /// Alice, signed in on a client that plays what `capabilities` say.
    async fn alice_on(
        &self,
        capabilities: spoolframe_types::ClientCapabilities,
    ) -> (TestClient, SessionId) {
        self.server.add_user("alice", "correct horse", None).await;
        let client = self.server.client().await;
        client.hello_with(None, Some(capabilities)).await;
        let session = client.login("alice", "correct horse").await;
        (client, session)
    }

    /// Every span exported so far, once what was queued has gone.
    async fn spans(&self) -> Vec<Span> {
        self.telemetry.flush().await;
        self.collector.spans()
    }

    /// Every span exported, once there is a `client request` span of each
    /// of `requests` types: a request's span ends after its reply is
    /// written, so the client may have the reply first.
    async fn spans_after(&self, requests: &[&str]) -> Vec<Span> {
        let what = format!("the spans of {requests:?}");
        self.until_spans(&what, |spans| {
            requests.iter().all(|wanted| {
                named(spans, "client request")
                    .iter()
                    .any(|s| attribute(&s.attributes, "request").as_deref() == Some(*wanted))
            })
        })
        .await;
        self.spans().await
    }

    /// Wait until the spans exported are `what`: a span that ends after
    /// its client has its answer (a stream waits for the client to have
    /// it all) may not have ended yet.
    async fn until_spans(&self, what: &str, done: impl Fn(&[Span]) -> bool) {
        until(what, || done(&self.collector.spans())).await;
    }
}

async fn start_playback(client: &TestClient, session: &SessionId) -> PlaybackHandle {
    let started = client
        .call(
            Some(session),
            Request::StartPlayback {
                id: support::movie().id().clone(),
                selection: None,
                start_ms: None,
                bitmap: Default::default(),
                quality: Default::default(),
                display: None,
                capabilities: None,
                onward_share: None,
                source: None,
            },
        )
        .await;
    match started {
        Response::Ok(Reply::PlaybackStarted { handle, .. }) => handle,
        other => panic!("playback did not start: {other:?}"),
    }
}

/// A request that changes something runs in a task of its own: what it
/// does is in its request's trace all the same, not a trace of its own.
/// Its log lines say which span they were logged in, and are not events
/// of the span: they name the user and the device.
#[tokio::test]
async fn what_a_mutation_does_is_in_its_request_s_span() {
    if !support::alone("telemetry::what_a_mutation_does_is_in_its_request_s_span") {
        return;
    }
    let traced = Traced::start("trace-mutation").await;
    traced.server.write_media(4096);
    let (client, session) = traced.alice().await;
    start_playback(&client, &session).await;
    let spans = traced.spans_after(&["start_playback"]).await;
    let start = request(&spans, "start_playback");
    assert!(start.events.is_empty(), "{:?}", start.events);
    // Logs go out in batches of their own, apart from the spans: an
    // earlier batch (the sign-in's lines) may arrive before the one with
    // the playback's, so wait for that line, not for any.
    let started_line = |logs: &[ExportLogsServiceRequest]| {
        logs.iter()
            .flat_map(|r| &r.resource_logs)
            .flat_map(|r| &r.scope_logs)
            .flat_map(|s| &s.log_records)
            .find(|r| {
                matches!(
                    r.body.as_ref().and_then(|b| b.value.as_ref()),
                    Some(any_value::Value::StringValue(s)) if s == "playback started"
                )
            })
            .cloned()
    };
    until("the playback's log line arrives", || {
        started_line(&traced.collector.logs()).is_some()
    })
    .await;
    let started = started_line(&traced.collector.logs()).expect("the playback's log line");
    assert_eq!(
        (&started.trace_id, &started.span_id),
        (&start.trace_id, &start.span_id)
    );
}

/// A re-plan's log line says how it is delivered, as a start's does, so
/// a switch to a conversion can be read from the log.
#[tokio::test]
async fn a_change_of_quality_logs_its_delivery() {
    if !support::alone("telemetry::a_change_of_quality_logs_its_delivery") {
        return;
    }
    use spoolframe_types::{AudioCodec, ClientCapabilities, Container, Delivery};

    let traced = Traced::start_with(
        "trace-replan-delivery",
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    traced.server.generate_media(4, "libx264", "aac");
    let (client, session) = traced
        .alice_on(ClientCapabilities {
            audio: [AudioCodec::Aac].into(),
            containers: [Container::Matroska, Container::Mp4].into(),
            delivery: vec![Delivery::Range, Delivery::Progressive],
            ..support::hls_capabilities()
        })
        .await;
    let handle = start_playback(&client, &session).await;
    let changed = client
        .call(
            Some(&session),
            Request::ChangeQuality {
                handle,
                quality: spoolframe_protocol::Quality::Bitrate {
                    max_bitrate: 200_000,
                },
                bitmap: Default::default(),
                position_ms: 0,
                display: None,
                onward_share: None,
            },
        )
        .await;
    assert!(
        matches!(changed, Response::Ok(Reply::PlaybackChanged { .. })),
        "{changed:?}"
    );
    let planned_line = |logs: &[ExportLogsServiceRequest]| {
        logs.iter()
            .flat_map(|r| &r.resource_logs)
            .flat_map(|r| &r.scope_logs)
            .flat_map(|s| &s.log_records)
            .find(|r| {
                matches!(
                    r.body.as_ref().and_then(|b| b.value.as_ref()),
                    Some(any_value::Value::StringValue(s))
                        if s == "playback planned again for its quality"
                )
            })
            .cloned()
    };
    until("the re-plan's log line arrives", || {
        planned_line(&traced.collector.logs()).is_some()
    })
    .await;
    let planned = planned_line(&traced.collector.logs()).expect("the re-plan's log line");
    assert_eq!(
        attribute(&planned.attributes, "delivery").as_deref(),
        Some("progressive"),
        "{:?}",
        planned.attributes
    );
}

/// Whether `span` is about the playback whose `playback` span is
/// `playback`: its id, and a link to that span.
fn about(span: &Span, playback: &Span) -> bool {
    attribute(&span.attributes, "playback.id") == attribute(&playback.attributes, "playback.id")
        && span
            .links
            .iter()
            .any(|l| l.trace_id == playback.trace_id && l.span_id == playback.span_id)
}

/// A playback is told in Tempo by its `playback` span, a root that ends
/// as the start does, and every later request about it links to it.
#[tokio::test]
async fn a_playback_s_requests_link_to_its_start() {
    if !support::alone("telemetry::a_playback_s_requests_link_to_its_start") {
        return;
    }
    let traced = Traced::start("trace-playback").await;
    traced.server.write_media(4096);
    let (client, session) = traced.alice().await;
    let handle = start_playback(&client, &session).await;
    let reported = client
        .call(
            Some(&session),
            Request::UpdatePlaybackProgress {
                handle: handle.clone(),
                sequence: 1,
                position_ms: 1000,
            },
        )
        .await;
    assert_eq!(reported, Response::Ok(Reply::Done));
    let stopped = client
        .call(Some(&session), Request::StopPlayback { handle })
        .await;
    assert_eq!(stopped, Response::Ok(Reply::Done));

    let spans = traced
        .spans_after(&[
            "start_playback",
            "update_playback_progress",
            "stop_playback",
        ])
        .await;
    let playbacks = named(&spans, "playback");
    assert_eq!(playbacks.len(), 1, "{:?}", names(&spans));
    let playback = playbacks[0];
    assert!(playback.parent_span_id.is_empty(), "{playback:?}");
    let id = attribute(&playback.attributes, "playback.id").expect("its id");
    assert_eq!(id.len(), 8, "{id}");
    for (key, value) in [
        ("playback.plan", "direct"),
        ("playback.start_ms", "0"),
        ("outcome", "ok"),
    ] {
        assert_eq!(
            attribute(&playback.attributes, key).as_deref(),
            Some(value),
            "{key}"
        );
    }
    // The playback debug page names it so too.
    assert_eq!(traced.server.debug.playbacks.ended()[0].last.id, id);
    for request_type in [
        "start_playback",
        "update_playback_progress",
        "stop_playback",
    ] {
        assert!(
            about(request(&spans, request_type), playback),
            "{request_type}: {:?}",
            request(&spans, request_type)
        );
    }
}

/// Each read of a playback's media is a `segment read` span, about the
/// playback: what was asked, what was sent, and how it went.
#[tokio::test]
async fn a_media_read_is_a_span_about_its_playback() {
    if !support::alone("telemetry::a_media_read_is_a_span_about_its_playback") {
        return;
    }
    let traced = Traced::start("trace-read").await;
    traced.server.write_media(4096);
    let (client, session) = traced.alice().await;
    let handle = start_playback(&client, &session).await;
    let (read, bytes) = client.read(&session, &handle, 1000, 500).await;
    assert!(
        matches!(read, spoolframe_protocol::MediaReadResponse::Ok(_)),
        "{read:?}"
    );
    assert_eq!(bytes.len(), 500);
    // A read at a revision the playback is not at is refused.
    let (refused, _) = client
        .resource(&ResourceRequest::media(
            MediaRead {
                session: session.clone(),
                handle: handle.clone(),
                offset: 0,
                length: 500,
                epoch: 0,
                segment: None,
                variant: 0,
            },
            7,
            None,
        ))
        .await;
    assert!(
        matches!(refused, ResourceResponse::Error { .. }),
        "{refused:?}"
    );

    traced
        .until_spans("both reads' spans", |spans| {
            named(spans, "segment read").len() == 2
        })
        .await;
    let spans = traced.spans().await;
    let playback = named(&spans, "playback")[0];
    let reads = named(&spans, "segment read");
    assert_eq!(reads.len(), 2, "{:?}", names(&spans));
    let read = reads[0];
    assert!(about(read, playback), "{read:?}");
    for (key, value) in [
        ("read.offset", "1000"),
        ("read.length", "500"),
        ("read.bytes", "500"),
        ("conversion.epoch", "0"),
        ("outcome", "ok"),
    ] {
        assert_eq!(
            attribute(&read.attributes, key).as_deref(),
            Some(value),
            "{key}"
        );
    }
    // A range of the file, not a segment.
    assert_eq!(attribute(&read.attributes, "segment.index"), None);
    assert!(about(reads[1], playback), "{:?}", reads[1]);
    assert_eq!(
        attribute(&reads[1].attributes, "outcome").as_deref(),
        Some("revision_conflict")
    );
}

/// `bytes` as lowercase hex, as a traceparent writes ids.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `segment read` spans exported, as (trace id, parent span id).
fn read_parents(spans: &[Span]) -> Vec<(String, String)> {
    named(spans, "segment read")
        .into_iter()
        .map(|s| (hex(&s.trace_id), hex(&s.parent_span_id)))
        .collect()
}

/// The app's trace a test read names, and its parent span: one per read.
const READ_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

fn read_traceparent(span_id: &str) -> String {
    format!("00-{READ_TRACE}-{span_id}-01")
}

/// A read of a direct play's file that names the app's span
/// (`ResourceRequest::Media.trace`) is that span's child, and still about
/// its playback. A read that names none, or a value that is not a
/// traceparent, is answered all the same, and its span is a root.
#[tokio::test]
async fn a_direct_read_is_a_child_of_the_span_its_app_names() {
    if !support::alone("telemetry::a_direct_read_is_a_child_of_the_span_its_app_names") {
        return;
    }
    let traced = Traced::start("trace-read-parent").await;
    traced.server.write_media(4096);
    let (client, session) = traced.alice().await;
    let handle = start_playback(&client, &session).await;
    let named_span = read_traceparent("00f067aa0ba902b7");
    for trace in [
        Some(named_span.as_str()),
        None,
        Some("00-not-a-traceparent"),
    ] {
        let (read, bytes) = client
            .media_in(
                MediaRead {
                    session: session.clone(),
                    handle: handle.clone(),
                    offset: 1000,
                    length: 500,
                    epoch: 0,
                    segment: None,
                    variant: 0,
                },
                trace,
            )
            .await;
        assert!(
            matches!(read, spoolframe_protocol::MediaReadResponse::Ok(_)),
            "{trace:?}: {read:?}"
        );
        assert_eq!(bytes.len(), 500, "{trace:?}");
    }

    traced
        .until_spans("the three reads' spans", |spans| {
            named(spans, "segment read").len() == 3
        })
        .await;
    let spans = traced.spans().await;
    let playback = named(&spans, "playback")[0];
    for read in named(&spans, "segment read") {
        assert!(about(read, playback), "{read:?}");
    }
    let parents = read_parents(&spans);
    assert!(
        parents.contains(&(READ_TRACE.to_owned(), "00f067aa0ba902b7".to_owned())),
        "the read is the app's span's child: {parents:?}"
    );
    assert_eq!(
        parents
            .iter()
            .filter(|(trace, parent)| trace != READ_TRACE && parent.is_empty())
            .count(),
        2,
        "no trace, or not a traceparent, leaves a root: {parents:?}"
    );
}

/// A read of a conversion's output names the app's span as a direct read
/// does: a progressive conversion's output, and an HLS segment over QUIC.
/// Real ffmpeg, on generated media whose AC-3 each device has converted.
#[tokio::test]
async fn a_converted_read_is_a_child_of_the_span_its_app_names() {
    if !support::alone("telemetry::a_converted_read_is_a_child_of_the_span_its_app_names") {
        return;
    }
    let traced = Traced::start_with(
        "trace-converted-parent",
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    traced.server.generate_media(20, "libx264", "ac3");
    let (desktop, desktop_session) = traced.alice_on(support::progressive_capabilities()).await;
    let phone = traced.server.client().await;
    phone
        .hello_with(None, Some(support::hls_capabilities()))
        .await;
    let phone_session = phone.login("alice", "correct horse").await;
    let reads = [
        (&desktop, &desktop_session, None, "1111111111111111"),
        (&phone, &phone_session, Some(1), "2222222222222222"),
    ];
    for (client, session, segment, span_id) in reads {
        let handle = start_playback(client, session).await;
        let (read, bytes) = client
            .media_in(
                MediaRead {
                    session: session.clone(),
                    handle,
                    offset: 0,
                    length: 4096,
                    epoch: 0,
                    segment,
                    variant: 0,
                },
                Some(&read_traceparent(span_id)),
            )
            .await;
        assert!(
            matches!(read, spoolframe_protocol::MediaReadResponse::Ok(_)),
            "{segment:?}: {read:?}"
        );
        assert!(!bytes.is_empty(), "{segment:?}");
    }

    traced
        .until_spans("both reads' spans", |spans| {
            named(spans, "segment read").len() >= 2
        })
        .await;
    let spans = traced.spans().await;
    let parents = read_parents(&spans);
    for (_, _, segment, span_id) in reads {
        assert!(
            parents.contains(&(READ_TRACE.to_owned(), span_id.to_owned())),
            "the read of {segment:?} is the app's span's child: {parents:?}"
        );
    }
}

/// The names of `span`'s events.
fn events(span: &Span) -> Vec<&str> {
    span.events.iter().map(|e| e.name.as_str()).collect()
}

/// Each ffmpeg run of a conversion is a `conversion` span, from its spawn
/// to its exit or its kill: one replaced at a seek says where to, and the
/// server's stop ends the one running. Real ffmpeg, on generated media
/// whose AC-3 an Apple-like device has converted.
#[tokio::test]
async fn each_ffmpeg_run_is_a_conversion_span_ended_by_its_exit_or_kill() {
    if !support::alone("telemetry::each_ffmpeg_run_is_a_conversion_span_ended_by_its_exit_or_kill")
    {
        return;
    }
    let traced = Traced::start_with(
        "trace-conversion",
        ServerOptions {
            real_media: true,
            read_ahead: Duration::from_secs(2),
            ..ServerOptions::default()
        },
    )
    .await;
    traced.server.generate_media(60, "libx264", "ac3");
    let (client, session) = traced.alice_on(support::hls_capabilities()).await;
    let handle = start_playback(&client, &session).await;
    // Its first segment, which the read waits for.
    let (read, bytes) = client
        .media(MediaRead {
            session: session.clone(),
            handle: handle.clone(),
            offset: 0,
            length: spoolframe_protocol::MAX_READ,
            epoch: 0,
            segment: Some(1),
            variant: 0,
        })
        .await;
    assert!(
        matches!(read, spoolframe_protocol::MediaReadResponse::Ok(_)),
        "{read:?}"
    );
    assert!(!bytes.is_empty());
    let seeked = client
        .call(
            Some(&session),
            Request::SeekPlayback {
                handle: handle.clone(),
                position_ms: 30_000,
            },
        )
        .await;
    assert!(
        matches!(seeked, Response::Ok(Reply::PlaybackSeeked { .. })),
        "{seeked:?}"
    );
    // As the server does as it stops.
    traced.server.jobs.stop_all();
    traced
        .until_spans("both runs' spans", |spans| {
            named(spans, "conversion").len() == 2
        })
        .await;

    let spans = traced.spans().await;
    let playback = named(&spans, "playback")[0];
    let runs = named(&spans, "conversion");
    let run = |reason: &str| {
        *runs
            .iter()
            .find(|r| attribute(&r.attributes, "conversion.reason").as_deref() == Some(reason))
            .unwrap_or_else(|| panic!("no {reason} run in {runs:?}"))
    };
    let (first, second) = (run("start"), run("seek"));
    for span in [first, second] {
        assert!(about(span, playback), "{span:?}");
        assert!(span.parent_span_id.is_empty(), "{span:?}");
        for (key, value) in [
            ("conversion.delivery", "hls"),
            ("conversion.plan", "transcode"),
            ("conversion.load", "audio"),
            ("conversion.encoder", "copy"),
            ("conversion.hardware", "cpu"),
            ("conversion.decode", "none"),
            ("conversion.filters", "none"),
            ("outcome", "killed"),
        ] {
            assert_eq!(
                attribute(&span.attributes, key).as_deref(),
                Some(value),
                "{key}: {span:?}"
            );
        }
        for key in [
            "conversion.encoded_ms",
            "conversion.running_ms",
            "conversion.paused_ms",
        ] {
            assert!(
                attribute(&span.attributes, key).is_some(),
                "{key}: {span:?}"
            );
        }
    }
    assert_eq!(
        attribute(&first.attributes, "conversion.killed_by").as_deref(),
        Some("seek")
    );
    assert!(events(first).contains(&"first segment ready"), "{first:?}");
    let replaced = first
        .events
        .iter()
        .find(|e| e.name == "replaced")
        .expect("said it was replaced");
    let at: u64 = attribute(&replaced.attributes, "position_ms")
        .unwrap()
        .parse()
        .unwrap();
    assert!((25_000..=30_000).contains(&at), "{at}");
    assert_eq!(
        attribute(&second.attributes, "conversion.killed_by").as_deref(),
        Some("server_stopping")
    );
    assert_eq!(
        attribute(&second.attributes, "conversion.start_ms"),
        Some(at.to_string())
    );

    // The segment's read waited for the encode, and says so.
    let read = named(&spans, "segment read")[0];
    assert_eq!(
        attribute(&read.attributes, "segment.index").as_deref(),
        Some("1")
    );
    assert!(about(read, playback), "{read:?}");
    assert!(
        attribute(&read.attributes, "read.waited_for_encode").is_some(),
        "{read:?}"
    );
    assert!(
        attribute(&read.attributes, "read.wait_ms").is_some(),
        "{read:?}"
    );
}

/// A run that ffmpeg finishes ends its span then, with its exit code and
/// how fast it encoded, though its playback holds it on.
#[tokio::test]
async fn a_finished_run_s_span_ends_at_its_exit() {
    if !support::alone("telemetry::a_finished_run_s_span_ends_at_its_exit") {
        return;
    }
    let traced = Traced::start_with(
        "trace-conversion-exit",
        ServerOptions {
            real_media: true,
            read_ahead: Duration::from_secs(3600),
            ..ServerOptions::default()
        },
    )
    .await;
    traced.server.generate_media(8, "libx264", "ac3");
    let (client, session) = traced.alice_on(support::progressive_capabilities()).await;
    let _handle = start_playback(&client, &session).await;
    traced
        .until_spans("the run's span", |spans| {
            !named(spans, "conversion").is_empty()
        })
        .await;
    let spans = traced.spans().await;
    let run = named(&spans, "conversion")[0];
    assert_eq!(attribute(&run.attributes, "outcome").as_deref(), Some("ok"));
    assert_eq!(
        attribute(&run.attributes, "conversion.exit_code").as_deref(),
        Some("0")
    );
    assert_eq!(
        attribute(&run.attributes, "conversion.delivery").as_deref(),
        Some("progressive")
    );
    let exited = run
        .events
        .iter()
        .find(|e| e.name == "exited")
        .expect("its exit");
    assert_eq!(
        attribute(&exited.attributes, "exit_code").as_deref(),
        Some("0")
    );
    assert!(events(run).contains(&"first segment ready"), "{run:?}");
    let speed: f64 = attribute(&run.attributes, "conversion.speed")
        .expect("its speed")
        .parse()
        .unwrap();
    assert!(speed > 0.0, "{speed}");
}

/// A `client request` says how it went, the path its connection takes and
/// what kind of app asked, and never whose session it was nor what it
/// asked for (P3-14).
#[tokio::test]
async fn a_client_request_says_how_it_went_and_from_what_never_who() {
    if !support::alone("telemetry::a_client_request_says_how_it_went_and_from_what_never_who") {
        return;
    }
    let traced = Traced::start("trace-request").await;
    traced.server.write_media(4096);
    let (client, session) = traced.alice().await;
    let handle = start_playback(&client, &session).await;
    // One that fails: a seek in a playback with no conversion.
    let seeked = client
        .call(
            Some(&session),
            Request::SeekPlayback {
                handle: handle.clone(),
                position_ms: 987_654_321,
            },
        )
        .await;
    assert!(matches!(seeked, Response::Err(_)), "{seeked:?}");

    let spans = traced
        .spans_after(&["hello", "start_playback", "seek_playback"])
        .await;
    let start = request(&spans, "start_playback");
    for (key, value) in [
        ("outcome", "ok"),
        ("client.platform", "linux"),
        ("client.name", "test"),
        (
            "protocol.version",
            &spoolframe_protocol::PROTOCOL_VERSION.to_string(),
        ),
    ] {
        assert_eq!(
            attribute(&start.attributes, key).as_deref(),
            Some(value),
            "{key}: {start:?}"
        );
    }
    let path = attribute(&start.attributes, "connection.path").expect("its path");
    assert!(
        ["lan", "direct", "relay", "unknown"].contains(&path.as_str()),
        "{path}"
    );
    // Its Hello's span says what said it, once it has.
    assert_eq!(
        attribute(&request(&spans, "hello").attributes, "client.platform").as_deref(),
        Some("linux")
    );
    assert_eq!(
        attribute(&request(&spans, "seek_playback").attributes, "outcome").as_deref(),
        Some("not_found")
    );
    // Nothing exported names the user, the session, the handle or what was
    // asked.
    let exported = format!("{spans:?}");
    for secret in [
        session.expose(),
        handle.as_str(),
        "alice",
        "correct horse",
        "987654321",
    ] {
        assert!(!exported.contains(secret), "{secret} in {exported}");
    }
}

/// A request that reads the catalog says on its span whether the kept
/// replies had what it read: the first read of an item asks Plex, the
/// next finds it kept. No span is made for the read itself.
#[tokio::test]
async fn a_catalog_read_says_whether_the_kept_replies_had_it() {
    if !support::alone("telemetry::a_catalog_read_says_whether_the_kept_replies_had_it") {
        return;
    }
    use spoolframe_plex::PlexCatalog;
    use spoolframe_server::catalog::{Composite, LiveCatalog};
    use spoolframe_types::{MediaId, MediaKind, Namespace};
    let pms = crate::watch::pms_with_a_show().await;
    let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
    let live = LiveCatalog::new(Some(Arc::new(Composite::single("fulcrum-ng", plex))));
    let traced = Traced::start_with(
        "trace-cache-hit",
        ServerOptions {
            catalog: Some(Arc::new(live)),
            ..ServerOptions::default()
        },
    )
    .await;
    let (client, session) = traced.alice().await;
    let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "211").unwrap();
    for _ in 0..2 {
        let read = client
            .call(
                Some(&session),
                Request::Item {
                    id: episode.clone(),
                },
            )
            .await;
        assert!(matches!(read, Response::Ok(Reply::Item { .. })), "{read:?}");
    }
    traced
        .until_spans("both item requests", |spans| {
            named(spans, "client request")
                .iter()
                .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("item"))
                .count()
                == 2
        })
        .await;
    let spans = traced.spans().await;
    let hits: Vec<_> = named(&spans, "client request")
        .into_iter()
        .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("item"))
        .map(|s| attribute(&s.attributes, "cache.hit"))
        .collect();
    assert_eq!(hits, [Some("false".into()), Some("true".into())]);
    assert!(named(&spans, "cache read").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_endpoint_nothing_is_exported_and_turning_it_off_stops_it() {
    let collector = Collector::http().await;
    let (telemetry, subscriber) = telemetry(Arc::new(Metrics::default()), timings());
    let dispatch = tracing::Dispatch::new(subscriber);
    telemetry.apply(None);
    assert!(telemetry.status().is_none());
    tracing::dispatcher::with_default(&dispatch, activity);
    // On, then off again: a live setting both ways.
    telemetry.apply(Some(settings(collector.endpoint(), Protocol::Http)));
    telemetry.apply(None);
    tracing::dispatcher::with_default(&dispatch, activity);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(collector.traces().is_empty());
    assert!(collector.logs().is_empty());
}

/// A request that names the app's span (`RpcRequest::trace`) is that
/// span's child: one trace from the app to the server. An app's
/// unsampled flag does not turn the server's span off, and a value that
/// is not a traceparent leaves the request a root of its own.
#[tokio::test]
async fn a_client_request_is_a_child_of_the_span_its_app_names() {
    if !support::alone("telemetry::a_client_request_is_a_child_of_the_span_its_app_names") {
        return;
    }
    let traced = Traced::start("trace-parent").await;
    let client = traced.server.client().await;
    client.hello_with(None, None).await;
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let ping = |trace: &str| spoolframe_protocol::rpc::RpcRequest {
        envelope: spoolframe_protocol::RequestEnvelope {
            session: None,
            request: Request::Ping,
        },
        operation: None,
        expected_revision: None,
        trace: Some(trace.to_owned()),
    };
    let sampled = format!("00-{trace_id}-00f067aa0ba902b7-01");
    let unsampled = format!("00-{trace_id}-1111111111111111-00");
    for trace in [sampled.as_str(), unsampled.as_str(), "00-not-a-traceparent"] {
        let answered = client.wire(&ping(trace)).await.reply.response;
        assert!(matches!(answered, Response::Ok(_)), "{answered:?}");
    }

    traced
        .until_spans("the three pings' spans", |spans| {
            named(spans, "client request")
                .iter()
                .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("ping"))
                .count()
                == 3
        })
        .await;
    let spans = traced.spans().await;
    let pings = named(&spans, "client request")
        .into_iter()
        .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("ping"))
        .collect::<Vec<_>>();
    assert_eq!(pings.len(), 3, "{pings:?}");
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let parents: Vec<(String, String)> = pings
        .iter()
        .map(|s| (hex(&s.trace_id), hex(&s.parent_span_id)))
        .collect();
    assert!(
        parents.contains(&(trace_id.to_owned(), "00f067aa0ba902b7".to_owned())),
        "{parents:?}"
    );
    assert!(
        parents.contains(&(trace_id.to_owned(), "1111111111111111".to_owned())),
        "the app's unsampled flag still exports the server's span: {parents:?}"
    );
    assert!(
        parents
            .iter()
            .any(|(trace, parent)| trace != trace_id && parent.is_empty()),
        "a malformed traceparent leaves a root: {parents:?}"
    );
}

/// The SDK sends the trace its app's source gives (`ClientOptions::trace`)
/// with each request and each media read, so the server's span of it is
/// the app's span's child; with no source, it sends none.
#[tokio::test]
async fn the_sdk_sends_its_app_s_trace() {
    if !support::alone("telemetry::the_sdk_sends_its_app_s_trace") {
        return;
    }
    use spoolframe_client_sdk::{ClientOptions, MemoryStorage, TraceParent, TraceSource};
    let traced = Traced::start("trace-sdk").await;
    traced.server.write_media(4096);
    traced.server.add_user("alice", "correct horse", None).await;
    let parent = TraceParent {
        trace_id: [0x4b; 16],
        span_id: [0x0f; 8],
        sampled: true,
    };
    let options = ClientOptions {
        lan_discovery: false,
        trace: Some(TraceSource::new(move || Some(parent))),
        ..ClientOptions::default()
    };
    let client = spoolframe_client_sdk::Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        spoolframe_client_sdk::Device {
            name: "laptop".into(),
            client_name: "trace-test".into(),
            client_version: "0".into(),
            platform: spoolframe_client_sdk::types::Platform::Linux,
            capabilities: support::mkv_capabilities(),
        },
        options,
    )
    .await
    .unwrap();
    let server = crate::support::key(traced.server.server.id());
    let addrs = traced.server.server.addr().ip_addrs().copied().collect();
    client.add_address(&server, addrs).unwrap();
    client.connect(&server).await.unwrap();
    client.pin(&server, true).await.unwrap();
    let alice = client
        .sign_in(&server, "alice", "correct horse", false)
        .await
        .unwrap();
    alice.libraries().await.unwrap();
    // A read whole, and a read whose bytes are handed on as they arrive.
    let playback = alice
        .open_playback(
            support::movie().id(),
            None,
            spoolframe_client_sdk::PlaybackOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(playback.read(1000, 500).await.unwrap().len(), 500);
    let stream = playback.read_stream(2000, 500).await.unwrap();
    assert_eq!(stream.sent, 500);

    traced
        .until_spans("the libraries request's and the reads' spans", |spans| {
            named(spans, "client request")
                .iter()
                .any(|s| attribute(&s.attributes, "request").as_deref() == Some("libraries"))
                && named(spans, "segment read").len() == 2
        })
        .await;
    let spans = traced.spans().await;
    let libraries = request(&spans, "libraries");
    for span in [libraries].into_iter().chain(named(&spans, "segment read")) {
        assert_eq!(span.trace_id, parent.trace_id.to_vec(), "{span:?}");
        assert_eq!(span.parent_span_id, parent.span_id.to_vec(), "{span:?}");
    }
    client.close().await;
}

/// An app's storage, in memory.
#[derive(Default)]
struct Memory(std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>);

type Kept = Result<Option<Vec<u8>>, spoolframe_client_ffi::StorageFailure>;

impl Memory {
    fn get(&self, key: String) -> Kept {
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
    fn put(&self, key: String, value: Option<Vec<u8>>) {
        let mut kept = self.0.lock().unwrap();
        match value {
            Some(value) => kept.insert(key, value),
            None => kept.remove(&key),
        };
    }
}

impl spoolframe_client_ffi::CoreStorage for Memory {
    fn secret(&self, key: String) -> Kept {
        self.get(format!("secret/{key}"))
    }
    fn set_secret(
        &self,
        key: String,
        value: Option<Vec<u8>>,
    ) -> Result<(), spoolframe_client_ffi::StorageFailure> {
        self.put(format!("secret/{key}"), value);
        Ok(())
    }
    fn data(&self, key: String) -> Kept {
        self.get(format!("data/{key}"))
    }
    fn set_data(
        &self,
        key: String,
        value: Option<Vec<u8>>,
    ) -> Result<(), spoolframe_client_ffi::StorageFailure> {
        self.put(format!("data/{key}"), value);
        Ok(())
    }
}

std::thread_local! {
    /// The span current on this thread, as the app's tracer has it.
    static CURRENT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The app's tracer: it answers with the span current on the thread
/// that asks, and with none on any other.
struct App;

impl spoolframe_client_ffi::TraceContextSource for App {
    fn current_traceparent(&self) -> Option<String> {
        CURRENT.with_borrow(Clone::clone)
    }
}

/// An app on the FFI, its trace from [`App`], that plays what
/// `capabilities` say: signed in to `traced`'s server as alice, whom this
/// adds.
async fn ffi_alice(
    traced: &Traced,
    capabilities: spoolframe_client_ffi::values::DeviceCapabilities,
) -> (
    Arc<spoolframe_client_ffi::SpoolClient>,
    Arc<spoolframe_client_ffi::SpoolSession>,
) {
    traced.server.add_user("alice", "correct horse", None).await;
    let client = spoolframe_client_ffi::SpoolClient::open(
        Arc::new(Memory::default()),
        spoolframe_client_ffi::DeviceSpec {
            name: "phone".into(),
            client_name: "trace-ffi-test".into(),
            client_version: "0".into(),
            platform: spoolframe_client_sdk::types::Platform::Android,
            capabilities,
            relays: false,
            experimental: spoolframe_client_sdk::Experimental::default(),
            downloads_dir: None,
            catalog_cache: None,
            language: None,
            meta_libraries: false,
        },
        Some(Arc::new(App)),
    )
    .await
    .unwrap();
    let server = crate::support::key(traced.server.server.id());
    let addrs = traced
        .server
        .server
        .addr()
        .ip_addrs()
        .map(ToString::to_string)
        .collect();
    client
        .add_address(server.clone().to_string(), addrs)
        .unwrap();
    client.connect(server.clone().to_string()).await.unwrap();
    client.pin(server.clone().to_string(), true).await.unwrap();
    let alice = client
        .sign_in(
            server.to_string(),
            "alice".into(),
            "correct horse".into(),
            false,
        )
        .await
        .unwrap();
    (client, alice)
}

/// The FFI's `SpoolClient.open(…, trace)` is `ClientOptions::trace` for
/// the apps: a request carries the traceparent the app's
/// `TraceContextSource` gives, so the server's span is the app's span's
/// child. The source answers as OpenTelemetry's `Span.current()` does:
/// only on the thread that made the call (a Java ThreadLocal, Swift's
/// TaskLocal), so it is asked there, not on the core's own threads. Two
/// calls at once from two threads each carry their own. A value that is
/// not a traceparent is no trace: the request is still answered, and its
/// span is a root of its own.
#[tokio::test]
async fn the_ffi_sends_the_trace_its_app_gives() {
    if !support::alone("telemetry::the_ffi_sends_the_trace_its_app_gives") {
        return;
    }
    let traced = Traced::start("trace-ffi").await;
    let (client, alice) = ffi_alice(&traced, Default::default()).await;

    // Two calls at once, each from a thread of its own with its own span
    // current, as two screens' coroutines would make them.
    let apps = [
        ("4bf92f3577b34da6a3ce929d0e0e4736", "00f067aa0ba902b7"),
        ("0af7651916cd43dd8448eb211c80319c", "b7ad6b7169203331"),
    ];
    // Threads of the app's own, not this runtime's: the server runs on
    // this test's thread, so the callers must not hold it.
    let both = Arc::new(std::sync::Barrier::new(apps.len()));
    let callers: Vec<_> = apps
        .into_iter()
        .map(|(trace_id, span_id)| {
            let (alice, both) = (alice.clone(), both.clone());
            std::thread::spawn(move || {
                CURRENT.set(Some(format!("00-{trace_id}-{span_id}-01")));
                let caller = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                both.wait();
                caller.block_on(alice.libraries()).map(drop)
            })
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        for caller in callers {
            caller.join().unwrap().unwrap();
        }
    })
    .await
    .unwrap();
    CURRENT.set(Some("00-not-a-traceparent".into()));
    alice.libraries().await.unwrap();

    traced
        .until_spans("the libraries requests' spans", |spans| {
            named(spans, "client request")
                .iter()
                .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("libraries"))
                .count()
                == 3
        })
        .await;
    let spans = traced.spans().await;
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let parents: Vec<(String, String)> = named(&spans, "client request")
        .into_iter()
        .filter(|s| attribute(&s.attributes, "request").as_deref() == Some("libraries"))
        .map(|s| (hex(&s.trace_id), hex(&s.parent_span_id)))
        .collect();
    for (trace_id, span_id) in apps {
        assert!(
            parents.contains(&(trace_id.to_owned(), span_id.to_owned())),
            "each calling thread's span is its request's parent: {parents:?}"
        );
    }
    assert!(
        parents.iter().any(|(trace, parent)| {
            apps.iter().all(|(app, _)| trace != app) && parent.is_empty()
        }),
        "a value that is not a traceparent leaves a root: {parents:?}"
    );
    client.close().await;
}

/// A player's read of a playback on the FFI (`SpoolPlayback.read`, from
/// Media3's `DataSource` on its loading thread) is no call that runs on
/// the core: the reads it needs from the server are made by the reader's
/// fetches on the core's threads, read ahead of the player. Each read
/// asks the app's source on the player's thread as it starts, and the
/// fetches carry what the latest read was given: the server's spans of
/// them are children of the app's span of the player's read.
#[tokio::test]
async fn the_ffi_sends_the_player_s_read_trace_with_its_fetches() {
    if !support::alone("telemetry::the_ffi_sends_the_player_s_read_trace_with_its_fetches") {
        return;
    }
    use spoolframe_types::{AudioCodec, Container, SubtitleFormat, VideoCodec};
    let traced = Traced::start("trace-ffi-read").await;
    traced.server.write_media(4096);
    let (client, alice) = ffi_alice(
        &traced,
        spoolframe_client_ffi::values::DeviceCapabilities {
            video: vec![VideoCodec::Hevc],
            audio: vec![AudioCodec::Eac3],
            containers: vec![Container::Matroska],
            subtitles: vec![SubtitleFormat::Srt],
            ..Default::default()
        },
    )
    .await;
    let playback = alice
        .open_playback(
            support::movie().id().clone(),
            None,
            None,
            spoolframe_client_sdk::PlaybackQuality::Original,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let span = "3333333333333333";
    // The player's loading thread, its `data.read` span current: not
    // this runtime's, which the server runs on.
    let player = std::thread::spawn(move || {
        CURRENT.set(Some(read_traceparent(span)));
        playback.read(1000, 500).map(|bytes| bytes.len())
    });
    let read = tokio::task::spawn_blocking(move || player.join().unwrap())
        .await
        .unwrap();
    assert_eq!(read.unwrap(), 500);

    traced
        .until_spans("the fetch's span", |spans| {
            !named(spans, "segment read").is_empty()
        })
        .await;
    let parents = read_parents(&traced.spans().await);
    assert!(
        parents
            .iter()
            .all(|parent| parent == &(READ_TRACE.to_owned(), span.to_owned())),
        "each fetch is the player's read's child: {parents:?}"
    );
    client.close().await;
}

/// FD-100: a download read is a `resource` span, with the server's read
/// of its file (`resource.read`) apart from the write of its bytes
/// (`resource.write`) under it: which of the two a stalled transfer
/// waited on.
#[tokio::test]
async fn a_download_read_has_its_file_read_apart_from_its_write() {
    if !support::alone("telemetry::a_download_read_has_its_file_read_apart_from_its_write") {
        return;
    }
    let traced = Traced::start_with(
        "trace-download-read",
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    crate::downloads::write_film(&traced.server);
    traced
        .server
        .add_user("alice", crate::downloads_wire::PASSWORD, None)
        .await;
    let client = traced.server.client().await;
    crate::downloads_wire::hello(&client, spoolframe_types::Platform::Linux).await;
    let session = client.login("alice", crate::downloads_wire::PASSWORD).await;
    let prepared = client
        .call(
            Some(&session),
            Request::PrepareDownload {
                id: support::movie().id().clone(),
                source: spoolframe_protocol::downloads::DownloadSource::Original,
                tracks: spoolframe_protocol::downloads::DownloadTracks::All,
                device: None,
            },
        )
        .await;
    let Response::Ok(Reply::Download(info)) = prepared else {
        panic!("not prepared: {prepared:?}");
    };
    crate::downloads_wire::ready(&client, &session, info.id.as_str()).await;
    let (read, bytes) =
        crate::downloads_wire::read(&client, &session, info.id.as_str(), 0, 4096).await;
    assert!(matches!(read, ResourceResponse::Ready { .. }), "{read:?}");
    let download = |spans: &[Span]| {
        named(spans, "resource")
            .into_iter()
            .find(|s| attribute(&s.attributes, "kind").as_deref() == Some("download"))
            .cloned()
    };
    traced
        .until_spans("the download read's spans", |spans| {
            download(spans).is_some_and(|resource| {
                ["resource.read", "resource.write"].iter().all(|name| {
                    named(spans, name)
                        .iter()
                        .any(|s| s.parent_span_id == resource.span_id)
                })
            })
        })
        .await;
    let spans = traced.spans().await;
    let resource = download(&spans).unwrap();
    let file_read = named(&spans, "resource.read")
        .into_iter()
        .find(|s| s.parent_span_id == resource.span_id)
        .unwrap();
    assert_eq!(
        attribute(&file_read.attributes, "bytes"),
        Some(bytes.len().to_string())
    );
}

/// Proposal 4, R0: an image read is a `resource` span with what the
/// connection allowed when it was taken, and under it the wait for the
/// catalog's original, the resize and the write, each with its size. A
/// client request says the same of its connection.
#[tokio::test]
async fn an_image_read_is_a_resource_span_with_its_fetch_resize_and_write() {
    if !support::alone(
        "telemetry::an_image_read_is_a_resource_span_with_its_fetch_resize_and_write",
    ) {
        return;
    }
    let traced = Traced::start("trace-resource").await;
    let (client, session) = traced.alice().await;
    let (image, bytes) = client
        .artwork(
            &session,
            support::poster(),
            spoolframe_protocol::ArtworkSize::Thumb,
        )
        .await;
    assert!(
        matches!(image, spoolframe_protocol::ArtworkResponse::Ok(_)),
        "{image:?}"
    );
    traced
        .until_spans("the image's spans", |spans| {
            !named(spans, "resource").is_empty() && !named(spans, "resource.write").is_empty()
        })
        .await;
    let spans = traced.spans().await;
    let resource = named(&spans, "resource")[0];
    for (key, value) in [("kind", "artwork"), ("limits", "known"), ("outcome", "ok")] {
        assert_eq!(
            attribute(&resource.attributes, key).as_deref(),
            Some(value),
            "{key}"
        );
    }
    assert!(attribute(&resource.attributes, "peer.streams").is_some());
    let under = |name: &str| {
        named(&spans, name)
            .into_iter()
            .find(|s| s.parent_span_id == resource.span_id)
            .unwrap_or_else(|| panic!("no {name} under the resource: {:?}", names(&spans)))
    };
    let fetch = under("artwork.fetch");
    assert!(attribute(&fetch.attributes, "bytes").is_some(), "{fetch:?}");
    let resize = under("artwork.resize");
    assert!(
        attribute(&resize.attributes, "bytes").is_some(),
        "{resize:?}"
    );
    let write = under("resource.write");
    assert_eq!(
        attribute(&write.attributes, "bytes"),
        Some(bytes.len().to_string())
    );
    assert!(attribute(&write.attributes, "stalled_ms").is_some());
    let login = request(&spans, "login_password");
    assert_eq!(
        attribute(&login.attributes, "limits").as_deref(),
        Some("stranger")
    );
    assert!(attribute(&login.attributes, "peer.streams").is_some());
}

/// iroh's own counters (FD-121): once a device has connected, the
/// server's endpoint's are exported as `iroh_<group>_<metric>`, with
/// iroh's help text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_endpoint_s_iroh_counters_are_exported_once_a_device_connects() {
    use opentelemetry_proto::tonic::metrics::v1::Metric;
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value;

    let server = TestServer::start("telemetry-iroh").await;
    let collector = Collector::http().await;
    let (telemetry, _subscriber) = telemetry(server.metrics.clone(), timings());
    telemetry.apply(Some(Config {
        traces: false,
        logs: false,
        ..settings(collector.endpoint(), Protocol::Http)
    }));
    let client = server.client().await;
    client.hello().await;

    // Every export of `name`, oldest first.
    let all = |name: &str| -> Vec<Metric> {
        collector
            .metrics()
            .iter()
            .flat_map(|request| &request.resource_metrics)
            .flat_map(|r| &r.scope_metrics)
            .flat_map(|s| &s.metrics)
            .filter(|m| m.name == name)
            .cloned()
            .collect()
    };
    // The most any one export of `name` counted: an export that came
    // before the connection, or one sent as a delta of 0, misses nothing.
    let counted = |name: &str| -> u64 {
        all(name)
            .iter()
            .filter_map(|m| match &m.data {
                Some(Data::Sum(sum)) => Some(
                    sum.data_points
                        .iter()
                        .filter_map(|p| match p.value {
                            Some(Value::AsInt(v)) => u64::try_from(v).ok(),
                            _ => None,
                        })
                        .sum::<u64>(),
                ),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    };
    until("the connection and its datagrams are counted", || {
        counted("iroh_socket_num_conns_opened") >= 1 && counted("iroh_socket_recv_datagrams") > 0
    })
    .await;
    let opened = all("iroh_socket_num_conns_opened").pop().unwrap();
    assert!(
        opened.description.contains("connections opened"),
        "{opened:?}"
    );
    let Some(Data::Sum(sum)) = &opened.data else {
        panic!("{opened:?}");
    };
    assert!(sum.is_monotonic, "{opened:?}");
    telemetry.shutdown().await;
}
