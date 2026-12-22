//! Opt-in OpenTelemetry export (P3-14): the server's spans, log records
//! and metrics, over OTLP to a collector the admin names
//! (`telemetry.otlp`), for example an OpenTelemetry Collector or Grafana
//! Alloy in front of the household's Grafana stack.
//!
//! The export itself is spoolframe-telemetry's, which the Linux client
//! shares. What is the server's stays here: its resource (its name and
//! key), its counters of dropped records and failed exports, its registry
//! read as OpenTelemetry instruments, and the protocol's span helpers.
//!
//! What is exported never carries a token or a secret: the logs are the
//! ones the journal has, which never carry them, and the headers set for
//! the collector are never logged. Spans are only the server's own, and
//! carry no log lines and no user, session, address or path: a log record
//! says which trace and span it was logged in instead.

use std::sync::Arc;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::MeterProvider as _;
use spoolframe_telemetry::{Exporter, Hooks, SdkMeterProvider};
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

pub use spoolframe_telemetry::{
    Config, ExportStatus, LOCAL_ONLY, OtelLayer, Protocol, Sampling, Signal, Swap, Timings, Tracer,
    redacted_endpoint,
};

use crate::announce::ServerName;
use crate::metrics::{Family, Kind, Metrics, Value};

mod endpoint;

/// What a span's `outcome` says of `result`: `ok`, or the error's kind as
/// the wire names it (`playback_expired`, `busy`), never its words, which
/// may quote what was asked.
// The wire error's kind is what `error_kind` reads; goes with it when the
// service errors are neutral (RFC-016 step 23, the envelope guard).
#[expect(
    clippy::disallowed_types,
    reason = "reads the wire error's kind until the service errors are neutral"
)]
pub fn outcome<T>(result: &Result<T, spoolframe_protocol::Error>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(error) => error_kind(error),
    }
}

pub use crate::federation::error_kind;

/// The layer that makes the server's spans OpenTelemetry spans, for
/// `tracer`: only the server's own ([`spoolframe_telemetry::spoolframe_targets`]).
pub fn spans_layer<S>(tracer: &Tracer) -> impl Layer<S> + Send + Sync + use<S>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    spoolframe_telemetry::spans_layer(tracer, spoolframe_telemetry::spoolframe_targets)
}

/// Make `span` a child of the app's span `parent` names
/// ([`spoolframe_protocol::rpc::RpcRequest::trace`], and a media read's
/// [`spoolframe_protocol::resource::ResourceRequest::Media`] `trace`): one
/// trace from the app to the server. Before `span` is first entered. Always recorded:
/// the server samples every trace it makes, and an app's unsampled flag
/// must not turn the server's spans off, so the flag is not taken.
pub fn adopt(span: &tracing::Span, parent: spoolframe_protocol::trace::TraceParent) {
    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
    };
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let remote = SpanContext::new(
        TraceId::from_bytes(parent.trace_id),
        SpanId::from_bytes(parent.span_id),
        TraceFlags::SAMPLED,
        true,
        TraceState::default(),
    );
    let _ = span.set_parent(opentelemetry::Context::new().with_remote_span_context(remote));
}

/// What `service.name` says.
pub const SERVICE_NAME: &str = "spoolframe-server";

/// The export of one server, on or off.
pub struct Telemetry {
    exporter: Exporter,
}

impl std::fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telemetry")
            .field("exporter", &self.exporter)
            .finish_non_exhaustive()
    }
}

/// The resource attributes of the server called `name`, whose key is
/// `endpoint_id`.
fn resource(name: &ServerName, endpoint_id: &str) -> Vec<(String, String)> {
    vec![
        ("service.name".into(), SERVICE_NAME.into()),
        ("service.version".into(), env!("CARGO_PKG_VERSION").into()),
        ("spoolframe.server.name".into(), name.get()),
        ("spoolframe.server.endpoint_id".into(), endpoint_id.into()),
    ]
}

/// The registry's side of the export: its counters of the export's own
/// troubles, and its families and histograms, and iroh's metrics, on the
/// export's meter.
fn hooks(metrics: &Arc<Metrics>) -> Hooks {
    let dropped = metrics.clone();
    let failed = metrics.clone();
    let meter = metrics.clone();
    Hooks {
        dropped: Some(Arc::new(move |signal| dropped.telemetry_dropped(signal))),
        failed: Some(Arc::new(move |signal| failed.telemetry_failed(signal))),
        meter: Some(Arc::new(move |provider: Option<&SdkMeterProvider>| {
            if let Some(provider) = provider {
                observe(provider, &meter);
                endpoint::observe(provider, &meter);
            }
            // Histogram values go to the export's meter, or nowhere.
            let histograms = provider.map(|p| p.meter(SERVICE_NAME));
            meter.histograms().export_to(histograms.as_ref());
        })),
    }
}

impl Telemetry {
    /// Export for the server called `name`, whose key is `endpoint_id`:
    /// its logs through `swap`, the subscriber's slot, and its spans
    /// through `tracer`, which the subscriber's [`spans_layer`] sends to.
    pub fn new(
        swap: Swap,
        tracer: Tracer,
        metrics: Arc<Metrics>,
        name: ServerName,
        endpoint_id: String,
    ) -> Self {
        Self::with_timings(swap, tracer, metrics, name, endpoint_id, Timings::default())
    }

    pub fn with_timings(
        swap: Swap,
        tracer: Tracer,
        metrics: Arc<Metrics>,
        name: ServerName,
        endpoint_id: String,
        timings: Timings,
    ) -> Self {
        // The name as the server starts: a rename reaches the export's
        // resource at the next start.
        let exporter = Exporter::new(
            swap,
            tracer,
            resource(&name, &endpoint_id),
            hooks(&metrics),
            timings,
        );
        Self { exporter }
    }

