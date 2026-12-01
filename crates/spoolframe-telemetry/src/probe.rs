use std::time::{Duration, SystemTime};

use opentelemetry::InstrumentationScope;
use opentelemetry::trace::{SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceState};
use opentelemetry_otlp::RetryPolicy;
use opentelemetry_sdk::trace::{IdGenerator as _, RandomIdGenerator, SpanData, SpanExporter as _};

use crate::exporter::otel_resource;
use crate::failure::{self, LastFailure};
use crate::otlp::Transport;
use crate::{Config, Failure};

/// Send one synthetic span to `config`'s traces signal, and say whether
/// the collector took it, and if not, why. An exporter, client and
/// connection of its own, built as a running export's are, sharing nothing
/// with one; whether `config` exports traces at all does not matter.
/// Within a tokio runtime.
pub async fn test(
    config: &Config,
    resource: &[(String, String)],
    timeout: Duration,
) -> Result<(), Failure> {
    let Ok(wire) = config.check() else {
        return Err(Failure::Other);
    };
    // One try: a person waits for its answer, and a retry of a refused
    // connection would only turn it into a timeout.
    let transport =
        Transport::new(wire, timeout, RetryPolicy::disabled()).map_err(|_| Failure::Other)?;
    let last = LastFailure::default();
    let mut exporter = transport.spans(&last).map_err(|_| Failure::Other)?;
    exporter.set_resource(&otel_resource(resource));
    match tokio::time::timeout(timeout, exporter.export(vec![span()])).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(failure::of_export(&e, &last).kind),
        Err(_) => Err(failure::of_timeout(&last, timeout).kind),
    }
}

/// One span, the export's test, alone in its trace.
fn span() -> SpanData {
    let ids = RandomIdGenerator::default();
    let now = SystemTime::now();
    SpanData {
        span_context: SpanContext::new(
            ids.new_trace_id(),
            ids.new_span_id(),
            TraceFlags::SAMPLED,
            false,
            TraceState::default(),
        ),
        parent_span_id: SpanId::INVALID,
        parent_span_is_remote: false,
        span_kind: SpanKind::Internal,
        name: "otlp export test".into(),
        start_time: now,
        end_time: now,
        attributes: Vec::new(),
        dropped_attributes_count: 0,
        events: Default::default(),
        links: Default::default(),
        status: Status::Unset,
        instrumentation_scope: InstrumentationScope::builder("spoolframe-telemetry")
            .with_version(env!("CARGO_PKG_VERSION"))
            .build(),
    }
}
