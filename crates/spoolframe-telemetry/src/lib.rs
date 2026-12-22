//! Spoolframe's OpenTelemetry export: spans, log records and metrics, over
//! OTLP to a collector (an OpenTelemetry Collector, Grafana Alloy). The
//! Spoolframe server and its Linux client share it.
//!
//! The pieces:
//!
//! - [`Tracer`] and [`spans_layer`]: the layer that makes a program's own
//!   spans OpenTelemetry spans, in the subscriber for good. It sends to
//!   whatever tracer the export has swapped in, and opens nothing while
//!   there is none. Making it starts no thread and needs no runtime.
//! - [`Exporter`]: the export itself, on or off, a live setting
//!   ([`Exporter::apply`]). Its log bridge goes in a slot of the caller's
//!   subscriber ([`Swap`]).
//! - [`test`]: one span sent to a collector, to tell a person whether the
//!   endpoint they typed works, and if not, why ([`Failure`]).
//!
//! An endpoint that is down never slows the program. Spans and log records
//! go into a bounded queue each, and are exported in batches by a task of
//! their own; when a queue is full the record is dropped and counted
//! ([`Hooks::dropped`], [`ExportStatus::dropped`]). Metrics are read at each
//! export, so nothing of theirs queues. A failed export is counted
//! ([`Hooks::failed`]) and logged at WARN, at most once a minute per signal.
//!
//! The headers sent to the collector (an API key, a tenant) are never
//! logged and never in [`ExportStatus::last_error`].

#[cfg(not(any(feature = "http", feature = "grpc")))]
compile_error!("spoolframe-telemetry needs a transport: its `http` feature, `grpc`, or both");

mod config;
mod exporter;
mod failure;
#[cfg(feature = "http")]
mod http_client;
mod layers;
mod otlp;
mod probe;
#[cfg(feature = "testing")]
pub mod testing;
mod tracer;

pub use config::{
    Config, ConfigError, Protocol, Sampling, Signal, Timings, redacted_endpoint, signal_url,
};
pub use exporter::{ExportStatus, Exporter, Hooks, MeterHook, SHUTDOWN_BUDGET, SignalHook};
pub use failure::Failure;
pub use layers::{LOCAL_ONLY, OtelLayer, Ours, Swap, spans_layer, spoolframe_targets};
pub use probe::test;
pub use tracer::{TracedSpan, Tracer};

/// The SDK's meter provider, as [`Hooks::meter`] is given it.
pub use opentelemetry_sdk::metrics::SdkMeterProvider;
