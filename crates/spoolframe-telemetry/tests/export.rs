//! The export against the stand-in collectors of `testing`.

use std::time::Duration;

use opentelemetry::trace::{
    SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
};
use spoolframe_telemetry::testing::Collector;
use spoolframe_telemetry::{
    Config, Exporter, Failure, Hooks, OtelLayer, Protocol, Sampling, Swap, Timings, Tracer,
    spans_layer, spoolframe_targets,
};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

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

/// Records wait to be flushed, and metrics to be read, longer than any
/// test runs.
fn held() -> Timings {
    Timings {
        flush_every: Duration::from_secs(600),
        metrics_every: Duration::from_secs(600),
        ..timings()
    }
}

fn resource() -> Vec<(String, String)> {
    vec![("service.name".into(), "spoolframe-test".into())]
}

fn config(collector: &Collector) -> Config {
    Config {
        endpoint: collector.endpoint(),
        protocol: Protocol::Http,
        headers: vec![("x-scope-orgid".into(), "home".into())],
        traces: true,
        metrics: false,
        logs: false,
        sampling: Sampling::default(),
    }
}

/// An export, and the subscriber it sends from, as a program makes them:
/// the log bridge in a reload slot, the spans' layer for good.
fn export(timings: Timings) -> (Exporter, Tracer, impl tracing::Subscriber + Send + Sync) {
    let (slot, handle) = tracing_subscriber::reload::Layer::new(None::<OtelLayer>);
    let swap: Swap = Box::new(move |layer| {
        let _ = handle.reload(layer);
    });
    let tracer = Tracer::default();
    let subscriber = tracing_subscriber::registry()
        .with(slot)
        .with(spans_layer(&tracer, spoolframe_targets));
    let exporter = Exporter::new(swap, tracer.clone(), resource(), Hooks::default(), timings);
    (exporter, tracer, subscriber)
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

fn names(collector: &Collector) -> Vec<String> {
    collector.spans().into_iter().map(|s| s.name).collect()
}

/// A port nothing listens on, held: bound and never listening, so a
/// connection to it is refused, and nothing else can take it while it is
/// held (a port let go and dialled later could be).
struct ClosedPort(tokio::net::TcpSocket);

impl ClosedPort {
    fn new() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        Self(socket)
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.0.local_addr().unwrap())
    }
}

/// What an app names its span with travels as a remote parent; the
/// layer under a per-layer filter still takes it (tracing-opentelemetry
/// finds its layer by downcasting, through the filter).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_span_takes_its_remote_parent_through_a_per_layer_filter() {
    let collector = Collector::http().await;
    let tracer = Tracer::default();
    let exporter = Exporter::new(
        Box::new(|_| {}),
        tracer.clone(),
        resource(),
        Hooks::default(),
        timings(),
    );
    exporter.apply(Some(config(&collector))).unwrap();
    assert!(tracer.on());
    let subscriber =
        tracing_subscriber::registry().with(spans_layer(&tracer, spoolframe_targets).with_filter(
            tracing_subscriber::filter::filter_fn(|meta| meta.target().starts_with("spoolframe")),
        ));
    let trace_id = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
    let parent_id = SpanId::from_hex("00f067aa0ba902b7").unwrap();
    let remote = SpanContext::new(
        trace_id,
        parent_id,
        TraceFlags::SAMPLED,
        true,
        TraceState::default(),
    );
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(target: "spoolframe_test", "child");
        span.set_parent(opentelemetry::Context::new().with_remote_span_context(remote))
            .expect("the layer is found");
        span.in_scope(|| {});
    });
    exporter.flush().await;
    until("the span arrives", || !collector.spans().is_empty()).await;
    let span = &collector.spans()[0];
    assert_eq!(
        (span.trace_id.as_slice(), span.parent_span_id.as_slice()),
        (
            trace_id.to_bytes().as_slice(),
            parent_id.to_bytes().as_slice()
        )
    );
    exporter.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_config_leaves_the_running_export_as_it_was() {
    let collector = Collector::http().await;
    let (exporter, _tracer, subscriber) = export(timings());
    let good = config(&collector);
    exporter.apply(Some(good.clone())).unwrap();
    let bad = [
        Config {
            endpoint: "not a url".into(),
            ..good.clone()
        },
        Config {
            headers: vec![("not a name".into(), "home".into())],
            ..good.clone()
        },
        Config {
            headers: vec![("x-scope-orgid".into(), "line\nbreak".into())],
            ..good.clone()
        },
        Config {
            sampling: Sampling::ParentBasedRatio(1.5),
            ..good.clone()
        },
    ];
    for config in bad {
        let refused = exporter.apply(Some(config.clone()));
        assert!(refused.is_err(), "{config:?}");
        assert_eq!(exporter.status().map(|(c, _)| c), Some(good.clone()));
    }
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!(target: "spoolframe_test", "after").in_scope(|| {});
    });
    exporter.flush().await;
    until("the span arrives", || {
        names(&collector).contains(&"after".into())
    })
    .await;
    exporter.shutdown().await;
}

