use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{
    LogBatch, LogExporter as _, LogProcessor, SdkLogRecord, SdkLoggerProvider,
};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{SdkMeterProvider, Temporality};
use opentelemetry_sdk::trace::{
    SdkTracerProvider, Span, SpanData, SpanExporter as _, SpanProcessor,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::failure::{self, Failed, Failure, LastFailure};
use crate::layers::Quiet;
use crate::otlp::{Sending, Transport};
use crate::{Config, ConfigError, OtelLayer, Signal, Swap, Timings, Tracer};

/// A hook given a signal.
pub type SignalHook = Arc<dyn Fn(Signal) + Send + Sync>;
/// A hook given the running export's meter provider, or none.
pub type MeterHook = Arc<dyn Fn(Option<&SdkMeterProvider>) + Send + Sync>;

/// What the export calls back into: the caller's counters and meters.
#[derive(Clone, Default)]
pub struct Hooks {
    /// A record a full queue had no room for.
    pub dropped: Option<SignalHook>,
    /// An export that failed.
    pub failed: Option<SignalHook>,
    /// The running export's meter provider when one starts, `None` when it
    /// stops: where the caller registers its instruments. Called with the
    /// export's lock held, so it must not call back into the [`Exporter`].
    pub meter: Option<MeterHook>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks")
            .field("dropped", &self.dropped.is_some())
            .field("failed", &self.failed.is_some())
            .field("meter", &self.meter.is_some())
            .finish()
    }
}

/// How the export is going.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportStatus {
    /// When an export last went through, Unix ms.
    pub last_export_at: Option<i64>,
    /// Records dropped since dropping began, and when it began: until an
    /// export goes through again.
    pub dropped: u64,
    pub dropping_since: Option<i64>,
    /// The last failure: the collector unreachable, its answer, or none
    /// in time; what kind; and when. Never a header's value.
    pub last_error: Option<String>,
    pub last_error_kind: Option<Failure>,
    pub last_error_at: Option<i64>,
}

/// What one running export's signals share.
#[derive(Debug, Default)]
struct Shared {
    /// All but the drops, which are counted without the lock.
    status: Mutex<ExportStatus>,
    dropped: AtomicU64,
    /// Unix ms; 0 while nothing is dropped.
    dropping_since: AtomicI64,
    /// Set as the export is discarded: no signal sends anything more, not
    /// even the collection the meter provider's shutdown makes.
    discarded: AtomicBool,
}

impl Shared {
    fn status(&self) -> ExportStatus {
        let mut status = self.status.lock().clone();
        status.dropped = self.dropped.load(Ordering::Relaxed);
        let since = self.dropping_since.load(Ordering::Relaxed);
        status.dropping_since = (status.dropped > 0 && since != 0).then_some(since);
        status
    }

    fn discarded(&self) -> bool {
        self.discarded.load(Ordering::Relaxed)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `attributes` as the SDK's resource.
pub(crate) fn otel_resource(attributes: &[(String, String)]) -> Resource {
    Resource::builder_empty()
        .with_attributes(
            attributes
                .iter()
                .map(|(k, v)| KeyValue::new(k.clone(), v.clone())),
        )
        .build()
}

/// The export of one program, on or off.
pub struct Exporter {
    swap: Swap,
    tracer: Tracer,
    resource: Vec<(String, String)>,
    hooks: Hooks,
    timings: Timings,
    running: Mutex<Option<Running>>,
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Exporter>();
};

impl std::fmt::Debug for Exporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exporter")
            .field("timings", &self.timings)
            .finish_non_exhaustive()
    }
}

/// An export going on: its own queues, exporters and providers. A swap
/// to another leaves it to drain to its own collector.
struct Running {
    config: Config,
    shared: Arc<Shared>,
    tracer: Option<SdkTracerProvider>,
    logger: Option<SdkLoggerProvider>,
    meter: Option<SdkMeterProvider>,
    spans: Option<mpsc::Sender<Msg<SpanData>>>,
    logs: Option<mpsc::Sender<Msg<LogItem>>>,
    /// The queues' tasks, aborted when what they hold is discarded.
    tasks: Vec<JoinHandle<()>>,
}

