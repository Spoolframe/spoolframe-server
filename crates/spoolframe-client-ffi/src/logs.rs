//! The core's log, handed to the app ([`set_log_sink`]): Android shows
//! nothing a library writes to stderr, so `SPOOLFRAME_RUST_LOG` alone
//! leaves an Android app's core silent.
//!
//! Only the Spoolframe crates' events are handed over (targets starting
//! `spoolframe`): their fields are checked to carry no secret (tokens,
//! passwords, PINs, recovery phrases and codes are never logged, and the
//! SDK's `Debug` of those says `<redacted>`). Other crates' events, which
//! nobody here has checked, are never handed to the app.

use std::cell::Cell;
use std::fmt::{self, Write as _};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::{FilterExt as _, filter_fn};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

use crate::error::{SpoolError, invalid};

/// How severe a log line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<&Level> for LogLevel {
    fn from(level: &Level) -> Self {
        match *level {
            Level::ERROR => Self::Error,
            Level::WARN => Self::Warn,
            Level::INFO => Self::Info,
            Level::DEBUG => Self::Debug,
            Level::TRACE => Self::Trace,
        }
    }
}

/// Where the core's log lines go: the app's log (Android's `Log`, Apple's
/// `Logger`).
///
/// Called on a thread of the core's own, never one that runs requests,
/// one line at a time. A sink that blocks delays only the lines after
/// it; past 1024 waiting, lines are dropped. A line it throws on is lost,
/// and the log goes on. How many were lost comes after the lines that
/// waited: with the next line, or a second later if none comes.
#[uniffi::export(with_foreign)]
pub trait LogSink: Send + Sync {
    /// One event: its level, its target (the Rust module,
    /// `spoolframe_client_sdk::link`), and its message with its fields
    /// after it (`dropping it server=…`).
    fn log(&self, level: LogLevel, target: String, message: String);
}

/// Hand the core's log lines at `filter` or above to `sink`, from now on.
/// `filter` is a `tracing` filter: a level (`info`) or per-target levels
/// (`spoolframe_client_sdk=debug,info`). Only the Spoolframe crates'
/// lines are handed over, whatever it names.
///
/// Once per process: true when `sink` is in place, false (and `sink` is
/// not used) when a log already was (an earlier call, or
/// `SPOOLFRAME_RUST_LOG` at an earlier `open`). Call it before
/// `SpoolClient.open`. With `SPOOLFRAME_RUST_LOG` set, the core also
/// writes its log to stderr as before. `InvalidInput` for a filter that
/// does not parse.
#[uniffi::export]
pub fn set_log_sink(sink: Arc<dyn LogSink>, filter: String) -> Result<bool, SpoolError> {
    let forward = layer(sink, &filter)?;
    let stderr = std::env::var("SPOOLFRAME_RUST_LOG").ok().map(|filter| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(EnvFilter::new(filter))
    });
    let subscriber = tracing_subscriber::registry().with(forward).with(stderr);
    let installed = tracing::subscriber::set_global_default(subscriber).is_ok();
    if installed {
        // The `log` crate's records too, unless another library's logger
        // has them: that leaves the sink in place all the same.
        let _ = tracing_log::LogTracer::init();
    }
    Ok(installed)
}

/// The layer that hands `sink` the events `filter` lets through, and the
/// thread it hands them over on. The thread ends when the layer is
/// dropped.
fn layer<S>(sink: Arc<dyn LogSink>, filter: &str) -> Result<impl Layer<S>, SpoolError>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let filter = EnvFilter::try_new(filter).map_err(|e| invalid(filter, e))?;
    // In the filter, not only at the event: another crate's call site is
    // then never enabled for the sink, and its fields never formatted.
    let ours = filter_fn(|meta| meta.target().starts_with("spoolframe"));
    let (lines, waiting) = sync_channel(WAITING);
    let dropped = Arc::new(AtomicU64::new(0));
    let counted = dropped.clone();
    std::thread::Builder::new()
        .name("spoolframe-log".into())
        .spawn(move || deliver(waiting, sink, counted))
        .map_err(thread_failed)?;
    Ok(Forward { lines, dropped }.with_filter(filter.and(ours)))
}

/// The log thread did not start: the core's failure, not the app's input.
fn thread_failed(e: std::io::Error) -> SpoolError {
    SpoolError::Unavailable {
        message: format!("the log thread did not start: {e}"),
    }
}

/// The lines that may wait for the sink.
const WAITING: usize = 1024;

