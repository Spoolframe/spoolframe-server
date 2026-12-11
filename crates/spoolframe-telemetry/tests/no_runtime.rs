//! Alone in its binary, so no other test's threads come and go while it
//! counts: a tracer and its layer, as a program makes them before it has
//! a runtime or a config, start nothing.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]

use spoolframe_telemetry::{Tracer, spans_layer, spoolframe_targets};
use tracing_subscriber::layer::SubscriberExt as _;

#[cfg(target_os = "linux")]
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("/proc/self/task")
        .count()
}

/// A plain test: no tokio runtime is there to lean on.
#[cfg(target_os = "linux")]
#[test]
fn a_tracer_and_its_layer_start_no_thread_and_need_no_runtime() {
    assert!(tokio::runtime::Handle::try_current().is_err());
    let before = threads();
    let tracer = Tracer::default();
    let subscriber = tracing_subscriber::registry().with(spans_layer(&tracer, spoolframe_targets));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(target: "spoolframe_test", "a span");
        span.in_scope(|| tracing::info!(target: "spoolframe_test", "a line"));
    });
    assert!(!tracer.on());
    assert_eq!(threads(), before);
}