type LogItem = Box<(SdkLogRecord, InstrumentationScope)>;

enum Msg<T> {
    Item(T),
    /// Export what is queued now, then say so.
    Flush(oneshot::Sender<()>),
}

/// The exporters of a config, built, nothing started.
struct Built {
    resource: Resource,
    spans: Option<(opentelemetry_otlp::SpanExporter, Watch)>,
    logs: Option<(opentelemetry_otlp::LogExporter, Watch)>,
    metrics: Option<(opentelemetry_otlp::MetricExporter, Watch)>,
}

impl Exporter {
    /// Export with `resource`'s attributes on every record: logs through
    /// `swap`, the subscriber's slot, and spans through `tracer`, which
    /// the subscriber's [`crate::spans_layer`] sends to. Off until
    /// [`Exporter::apply`].
    pub fn new(
        swap: Swap,
        tracer: Tracer,
        resource: Vec<(String, String)>,
        hooks: Hooks,
        timings: Timings,
    ) -> Self {
        Self {
            swap,
            tracer,
            resource,
            hooks,
            timings,
            running: Mutex::default(),
        }
    }

    /// Export as `config` says from now on, or stop with `None`. The same
    /// config again changes nothing. Everything is checked and built
    /// before the running export is touched: on an error it goes on as it
    /// was. Builds only, with no network I/O; within a tokio runtime, as
    /// the export runs on it.
    pub fn apply(&self, config: Option<Config>) -> Result<(), ConfigError> {
        let mut running = self.running.lock();
        if running.as_ref().map(|r| &r.config) == config.as_ref() {
            return Ok(());
        }
        let started = match config {
            Some(config) => {
                let shared = Arc::<Shared>::default();
                let built = self.build(&config, &shared)?;
                Some(self.launch(config, shared, built))
            }
            None => None,
        };
        let old = running.take();
        match started {
            Some((now, layer)) => {
                tracing::info!(
                    endpoint = %now.config.endpoint_redacted(),
                    protocol = ?now.config.protocol,
                    traces = now.config.traces,
                    metrics = now.config.metrics,
                    logs = now.config.logs,
                    headers = ?now.config.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
                    "exporting telemetry over OTLP"
                );
                (self.swap)(Some(layer));
                self.tracer.set(
                    now.tracer
                        .as_ref()
                        .map(|p| p.tracer(self.scope_name().to_owned())),
                );
                if let Some(meter) = &self.hooks.meter {
                    meter(now.meter.as_ref());
                }
                *running = Some(now);
            }
            None => self.go_dark(),
        }
        drop(running);
        if let Some(old) = old {
            tokio::spawn(old.stop(self.timings));
        }
        Ok(())
    }

    /// Off now, and what is queued dropped unsent: for a person who turned
    /// the export off because of what it sends. The providers are shut on
    /// a thread of their own; nothing more reaches the collector.
    pub fn disable_discarding(&self) {
        let old = self.running.lock().take();
        self.go_dark();
        if let Some(old) = old {
            old.discard();
        }
    }

    /// Export what is queued and stop: for a program that is stopping.
    /// Waits [`SHUTDOWN_BUDGET`] at most.
    pub async fn shutdown(&self) {
        let old = self.running.lock().take();
        self.go_dark();
        if let Some(old) = old
            && tokio::time::timeout(SHUTDOWN_BUDGET, old.stop(self.timings))
                .await
                .is_err()
        {
            tracing::warn!(
                secs = SHUTDOWN_BUDGET.as_secs(),
                "the OTLP export did not finish before the program stopped; what it held is lost"
            );
        }
    }

    /// Export what is queued now, and wait for it (or the timeout): spans
    /// and logs at once.
    pub async fn flush(&self) {
        let (spans, logs) = {
            let running = self.running.lock();
            match running.as_ref() {
                Some(r) => (r.spans.clone(), r.logs.clone()),
                None => (None, None),
            }
        };
        flush_both(spans, logs, self.timings).await;
    }