/// One batch exported to `page`, a web server that answers 2xx with a
/// page: sent once, and the export says the endpoint is not a collector.
async fn sent_once_and_shown_as_not_otlp(page: Collector) {
    let (exporter, _tracer, subscriber) = export(held());
    exporter.apply(Some(config(&page))).unwrap();
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!(target: "spoolframe_test", "to a page").in_scope(|| {});
    });
    // Returns once the batch's export, retries included, is over.
    exporter.flush().await;
    let (_, status) = exporter.status().unwrap();
    assert_eq!(
        (page.requests(), status.last_error_kind),
        (1, Some(Failure::NotOtlp)),
        "{:?}",
        status.last_error
    );
    exporter.disable_discarding();
}

/// A web page's 2xx took the batch: it is sent once, not retried as a
/// network error, and the export says the endpoint is not a collector.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_web_page_gets_each_batch_once_and_shows_as_not_otlp() {
    let page = Collector::http().await;
    page.status(200);
    sent_once_and_shown_as_not_otlp(page).await;
}

/// A web page that breaks off after its 2xx head is still a page that
/// took the batch: not a network error to retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_web_page_that_breaks_off_gets_each_batch_once() {
    sent_once_and_shown_as_not_otlp(Collector::broken_page().await).await;
}

/// A failed export says why and when, and never what a header carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_never_says_a_header_s_value() {
    let secret = "s3cret-token-of-the-household";
    let refused = Collector::http().await;
    refused.status(401);
    let closed = ClosedPort::new();
    for (endpoint, kind) in [
        (refused.endpoint(), Failure::Auth),
        (closed.endpoint(), Failure::Refused),
    ] {
        let (exporter, _tracer, subscriber) = export(timings());
        exporter
            .apply(Some(Config {
                endpoint,
                headers: vec![("authorization".into(), format!("Bearer {secret}"))],
                ..config(&refused)
            }))
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!(target: "spoolframe_test", "refused").in_scope(|| {});
        });
        exporter.flush().await;
        until("the export fails", || {
            exporter.status().unwrap().1.last_error.is_some()
        })
        .await;
        let (_, status) = exporter.status().unwrap();
        let error = status.last_error.clone().unwrap();
        assert!(!error.contains(secret), "{error}");
        assert_eq!(status.last_error_kind, Some(kind), "{error}");
        assert!(status.last_error_at.is_some());
        exporter.disable_discarding();
    }
}

/// Credentials typed into the endpoint are never in what a failed
/// export says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_never_says_the_endpoint_s_credentials() {
    let secret = "s3cret-token-of-the-household";
    let closed = ClosedPort::new();
    let endpoint = closed
        .endpoint()
        .replacen("http://", &format!("http://grafana:{secret}@"), 1);
    let (exporter, _tracer, subscriber) = export(timings());
    exporter
        .apply(Some(Config {
            endpoint,
            headers: Vec::new(),
            ..config(&Collector::silent().await)
        }))
        .unwrap();
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!(target: "spoolframe_test", "refused").in_scope(|| {});
    });
    exporter.flush().await;
    let (_, status) = exporter.status().unwrap();
    let error = status.last_error.clone().unwrap();
    assert!(!error.contains(secret), "{error}");
    assert_eq!(status.last_error_kind, Some(Failure::Refused), "{error}");
    exporter.disable_discarding();
}

/// An endpoint that redirects elsewhere is not followed: the other host
/// never gets the export, nor the headers that carry an API key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_to_another_host_is_not_followed() {
    let elsewhere = Collector::http().await;
    let redirecting = Collector::redirecting(&elsewhere).await;
    let tested = spoolframe_telemetry::test(
        &Config {
            headers: vec![("x-honeycomb-team".into(), "s3cret".into())],
            ..probe_config(redirecting.endpoint())
        },
        &[],
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        (tested, redirecting.requests(), elsewhere.requests()),
        (Err(Failure::NotOtlp), 1, 0)
    );
}