    /// Export as `settings` say from now on, or stop with `None`. The same
    /// settings again change nothing; settings that cannot be exported to
    /// leave the export as it was, and say why. Within the server's
    /// runtime: the export runs on it.
    pub fn apply(&self, settings: Option<Config>) {
        let endpoint = settings
            .as_ref()
            .map(|s| s.endpoint_redacted().into_owned());
        if let Err(e) = self.exporter.apply(settings) {
            tracing::warn!(
                endpoint,
                error = %e,
                "cannot start the OTLP export; it goes on as it was"
            );
        }
    }

    /// Export what is queued and stop: for a server that is stopping.
    pub async fn shutdown(&self) {
        self.exporter.shutdown().await;
    }

    /// What is exported to, and how it is going; `None` while off.
    pub fn status(&self) -> Option<(Config, ExportStatus)> {
        self.exporter.status()
    }

    /// How often metrics are exported.
    pub fn metrics_every(&self) -> Duration {
        self.exporter.timings().metrics_every
    }

    /// The resource attributes every export carries: the export's own,
    /// so a rename since the start shows as what is actually sent.
    pub fn resource_attributes(&self) -> Vec<(String, String)> {
        self.exporter.resource().to_vec()
    }

    /// Export what is queued now, and wait for it (or the timeout): spans
    /// and logs at once.
    pub async fn flush(&self) {
        self.exporter.flush().await;
    }
}

/// The registry's families for the export's callbacks: as the sampler
/// last read them on the blocking pool ([`Metrics::sampled_families`],
/// every `SAMPLE_EVERY`). The callbacks are sync, and the periodic reader
/// runs them on an async task, so they never read `/proc` or the disk
/// themselves.
struct Families {
    metrics: Arc<Metrics>,
}

impl Families {
    fn now(&self) -> Arc<Vec<Family>> {
        self.metrics.sampled_families()
    }

    fn samples(&self, name: &str) -> Vec<(f64, Vec<KeyValue>)> {
        let families = self.now();
        let Some(family) = families.iter().find(|f| f.name == name) else {
            return Vec::new();
        };
        family
            .samples
            .iter()
            .filter_map(|s| match &s.value {
                Value::Number(v) => Some((*v, attributes(&s.labels))),
                Value::Histogram(_) => None,
            })
            .collect()
    }
}

fn attributes(labels: &[(&'static str, String)]) -> Vec<KeyValue> {
    labels
        .iter()
        .map(|(k, v)| KeyValue::new(*k, v.clone()))
        .collect()
}

/// A counter's name as OTLP has it: without `_total`, which the
/// translation to Prometheus adds back to a monotonic sum.
fn otel_name(name: &'static str) -> &'static str {
    name.strip_suffix("_total").unwrap_or(name)
}

/// Every family of the registry as an instrument of `provider`'s, read
/// at each collection. The families to make instruments of are the last
/// sampled; before the first sample, they are read on the blocking pool
/// first, and the instruments made once they are.
fn observe(provider: &SdkMeterProvider, metrics: &Arc<Metrics>) {
    let sampled = metrics.sampled_families();
    if !sampled.is_empty() {
        return instruments(provider, metrics, &sampled);
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("no runtime to read the metrics on: the OTLP export has no instruments");
        return;
    };
    let (provider, metrics) = (provider.clone(), metrics.clone());
    runtime.spawn(async move {
        let all = metrics.sample_families().await;
        instruments(&provider, &metrics, &all);
    });
}

/// An instrument of `provider`'s for each of `all`, read at each
/// collection.
fn instruments(provider: &SdkMeterProvider, metrics: &Arc<Metrics>, all: &[Family]) {
    let meter = provider.meter(SERVICE_NAME);
    let families = Arc::new(Families {
        metrics: metrics.clone(),
    });
    for family in all {
        let name = family.name;
        let help = family.help;
        let read = families.clone();
        match family.kind {
            Kind::Counter => {
                meter
                    .f64_observable_counter(otel_name(name))
                    .with_description(help)
                    .with_callback(move |o| {
                        for (v, attrs) in read.samples(name) {
                            o.observe(v, &attrs);
                        }
                    })
                    .build();
            }
            Kind::Gauge => {
                meter
                    .f64_observable_gauge(name)
                    .with_description(help)
                    .with_callback(move |o| {
                        for (v, attrs) in read.samples(name) {
                            o.observe(v, &attrs);
                        }
                    })
                    .build();
            }
            // No observable histogram in OpenTelemetry: each value is
            // recorded as it is observed instead (`meter::histogram`).
            Kind::Histogram => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry's hooks count the export's troubles by signal.
    #[test]
    fn dropped_records_are_counted_by_signal() {
        let metrics = Arc::new(Metrics::default());
        let hooks = hooks(&metrics);
        let dropped = hooks.dropped.unwrap();
        dropped(Signal::Logs);
        dropped(Signal::Logs);
        assert_eq!(metrics.telemetry_dropped_count(Signal::Logs), 2);
        assert_eq!(metrics.telemetry_dropped_count(Signal::Traces), 0);
    }

    #[test]
    fn a_counter_goes_without_total() {
        assert_eq!(
            otel_name("spoolframe_playbacks_started_total"),
            "spoolframe_playbacks_started"
        );
        assert_eq!(
            otel_name("spoolframe_cache_memory_bytes"),
            "spoolframe_cache_memory_bytes"
        );
    }
}