    /// What is exported to, and how it is going; `None` while off.
    pub fn status(&self) -> Option<(Config, ExportStatus)> {
        let running = self.running.lock();
        running
            .as_ref()
            .map(|r| (r.config.clone(), r.shared.status()))
    }

    /// The resource attributes every export carries.
    pub fn resource(&self) -> &[(String, String)] {
        &self.resource
    }

    /// The timings the export runs on.
    pub fn timings(&self) -> Timings {
        self.timings
    }

    /// Nothing more goes to the subscriber's slot, the tracer or the
    /// caller's meters.
    fn go_dark(&self) {
        (self.swap)(None);
        self.tracer.set(None);
        if let Some(meter) = &self.hooks.meter {
            meter(None);
        }
    }

    /// The tracer's instrumentation scope: the service's name.
    fn scope_name(&self) -> &str {
        self.resource
            .iter()
            .find(|(k, _)| k == "service.name")
            .map_or("spoolframe-telemetry", |(_, v)| v.as_str())
    }

    /// `signal`'s watch, and the failure slot its exporter's client fills.
    fn watch(&self, signal: Signal, shared: &Arc<Shared>) -> Watch {
        Watch {
            signal,
            failed: self.hooks.failed.clone(),
            shared: shared.clone(),
            warned: Mutex::new((None, 0)),
            last: LastFailure::default(),
            timings: self.timings,
        }
    }

    /// Checks `config` and builds its exporters; starts nothing.
    fn build(&self, config: &Config, shared: &Arc<Shared>) -> Result<Built, ConfigError> {
        let wire = config.check()?;
        let transport = Transport::new(wire, self.timings.export_timeout, Sending::Retried)?;
        let resource = otel_resource(&self.resource);
        let mut built = Built {
            resource,
            spans: None,
            logs: None,
            metrics: None,
        };
        if config.traces {
            let watch = self.watch(Signal::Traces, shared);
            let mut exporter = transport.spans(&watch.last)?;
            exporter.set_resource(&built.resource);
            built.spans = Some((exporter, watch));
        }
        if config.logs {
            let watch = self.watch(Signal::Logs, shared);
            let mut exporter = transport.logs(&watch.last)?;
            exporter.set_resource(&built.resource);
            built.logs = Some((exporter, watch));
        }
        if config.metrics {
            let watch = self.watch(Signal::Metrics, shared);
            let exporter = transport.metrics(&watch.last)?;
            built.metrics = Some((exporter, watch));
        }
        Ok(built)
    }

    /// Starts what `built` holds: its queues' tasks and its providers.
    fn launch(&self, config: Config, shared: Arc<Shared>, built: Built) -> (Running, OtelLayer) {
        let mut running = Running {
            config,
            shared,
            tracer: None,
            logger: None,
            meter: None,
            spans: None,
            logs: None,
            tasks: Vec::new(),
        };
        if let Some((exporter, watch)) = built.spans {
            let (processor, tx) = self.queue(exporter, watch, &mut running.tasks);
            running.tracer = Some(
                SdkTracerProvider::builder()
                    .with_resource(built.resource.clone())
                    .with_sampler(running.config.sampler())
                    .with_span_processor(processor)
                    .build(),
            );
            running.spans = Some(tx);
        }
        if let Some((exporter, watch)) = built.logs {
            let (processor, tx) = self.queue(exporter, watch, &mut running.tasks);
            running.logger = Some(
                SdkLoggerProvider::builder()
                    .with_resource(built.resource.clone())
                    .with_log_processor(processor)
                    .build(),
            );
            running.logs = Some(tx);
        }
        if let Some((inner, watch)) = built.metrics {
            let reader =
                opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(
                    Watched { inner, watch },
                    opentelemetry_sdk::runtime::Tokio,
                )
                .with_interval(self.timings.metrics_every)
                .build();
            running.meter = Some(
                SdkMeterProvider::builder()
                    .with_resource(built.resource)
                    .with_reader(reader)
                    .build(),
            );
        }
        let logs = running
            .logger
            .as_ref()
            .map(opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new);
        let layer: OtelLayer = Box::new(Quiet(logs));
        (running, layer)
    }