fn probe_config(endpoint: String) -> Config {
    Config {
        endpoint,
        protocol: Protocol::Http,
        headers: vec![("authorization".into(), "Bearer s3cret".into())],
        traces: false,
        metrics: false,
        logs: false,
        sampling: Sampling::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_span_reaches_a_collector_with_the_resource() {
    let collector = Collector::http().await;
    let tested = spoolframe_telemetry::test(
        &probe_config(collector.endpoint()),
        &resource(),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(tested, Ok(()));
    assert_eq!(names(&collector), ["otlp export test"]);
    assert_eq!(collector.resource(), resource());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_says_why_an_endpoint_does_not_work() {
    let within = Duration::from_millis(800);
    let unauthorized = Collector::http().await;
    unauthorized.status(401);
    let missing = Collector::http().await;
    missing.status(404);
    let page = Collector::http().await;
    page.status(200);
    let silent = Collector::silent().await;
    let closed = ClosedPort::new();
    for (endpoint, failure) in [
        (unauthorized.endpoint(), Failure::Auth),
        (closed.endpoint(), Failure::Refused),
        (silent.endpoint(), Failure::Timeout),
        (missing.endpoint(), Failure::NotOtlp),
        (page.endpoint(), Failure::NotOtlp),
    ] {
        let tested = spoolframe_telemetry::test(&probe_config(endpoint.clone()), &[], within).await;
        assert_eq!(tested, Err(failure), "{endpoint}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_over_grpc_says_how_it_went() {
    let collector = Collector::grpc().await;
    let grpc = |endpoint| Config {
        protocol: Protocol::Grpc,
        ..probe_config(endpoint)
    };
    let within = Duration::from_secs(5);
    assert_eq!(
        spoolframe_telemetry::test(&grpc(collector.endpoint()), &resource(), within).await,
        Ok(())
    );
    assert_eq!(names(&collector), ["otlp export test"]);
    collector.status(401);
    assert_eq!(
        spoolframe_telemetry::test(&grpc(collector.endpoint()), &resource(), within).await,
        Err(Failure::Auth)
    );
    let closed = ClosedPort::new();
    assert_eq!(
        spoolframe_telemetry::test(&grpc(closed.endpoint()), &resource(), within).await,
        Err(Failure::Refused)
    );
}

/// A swap to another collector leaves what the first one's export holds
/// to it: queued for A, sent to A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_queued_for_one_collector_never_reaches_the_next() {
    let (a, b) = (Collector::http().await, Collector::http().await);
    let (exporter, _tracer, subscriber) = export(held());
    let dispatch = tracing::Dispatch::new(subscriber);
    exporter.apply(Some(config(&a))).unwrap();
    tracing::dispatcher::with_default(&dispatch, || {
        tracing::info_span!(target: "spoolframe_test", "before").in_scope(|| {});
    });
    exporter.apply(Some(config(&b))).unwrap();
    tracing::dispatcher::with_default(&dispatch, || {
        tracing::info_span!(target: "spoolframe_test", "after").in_scope(|| {});
    });
    exporter.flush().await;
    until("A gets its span, B its own", || {
        !a.spans().is_empty() && !b.spans().is_empty()
    })
    .await;
    assert_eq!(names(&a), ["before"]);
    assert_eq!(names(&b), ["after"]);
    exporter.shutdown().await;
}

/// Turned off discarding: what was queued is dropped, the metrics'
/// last collection too, and nothing more reaches the collector.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_discarding_sends_nothing_more() {
    let collector = Collector::http().await;
    let (exporter, tracer, subscriber) = export(held());
    let dispatch = tracing::Dispatch::new(subscriber);
    exporter
        .apply(Some(Config {
            metrics: true,
            logs: true,
            ..config(&collector)
        }))
        .unwrap();
    let activity = || {
        tracing::info_span!(target: "spoolframe_test", "queued").in_scope(|| {
            tracing::warn!(target: "spoolframe_test", "a queued line");
        });
    };
    tracing::dispatcher::with_default(&dispatch, activity);
    let sent = collector.requests();
    exporter.disable_discarding();
    assert!(exporter.status().is_none());
    assert!(!tracer.on());
    tracing::dispatcher::with_default(&dispatch, activity);
    exporter.flush().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(collector.requests(), sent);
    assert!(collector.spans().is_empty() && collector.logs().is_empty());
}