/// How long the sink waits, with nothing else to tell it, before it is
/// told of lines lost.
const LOST_TOLD_AFTER: Duration = Duration::from_secs(1);

struct Line {
    level: LogLevel,
    target: String,
    message: String,
    /// Lines lost just before this one.
    lost_before: u64,
}

thread_local! {
    /// On the thread that calls the sink: an event the sink's own call
    /// makes (the bindings' own logging) is not handed back to it.
    static DELIVERING: Cell<bool> = const { Cell::new(false) };
}

/// Hand `sink` each line. A line it throws on (UniFFI lifts a Kotlin or
/// Swift exception from this callback, which has no error type, as a
/// panic) is counted as lost, and the next one is handed over.
fn deliver(waiting: Receiver<Line>, sink: Arc<dyn LogSink>, dropped: Arc<AtomicU64>) {
    DELIVERING.set(true);
    let hand = |level, target, message| {
        catch_unwind(AssertUnwindSafe(|| sink.log(level, target, message))).is_ok()
    };
    // Lines lost and not told yet.
    let mut untold = 0;
    // A sink that threw on the warning is told again with the next line,
    // not each time the log is idle: one that always throws is not called
    // once a second for ever with nothing new.
    let mut tell_when_idle = true;
    loop {
        match waiting.recv_timeout(LOST_TOLD_AFTER) {
            Ok(line) => {
                // Lost after every line queued before this one, and
                // before it.
                untold += line.lost_before;
                tell_when_idle = tell_lost(&hand, &mut untold);
                if !hand(line.level, line.target, line.message) {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Nothing waits: every line queued before the loss is handed.
            Err(RecvTimeoutError::Timeout) => {
                untold += dropped.swap(0, Ordering::Relaxed);
                if tell_when_idle {
                    tell_when_idle = tell_lost(&hand, &mut untold);
                }
            }
            // The layer is gone: what it lost last is told all the same.
            Err(RecvTimeoutError::Disconnected) => {
                untold += dropped.swap(0, Ordering::Relaxed);
                tell_lost(&hand, &mut untold);
                return;
            }
        }
    }
}

/// Tell the sink, through `hand`, of the `untold` lines lost, if any.
/// False when it threw on the warning: that is no line lost of its own,
/// and the count stays untold.
fn tell_lost(hand: &impl Fn(LogLevel, String, String) -> bool, untold: &mut u64) -> bool {
    if *untold == 0 {
        return true;
    }
    let told = hand(
        LogLevel::Warn,
        module_path!().to_owned(),
        format!("log lines dropped: {untold} (the sink fell behind or failed)"),
    );
    if told {
        *untold = 0;
    }
    told
}

struct Forward {
    lines: SyncSender<Line>,
    dropped: Arc<AtomicU64>,
}

impl<S: Subscriber> Layer<S> for Forward {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        // An event from a thread-local's destructor finds it gone: that
        // is no sink's call.
        if DELIVERING.try_with(Cell::get).unwrap_or(false) {
            return;
        }
        let meta = event.metadata();
        let mut message = Message::default();
        event.record(&mut message);
        let line = Line {
            level: meta.level().into(),
            target: meta.target().to_owned(),
            message: message.text(),
            lost_before: self.dropped.swap(0, Ordering::Relaxed),
        };
        // Never waits: an event is made on the runtime's threads too. A
        // line not queued (the queue full, or the thread gone) is lost,
        // and so are those it would have told of: counted again.
        if let Err(TrySendError::Full(line) | TrySendError::Disconnected(line)) =
            self.lines.try_send(line)
        {
            self.dropped
                .fetch_add(1 + line.lost_before, Ordering::Relaxed);
        }
    }
}

/// An event's `message`, then its other fields as `name=value`.
#[derive(Default)]
struct Message {
    message: String,
    fields: String,
}

impl Message {
    fn text(self) -> String {
        match (self.message.is_empty(), self.fields.is_empty()) {
            (_, true) => self.message,
            (true, false) => self.fields,
            (false, false) => format!("{} {}", self.message, self.fields),
        }
    }
}

impl Visit for Message {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.record_debug(field, &format_args!("{value}"));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
            return;
        }
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(self.fields, "{}={value:?}", field.name());
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::sync::Mutex;
    use std::sync::mpsc::{Sender, channel};
    use std::time::Duration;

    use super::*;

    struct Lines(Mutex<Sender<(LogLevel, String, String)>>);

    impl LogSink for Lines {
        fn log(&self, level: LogLevel, target: String, message: String) {
            let _ = self.0.lock().unwrap().send((level, target, message));
        }
    }

    /// The first line the sink is handed when `emit` runs under a log
    /// filtered by `filter`.
    fn first_line(filter: &str, emit: impl FnOnce()) -> (LogLevel, String, String) {
        let (sent, lines) = channel();
        let sink = Arc::new(Lines(Mutex::new(sent)));
        let subscriber = tracing_subscriber::registry().with(layer(sink, filter).unwrap());
        tracing::subscriber::with_default(subscriber, emit);
        lines
            .recv_timeout(Duration::from_secs(5))
            .expect("a line reaches the sink")
    }

    /// A line at the filter's level is handed over, with its fields; one
    /// below it is not (it would have come first).
    #[test]
    fn the_sink_gets_lines_at_the_filters_level_and_not_below() {
        let line = first_line("spoolframe_client_sdk=info", || {
            tracing::debug!(target: "spoolframe_client_sdk", "below the filter");
            tracing::info!(target: "spoolframe_client_sdk", server = "abc", "at the filter");
        });
        assert_eq!(
            line,
            (
                LogLevel::Info,
                "spoolframe_client_sdk".to_owned(),
                "at the filter server=abc".to_owned()
            )
        );
    }

    /// Another crate's line is never handed over, whatever the filter.
    #[test]
    fn only_spoolframes_lines_reach_the_sink() {
        let line = first_line("trace", || {
            tracing::error!(target: "iroh::endpoint", "another crate's");
            tracing::warn!(target: "spoolframe_hls_bridge", "ours");
        });
        assert_eq!(line.1, "spoolframe_hls_bridge");
    }

    /// Every line the sink is handed when `emit` runs under a log
    /// filtered by `filter`, until none comes for `quiet`. The log stays
    /// in place until then, as an app's does.
    fn lines_while(
        filter: &str,
        sink: impl FnOnce(Sender<(LogLevel, String, String)>) -> Arc<dyn LogSink>,
        emit: impl FnOnce(),
        quiet: Duration,
    ) -> Vec<(LogLevel, String, String)> {
        let (sent, lines) = channel();
        let subscriber = tracing_subscriber::registry().with(layer(sink(sent), filter).unwrap());
        let _in_place = tracing::subscriber::set_default(subscriber);
        emit();
        std::iter::from_fn(|| lines.recv_timeout(quiet).ok()).collect()
    }

    /// A sink that throws (UniFFI lifts a Kotlin or Swift exception from
    /// a callback with no error type as a panic) loses that line, not the
    /// log: the next line still reaches it, and it is told one was lost.
    #[test]
    fn a_sink_that_panics_on_a_line_still_gets_the_next() {
        struct PanicsOnce(Lines, std::sync::atomic::AtomicBool);
        impl LogSink for PanicsOnce {
            fn log(&self, level: LogLevel, target: String, message: String) {
                if !self.1.swap(true, Ordering::Relaxed) {
                    panic!("the app's logger threw");
                }
                self.0.log(level, target, message);
            }
        }
        let lines = lines_while(
            "info",
            |sent| Arc::new(PanicsOnce(Lines(Mutex::new(sent)), false.into())),
            || {
                tracing::info!(target: "spoolframe_client_sdk", "the first");
                tracing::info!(target: "spoolframe_client_sdk", "the second");
            },
            Duration::from_secs(3),
        );
        let messages: Vec<&str> = lines.iter().map(|(_, _, m)| m.as_str()).collect();
        assert!(messages.contains(&"the second"), "{messages:?}");
        assert!(
            messages.contains(&"log lines dropped: 1 (the sink fell behind or failed)"),
            "{messages:?}"
        );
    }

    /// A sink that throws on every line, the warning of lines lost too,
    /// is not called again and again while the log is idle: the warning
    /// it threw on is no line lost of its own, and waits for the next
    /// line.
    #[test]
    fn a_sink_that_throws_on_the_warning_is_not_retried_while_idle() {
        struct AlwaysThrows(Sender<(LogLevel, String, String)>);
        impl LogSink for AlwaysThrows {
            fn log(&self, level: LogLevel, target: String, message: String) {
                let _ = self.0.send((level, target, message));
                panic!("the app's logger threw");
            }
        }
        let (sent, calls) = channel();
        let sink = Arc::new(AlwaysThrows(sent));
        let subscriber = tracing_subscriber::registry().with(layer(sink, "info").unwrap());
        let _in_place = tracing::subscriber::set_default(subscriber);
        tracing::info!(target: "spoolframe_client_sdk", "the only line");
        // The line, then (after an idle wait) the warning it was lost.
        let wait = LOST_TOLD_AFTER * 3;
        let first = calls.recv_timeout(wait).expect("the line").2;
        let second = calls.recv_timeout(wait).expect("the warning").2;
        assert_eq!(
            (first.as_str(), second.as_str()),
            (
                "the only line",
                "log lines dropped: 1 (the sink fell behind or failed)"
            )
        );
        // Three more idle waits: nothing new, so no call.
        let again = calls.recv_timeout(wait).ok();
        assert_eq!(again, None, "the sink was called again while idle");
    }

    /// Another crate's call sites are never even enabled for the sink:
    /// their fields are never formatted, and they cost nothing.
    #[test]
    fn other_crates_call_sites_are_not_enabled() {
        let (sent, _lines) = channel();
        let sink = Arc::new(Lines(Mutex::new(sent)));
        let subscriber = tracing_subscriber::registry().with(layer(sink, "trace").unwrap());
        let enabled = tracing::subscriber::with_default(subscriber, || {
            (
                tracing::enabled!(target: "iroh::endpoint", tracing::Level::ERROR),
                tracing::enabled!(target: "spoolframe_client_sdk", tracing::Level::ERROR),
            )
        });
        assert_eq!(enabled, (false, true));
    }

    /// A sink that falls behind: the lines already waiting come first,
    /// then how many were dropped, then the lines after. With nothing
    /// after, it is told anyway, a moment later.
    #[test]
    fn the_dropped_count_comes_after_the_lines_that_waited() {
        struct Held(Lines, Mutex<Option<Receiver<()>>>);
        impl LogSink for Held {
            fn log(&self, level: LogLevel, target: String, message: String) {
                if let Some(release) = self.1.lock().unwrap().take() {
                    let _ = release.recv();
                }
                self.0.log(level, target, message);
            }
        }
        let (release, held) = sync_channel(0);
        let lines = lines_while(
            "info",
            |sent| Arc::new(Held(Lines(Mutex::new(sent)), Mutex::new(Some(held)))),
            || {
                // The first is in the sink, held; then the queue fills,
                // and three more are dropped.
                for n in 0..=WAITING + 3 {
                    tracing::info!(target: "spoolframe_client_sdk", "{n}");
                    if n == 0 {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                release.send(()).unwrap();
            },
            Duration::from_secs(5),
        );
        let messages: Vec<&str> = lines.iter().map(|(_, _, m)| m.as_str()).collect();
        let waited: Vec<String> = (0..=WAITING).map(|n| n.to_string()).collect();
        assert_eq!(
            messages[..=WAITING],
            waited,
            "the lines that waited, in order"
        );
        assert_eq!(
            messages[WAITING + 1..],
            ["log lines dropped: 3 (the sink fell behind or failed)"]
        );
    }

    /// Another library's `log` logger, in place before the sink, does
    /// not stop it: the sink is in place and says so. A second sink is
    /// refused. Process-wide, as nextest runs each test.
    #[test]
    fn a_sink_goes_in_beside_a_log_logger_already_in_place() {
        struct Quiet;
        impl log::Log for Quiet {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                false
            }
            fn log(&self, _: &log::Record<'_>) {}
            fn flush(&self) {}
        }
        log::set_logger(&Quiet).unwrap();
        let (sent, lines) = channel();
        let sink = Arc::new(Lines(Mutex::new(sent)));
        assert_eq!(set_log_sink(sink, "info".into()), Ok(true));
        tracing::info!(target: "spoolframe_client_sdk", "in place");
        let line = lines.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(line.2, "in place");
        let (again, _) = channel();
        let second = Arc::new(Lines(Mutex::new(again)));
        assert_eq!(set_log_sink(second, "info".into()), Ok(false));
    }

    #[test]
    fn a_filter_that_does_not_parse_is_refused() {
        let (sent, _lines) = channel();
        let sink = Arc::new(Lines(Mutex::new(sent)));
        let refused = layer::<tracing_subscriber::Registry>(sink, "spoolframe=loud").err();
        assert!(
            matches!(refused, Some(SpoolError::InvalidInput { .. })),
            "{refused:?}"
        );
    }
}