    /// A signal's queue: its task, exporting what the processor queues,
    /// and the sender [`Exporter::flush`] asks through.
    fn queue<T: Item>(
        &self,
        exporter: T::Exporter,
        watch: Watch,
        tasks: &mut Vec<JoinHandle<()>>,
    ) -> (Bounded<T>, mpsc::Sender<Msg<T>>) {
        let (tx, rx) = mpsc::channel(self.timings.queue);
        let processor = Bounded {
            tx: tx.clone(),
            dropped: self.hooks.dropped.clone(),
            shared: watch.shared.clone(),
            signal: watch.signal,
        };
        tasks.push(tokio::spawn(export_queue(rx, exporter, watch)));
        (processor, tx)
    }
}

impl Running {
    /// Export what is queued, then shut the providers down, each within
    /// the export timeout. The SDK's shutdown blocks, so it runs off the
    /// runtime's threads.
    async fn stop(self, timings: Timings) {
        // At once, not one after the other: a dead collector costs one
        // wait, not two (review 2026-10-11 L44).
        flush_both(self.spans.clone(), self.logs.clone(), timings).await;
        let (tracer, logger, meter) = (self.tracer, self.logger, self.meter);
        let shut = tokio::task::spawn_blocking(move || shut(tracer, logger, meter));
        if tokio::time::timeout(timings.export_timeout * 2, shut)
            .await
            .is_err()
        {
            tracing::warn!("the OTLP export did not stop in time; what it held is lost");
        }
    }

    /// Stop now: no signal sends anything more, the queues' tasks are
    /// aborted with what they hold, and the providers are shut on a thread
    /// of their own, which needs no runtime.
    fn discard(self) {
        self.shared.discarded.store(true, Ordering::Relaxed);
        for task in &self.tasks {
            task.abort();
        }
        let (tracer, logger, meter) = (self.tracer, self.logger, self.meter);
        let spawned = std::thread::Builder::new()
            .name("otlp-discard".into())
            .spawn(move || shut(tracer, logger, meter));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot shut the OTLP export's providers down");
        }
    }
}

fn shut(
    tracer: Option<SdkTracerProvider>,
    logger: Option<SdkLoggerProvider>,
    meter: Option<SdkMeterProvider>,
) {
    if let Some(meter) = meter {
        let _ = meter.shutdown();
    }
    if let Some(tracer) = tracer {
        let _ = tracer.shutdown();
    }
    if let Some(logger) = logger {
        let _ = logger.shutdown();
    }
}

async fn flush_both(
    spans: Option<mpsc::Sender<Msg<SpanData>>>,
    logs: Option<mpsc::Sender<Msg<LogItem>>>,
    timings: Timings,
) {
    tokio::join!(flush(spans, timings), flush(logs, timings));
}

/// The most a program's shutdown waits for its exports: what a dead
/// collector holds is lost after it, rather than a restart in place
/// waiting a minute for nothing (review 2026-10-11 L44).
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

async fn flush<T>(tx: Option<mpsc::Sender<Msg<T>>>, timings: Timings) {
    let Some(tx) = tx else {
        return;
    };
    let (done, wait) = oneshot::channel();
    let asked = tokio::time::timeout(timings.export_timeout, tx.send(Msg::Flush(done))).await;
    if matches!(asked, Ok(Ok(()))) {
        let _ = tokio::time::timeout(timings.export_timeout * 2, wait).await;
    }
}

/// One signal's exports: whether they may still send, and their failures,
/// counted and warned of now and then.
struct Watch {
    signal: Signal,
    failed: Option<SignalHook>,
    shared: Arc<Shared>,
    /// When the last warning was, and the failures since.
    warned: Mutex<(Option<Instant>, u64)>,
    /// What this signal's HTTP client met.
    last: LastFailure,
    timings: Timings,
}

impl Watch {
    fn ok(&self) {
        self.shared.status.lock().last_export_at = Some(now_ms());
        self.shared.dropping_since.store(0, Ordering::Relaxed);
        self.shared.dropped.store(0, Ordering::Relaxed);
    }

    /// How an export went: `Ok`, its error, or `None` for no answer in
    /// time.
    fn exported(&self, result: Option<&OTelSdkResult>) {
        match result {
            // Ok, but its client may have met a web page's 2xx, which it
            // only recorded.
            Some(Ok(())) => {
                let page = self.last.lock().take();
                match page {
                    Some(failed) => self.failed(failed),
                    None => self.ok(),
                }
            }
            Some(Err(e)) => self.failed(failure::of_export(e, &self.last)),
            None => self.failed(failure::of_timeout(&self.last, self.timings.export_timeout)),
        }
    }

    fn failed(&self, failed: Failed) {
        if let Some(hook) = &self.failed {
            hook(self.signal);
        }
        let error = format!("{}: {failed}", self.signal.as_str());
        {
            let mut status = self.shared.status.lock();
            status.last_error = Some(error.clone());
            status.last_error_kind = Some(failed.kind);
            status.last_error_at = Some(now_ms());
        }
        let mut warned = self.warned.lock();
        warned.1 += 1;
        if warned
            .0
            .is_none_or(|at| at.elapsed() >= self.timings.warn_every)
        {
            tracing::warn!(
                signal = self.signal.as_str(),
                failures = warned.1,
                %error,
                "OTLP export failed; it goes on, and says so again in a minute at most"
            );
            *warned = (Some(Instant::now()), 0);
        }
    }
}

/// What a queue holds, and the exporter that sends it out: a queue of
/// spans can only be given a span exporter, and one of logs a log one.
trait Item: Sized + Send + 'static {
    type Exporter: Send + Sync + 'static;
    fn export(
        exporter: &Self::Exporter,
        batch: Vec<Self>,
    ) -> impl Future<Output = OTelSdkResult> + Send;
}

impl Item for SpanData {
    type Exporter = opentelemetry_otlp::SpanExporter;
    async fn export(exporter: &Self::Exporter, batch: Vec<Self>) -> OTelSdkResult {
        exporter.export(batch).await
    }
}

impl Item for LogItem {
    type Exporter = opentelemetry_otlp::LogExporter;
    async fn export(exporter: &Self::Exporter, batch: Vec<Self>) -> OTelSdkResult {
        let refs: Vec<(&SdkLogRecord, &InstrumentationScope)> =
            batch.iter().map(|item| (&item.0, &item.1)).collect();
        exporter.export(LogBatch::new(&refs)).await
    }
}

/// Batches from `rx`, exported until every sender is gone.
async fn export_queue<T: Item>(
    mut rx: mpsc::Receiver<Msg<T>>,
    exporter: T::Exporter,
    watch: Watch,
) {
    let timings = watch.timings;
    // Never 0: `recv_many` takes a limit of 0 for a closed channel.
    let size = timings.batch.max(1);
    let mut batch: Vec<T> = Vec::with_capacity(size);
    let mut received: Vec<Msg<T>> = Vec::with_capacity(size);
    let mut tick = flush_ticker(timings.flush_every);
    loop {
        tokio::select! {
            n = rx.recv_many(&mut received, size - batch.len()) => {
                if n == 0 {
                    send(&exporter, &watch, &mut batch, size).await;
                    return;
                }
                // In order: a flush exports what was queued before it.
                for msg in received.drain(..) {
                    match msg {
                        Msg::Item(item) => {
                            batch.push(item);
                            if batch.len() >= size {
                                send(&exporter, &watch, &mut batch, size).await;
                            }
                        }
                        Msg::Flush(done) => {
                            send(&exporter, &watch, &mut batch, size).await;
                            let _ = done.send(());
                        }
                    }
                }
            }
            _ = tick.tick() => send(&exporter, &watch, &mut batch, size).await,
        }
    }
}

/// A ticker whose first tick is one full `every` away. `interval` ticks at
/// once, so items queued before the task first ran went out right away.
fn flush_ticker(every: Duration) -> tokio::time::Interval {
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

/// Exports `batch`, leaving a fresh one of `size` in its place; drops it
/// unsent once the export is discarded.
async fn send<T: Item>(exporter: &T::Exporter, watch: &Watch, batch: &mut Vec<T>, size: usize) {
    if batch.is_empty() {
        return;
    }
    if watch.shared.discarded() {
        batch.clear();
        return;
    }
    let taken = std::mem::replace(batch, Vec::with_capacity(size));
    let timeout = watch.timings.export_timeout;
    let exported = tokio::time::timeout(timeout, T::export(exporter, taken)).await;
    watch.exported(exported.as_ref().ok());
}

/// A processor that only queues: never waits, drops (and counts) what a
/// full queue has no room for.
struct Bounded<T> {
    tx: mpsc::Sender<Msg<T>>,
    dropped: Option<SignalHook>,
    shared: Arc<Shared>,
    signal: Signal,
}

impl<T> std::fmt::Debug for Bounded<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bounded")
            .field("signal", &self.signal)
            .finish_non_exhaustive()
    }
}

impl<T> Bounded<T> {
    fn queue(&self, item: T) {
        if self.tx.try_send(Msg::Item(item)).is_err() {
            if let Some(dropped) = &self.dropped {
                dropped(self.signal);
            }
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            // The first drop since the last export says when it began.
            if self.shared.dropping_since.load(Ordering::Relaxed) == 0 {
                let _ = self.shared.dropping_since.compare_exchange(
                    0,
                    now_ms(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
        }
    }
}

impl SpanProcessor for Bounded<SpanData> {
    fn on_start(&self, _span: &mut Span, _cx: &opentelemetry::Context) {}

    fn on_end(&self, span: SpanData) {
        self.queue(span);
    }

    /// The queue is flushed by [`Exporter::flush`] and at shutdown, from
    /// the runtime: never by blocking a thread here.
    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
}

impl LogProcessor for Bounded<LogItem> {
    fn emit(&self, record: &mut SdkLogRecord, scope: &InstrumentationScope) {
        self.queue(Box::new((record.clone(), scope.clone())));
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }
}

/// The metric exporter, its failures watched.
struct Watched {
    inner: opentelemetry_otlp::MetricExporter,
    watch: Watch,
}

impl std::fmt::Debug for Watched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watched").finish_non_exhaustive()
    }
}

impl PushMetricExporter for Watched {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        if self.watch.shared.discarded() {
            return Ok(());
        }
        let exported = self.inner.export(metrics).await;
        self.watch.exported(Some(&exported));
        exported
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first flush waits a full period: CI run 726 on PR #102 saw a
    /// span queued before the task started exported at once.
    #[tokio::test(start_paused = true)]
    async fn flush_ticker_first_tick_waits_a_full_period() {
        let every = Duration::from_secs(600);
        let mut tick = flush_ticker(every);
        let early = tokio::time::timeout(every - Duration::from_millis(1), tick.tick()).await;
        assert!(early.is_err(), "ticked before {every:?}");
        tokio::time::timeout(Duration::from_millis(1), tick.tick())
            .await
            .expect("ticks at one period");
    }

    /// Spans and logs are flushed at once: a collector that never
    /// answers costs one wait, not two (review 2026-10-11 L44).
    #[tokio::test(start_paused = true)]
    async fn spans_and_logs_flush_at_once() {
        let timings = Timings::default();
        let (spans, _spans_held) = mpsc::channel::<Msg<SpanData>>(4);
        let (logs, _logs_held) = mpsc::channel::<Msg<LogItem>>(4);
        let began = tokio::time::Instant::now();
        flush_both(Some(spans), Some(logs), timings).await;
        let took = began.elapsed();
        assert!(took >= timings.export_timeout * 2, "{took:?}");
        assert!(took < timings.export_timeout * 3, "{took:?}");
    }
}
