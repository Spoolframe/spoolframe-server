//! The last log lines, in memory (P3-14), for the web UI's Logs page: a
//! `tracing` layer beside the one writing to stderr, under the same
//! filter, so it holds what the journal holds and nothing more.
//!
//! A page follows new lines by asking again with the cursor it was given
//! (`after`): the admin API has no subscriptions, and a poll every few
//! seconds is what the page's other numbers do too.

use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use spoolframe_admin_api::{LogLevel, LogLine, LogPage, LogQuery};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// `logs.buffer_lines` when left out.
pub const DEFAULT_LINES: usize = 5000;
/// What a page gets when it does not say.
pub const DEFAULT_PAGE: usize = 500;

/// The ring of the last lines.
#[derive(Debug)]
pub struct LogRing {
    inner: Mutex<Ring>,
}

#[derive(Debug)]
struct Ring {
    lines: VecDeque<LogLine>,
    capacity: usize,
    /// The next line's number: lines are numbered from 1, never again.
    next: u64,
}

impl Default for LogRing {
    fn default() -> Self {
        Self::new(DEFAULT_LINES)
    }
}

pub fn level_of(level: &Level) -> LogLevel {
    match *level {
        Level::ERROR => LogLevel::Error,
        Level::WARN => LogLevel::Warn,
        Level::INFO => LogLevel::Info,
        Level::DEBUG => LogLevel::Debug,
        Level::TRACE => LogLevel::Trace,
    }
}

/// How severe: lower is worse.
fn severity(level: LogLevel) -> u8 {
    match level {
        LogLevel::Error => 0,
        LogLevel::Warn => 1,
        LogLevel::Info => 2,
        LogLevel::Debug => 3,
        LogLevel::Trace => 4,
    }
}

impl LogRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Ring {
                lines: VecDeque::with_capacity(capacity.min(DEFAULT_LINES)),
                capacity: capacity.max(1),
                next: 1,
            }),
        }
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Ring> {
        self.inner.lock()
    }

    /// Keep the last `capacity` lines from now on: a smaller ring drops
    /// the oldest at once (`logs.buffer_lines` is live).
    pub fn set_capacity(&self, capacity: usize) {
        let mut ring = self.lock();
        ring.capacity = capacity.max(1);
        while ring.lines.len() > ring.capacity {
            ring.lines.pop_front();
        }
    }

    pub fn capacity(&self) -> usize {
        self.lock().capacity
    }

    pub fn push(&self, at: i64, level: LogLevel, target: &str, text: String) {
        let mut ring = self.lock();
        let seq = ring.next;
        ring.next += 1;
        if ring.lines.len() == ring.capacity {
            ring.lines.pop_front();
        }
        ring.lines.push_back(LogLine {
            seq,
            at,
            level,
            target: target.to_owned(),
            text,
        });
    }

    /// The lines `query` asks for, oldest first: after its cursor, or else
    /// the last ones; at least as severe as its level, and containing its
    /// text (any case).
    pub fn page(&self, query: &LogQuery) -> LogPage {
        let ring = self.lock();
        let limit = query
            .limit
            .map_or(DEFAULT_PAGE, |l| l as usize)
            .clamp(1, ring.capacity);
        let text = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
        let wanted = |line: &LogLine| {
            query
                .level
                .is_none_or(|level| severity(line.level) <= severity(level))
                && text.as_deref().is_none_or(|t| {
                    line.text.to_lowercase().contains(t) || line.target.to_lowercase().contains(t)
                })
        };
        let newest = ring.next - 1;
        let oldest = ring.lines.front().map_or(ring.next, |l| l.seq);
        let (lines, missed) = match query.after {
            Some(after) => {
                let lines: Vec<LogLine> = ring
                    .lines
                    .iter()
                    .filter(|l| l.seq > after)
                    .filter(|l| wanted(l))
                    .take(limit)
                    .cloned()
                    .collect();
                // Lines after the cursor that the ring no longer has.
                (lines, after + 1 < oldest && after < newest)
            }
            None => {
                let mut lines: Vec<LogLine> = ring
                    .lines
                    .iter()
                    .rev()
                    .filter(|l| wanted(l))
                    .take(limit)
                    .cloned()
                    .collect();
                lines.reverse();
                (lines, false)
            }
        };
        // Taken whole: where the next ask starts. Cut short by the limit:
        // the last line given.
        let next = match (query.after, lines.last()) {
            (Some(_), Some(last)) if lines.len() == limit => last.seq,
            _ => newest,
        };
        LogPage {
            lines,
            next,
            missed,
            capacity: ring.capacity as u32,
        }
    }
}

/// The filter when `SPOOLFRAME_LOG` does not give one: `level`, and only
/// errors from iroh's net report. Behind a NAT that maps ports per
/// destination it warns of it at every report, about every 20 s, which
/// was nearly every WARN of a day; the condition is the
/// `spoolframe_nat_mapping_varies` gauge instead, logged once when it
/// changes. iroh's other warnings stay.
pub fn default_filter(level: &str) -> String {
    format!("{level},iroh::net_report::report=error")
}

/// Whether stderr's lines are coloured: only at a terminal. Under systemd
/// stderr is the journal, which keeps the escape codes as text
/// (`\x1b[33m WARN`). `no_color` is `NO_COLOR`, which turns them off at a
/// terminal too, as `tracing_subscriber` does on its own.
pub fn colours(terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    terminal && no_color.is_none_or(|v| v.is_empty())
}

/// Lines the stderr thread may have waiting before a line logged waits
/// for room: about 30 MB of lines of 250 bytes, which only a burst far
/// past any the server logs fills.
const STDERR_LINES: usize = 128_000;

/// How long a line logged into a full queue waits for room before the
/// queue is taken as stuck (stderr taking nothing): the lines logged from
/// then on are dropped and counted, with no wait, until the thread takes
/// lines again.
const ROOM_WAIT: Duration = Duration::from_secs(1);

/// How long an orderly stop or restart waits for the lines logged before
/// it to be written ([`flush`]).
pub const STOP_WAIT: Duration = Duration::from_secs(5);

/// How long a forced stop (a second signal) waits for them.
pub const FORCED_WAIT: Duration = Duration::from_secs(1);

/// The server's stderr thread, once [`stderr`] made it.
static STDERR: Mutex<Option<OffThread>> = Mutex::new(None);

/// A writer that hands each line to a thread of its own that writes it to
/// its output, so that a task that logs never waits on stderr (review
/// R3-7): a pipe whose reader is slow, the journal under load, a terminal
/// held by a scroll lock. Made by [`off_thread`]; each clone hands its
/// lines to the same thread, and [`OffThread::stop`] ends it.
#[derive(Clone)]
pub struct OffThread(Arc<Queue>);

/// The lines waiting for the thread, and what wakes either side.
struct Queue {
    state: Mutex<Waiting>,
    /// The thread took lines, or stopped: a line waiting for room goes on.
    room: Condvar,
    /// A line came, or the stop: the thread goes on.
    lines: Condvar,
    /// The thread wrote the last line and ended.
    ended: Condvar,
    limit: usize,
    room_wait: Duration,
}

#[derive(Default)]
struct Waiting {
    lines: VecDeque<Vec<u8>>,
    /// Lines dropped while the queue was stuck, not yet told of.
    dropped: u64,
    /// A line waited [`ROOM_WAIT`] for room and got none: the next ones
    /// are dropped at once until the thread takes lines again.
    stuck: bool,
    /// Stopping: no line is taken from now on, and the thread ends once
    /// it wrote those waiting.
    stopping: bool,
    ended: bool,
}

/// [`OffThread`] writing to `to`, with up to `lines` waiting in order for
/// its thread. Past those a line logged waits up to `room_wait` for room,
/// so a burst is slowed down rather than cut. A queue still full after
/// that is stuck (stderr takes nothing): its lines are dropped at once,
/// and counted in a line of their own once the thread writes again, so a
/// stuck stderr holds a thread that logs once, and for `room_wait` at
/// most, never for good.
pub fn off_thread<W>(to: W, lines: usize, room_wait: Duration) -> OffThread
where
    W: std::io::Write + Send + 'static,
{
    let queue = Arc::new(Queue {
        state: Mutex::new(Waiting::default()),
        room: Condvar::new(),
        lines: Condvar::new(),
        ended: Condvar::new(),
        limit: lines.max(1),
        room_wait,
    });
    let writes = queue.clone();
    let spawned = std::thread::Builder::new()
        .name("spoolframe-log".into())
        .spawn(move || writes.write_all_to(to));
    if let Err(e) = spawned {
        // No thread: nothing is written, and nothing waits for room.
        let mut state = queue.state.lock();
        state.stopping = true;
        state.ended = true;
        drop(state);
        eprintln!("cannot start the log's thread; the log is not written to stderr: {e}");
    }
    OffThread(queue)
}

impl OffThread {
    /// Hand `line` to the thread.
    fn push(&self, line: &[u8]) {
        let queue = &*self.0;
        let mut state = queue.state.lock();
        if state.stopping {
            return;
        }
        if state.lines.len() >= queue.limit && !state.stuck {
            // BLOCKING-ON-ASYNC: any task that logs, on an async worker:
            // waits for the log's thread to take lines, for `room_wait`
            // (a second) at most and once per stuck stderr, as the
            // backpressure that keeps a burst whole.
            let deadline = Instant::now() + queue.room_wait;
            while state.lines.len() >= queue.limit && !state.stopping {
                if queue.room.wait_until(&mut state, deadline).timed_out() {
                    break;
                }
            }
            if state.stopping {
                return;
            }
            state.stuck = state.lines.len() >= queue.limit;
        }
        if state.lines.len() >= queue.limit {
            state.dropped += 1;
            return;
        }
        state.lines.push_back(line.to_vec());
        queue.lines.notify_one();
    }

    /// Take no more lines, and wait up to `wait` for the thread to write
    /// those waiting and end: whether it did.
    pub fn stop(&self, wait: Duration) -> bool {
        let queue = &*self.0;
        let mut state = queue.state.lock();
        state.stopping = true;
        queue.lines.notify_all();
        queue.room.notify_all();
        let deadline = Instant::now() + wait;
        while !state.ended {
            if queue.ended.wait_until(&mut state, deadline).timed_out() {
                break;
            }
        }
        state.ended
    }
}

impl Queue {
    /// The thread: each batch of lines waiting written to `to`, in order,
    /// until the stop and the last of them.
    fn write_all_to<W: std::io::Write>(&self, mut to: W) {
        loop {
            let (batch, dropped) = {
                let mut state = self.state.lock();
                while state.lines.is_empty() && !state.stopping {
                    self.lines.wait(&mut state);
                }
                if state.lines.is_empty() {
                    break;
                }
                state.stuck = false;
                (
                    std::mem::take(&mut state.lines),
                    std::mem::take(&mut state.dropped),
                )
            };
            self.room.notify_all();
            if dropped > 0 {
                let _ = writeln!(
                    to,
                    "{dropped} log lines were dropped: stderr took none for {:?}",
                    self.room_wait
                );
            }
            for line in batch {
                let _ = to.write_all(&line);
            }
            let _ = to.flush();
        }
        self.state.lock().ended = true;
        self.ended.notify_all();
    }
}

impl std::io::Write for OffThread {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.push(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for OffThread {
    type Writer = OffThread;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// The server's stderr, written [`off_thread`], for [`text_layer`]. Under
/// systemd it is still the journal: the thread writes to the same file
/// descriptor. [`flush`] before the process ends.
pub fn stderr() -> OffThread {
    let writer = off_thread(std::io::stderr(), STDERR_LINES, ROOM_WAIT);
    // A second call's thread replaces the first's, which ends.
    if let Some(before) = STDERR.lock().replace(writer.clone()) {
        before.stop(STOP_WAIT);
    }
    writer
}

/// Every line logged so far written to stderr, waiting up to `wait` for
/// the stderr thread, which then ends: called just before the process
/// exits or execs itself. A line logged after it is lost; what must still
/// be said is written to stderr directly. If stderr takes nothing for
/// `wait`, the lines still waiting are lost, and nothing more is said:
/// it would go to that same stderr. Blocking, for `wait` at most.
pub fn flush(wait: Duration) {
    let writer = STDERR.lock().take();
    if let Some(writer) = writer {
        writer.stop(wait);
    }
}

/// The layer that writes the server's lines to `writer` (stderr), in
/// colour or not.
pub fn text_layer<S, W>(writer: W, colour: bool) -> impl Layer<S> + Send + Sync
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(colour)
}

/// The layer that fills a [`LogRing`].
pub struct RingLayer(pub Arc<LogRing>);

impl<S> Layer<S> for RingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut text = String::new();
        // Its spans, outermost first, as stderr shows them.
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                let _ = write!(text, "{}: ", span.name());
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        text.push_str(&fields.message);
        if !fields.rest.is_empty() {
            if !fields.message.is_empty() {
                text.push(' ');
            }
            text.push_str(&fields.rest);
        }
        let meta = event.metadata();
        self.0.push(
            crate::metrics::history::unix_ms(),
            level_of(meta.level()),
            meta.target(),
            text,
        );
    }
}

/// An event's message, and its other fields as `name=value`.
#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.add(field, &format_args!("{value:?}"));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.add(field, value);
        }
    }
}

impl Fields {
    fn add(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if !self.rest.is_empty() {
            self.rest.push(' ');
        }
        let _ = write!(self.rest, "{}={value:?}", field.name());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    /// iroh's warning that the NAT's mapping varies is filtered out by
    /// default; its other warnings are not.
    #[test]
    fn the_default_filter_drops_only_the_net_report_s_warnings() {
        let ring = Arc::new(LogRing::new(10));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(default_filter("info")))
            .with(RingLayer(ring.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                target: "iroh::net_report::report",
                "IPv4 address detected by QAD varies by destination"
            );
            tracing::warn!(target: "iroh::socket", "no home relay");
            tracing::info!(target: "spoolframe_server::network", "listening");
        });
        assert_eq!(
            texts(&ring.page(&LogQuery::default())),
            ["no home relay", "listening"]
        );
    }

    #[test]
    fn lines_are_coloured_only_at_a_terminal_without_no_color() {
        use std::ffi::OsStr;
        assert!(colours(true, None));
        assert!(!colours(false, None));
        assert!(!colours(true, Some(OsStr::new("1"))));
        // An empty NO_COLOR is unset, as no-color.org says.
        assert!(colours(true, Some(OsStr::new(""))));
    }

    /// What the journal gets when stderr is not a terminal.
    #[test]
    fn a_warning_off_a_terminal_has_no_escape_codes() {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer::default();
        let written = buffer.clone();
        let subscriber = tracing_subscriber::registry()
            .with(text_layer(move || written.clone(), colours(false, None)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(server = "plex", "Plex server unavailable");
        });
        let text = String::from_utf8(buffer.0.lock().clone()).unwrap();
        assert!(text.contains(" WARN "), "{text:?}");
        assert!(!text.contains('\x1b'), "{text:?}");
    }

    /// A writer that keeps what it is given, `slow` per write.
    #[derive(Clone, Default)]
    struct Kept {
        bytes: Arc<Mutex<Vec<u8>>>,
        slow: std::time::Duration,
    }

    impl std::io::Write for Kept {
        #[expect(
            clippy::disallowed_methods,
            reason = "called only on the log's own thread (off_thread)"
        )]
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.slow);
            self.bytes.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `count` lines logged through [`text_layer`] to `to`, written
    /// [`off_thread`] with room for `room` lines, and stopped as at a
    /// stop: the numbers of the lines written, in the order written.
    fn logged_off_thread(to: Kept, room: usize, count: usize) -> Vec<usize> {
        let writer = off_thread(to.clone(), room, ROOM_WAIT);
        let subscriber = tracing_subscriber::registry().with(text_layer(writer.clone(), false));
        tracing::subscriber::with_default(subscriber, || {
            for n in 0..count {
                tracing::info!("line {n}.");
            }
        });
        assert!(writer.stop(STOP_WAIT), "the thread did not end");
        let text = String::from_utf8(to.bytes.lock().clone()).unwrap();
        text.lines()
            .map(|l| {
                let n = l.rsplit_once("line ").unwrap().1;
                n.trim_end_matches('.').parse().unwrap()
            })
            .collect()
    }

    /// A writer that takes nothing until it is let go: stderr whose reader
    /// stopped reading.
    struct Stuck(std::sync::mpsc::Receiver<()>);

    impl std::io::Write for Stuck {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A stuck stderr holds a line logged into a full queue for the room
    /// wait, once; the lines after it are dropped at once, and a stop
    /// gives up on it after its own wait.
    #[test]
    fn a_stuck_stderr_holds_what_logs_once_and_briefly() {
        use std::io::Write as _;
        let (unstick, stuck) = std::sync::mpsc::channel();
        let wait = Duration::from_millis(200);
        let writer = off_thread(Stuck(stuck), 2, wait);
        let mut lines = writer.clone();
        let started = Instant::now();
        for _ in 0..50 {
            lines.write_all(b"line\n").unwrap();
        }
        let took = started.elapsed();
        assert!(took >= wait, "{took:?}");
        assert!(took < wait * 5, "{took:?}");
        let stopping = Instant::now();
        assert!(!writer.stop(Duration::from_millis(100)));
        assert!(stopping.elapsed() < Duration::from_secs(2));
        drop(unstick);
    }

    /// R3-7: every line logged is written once its guard is dropped, as
    /// at a stop, and in the order logged.
    #[test]
    fn lines_written_off_thread_are_all_there_in_order_after_the_flush() {
        let written = logged_off_thread(Kept::default(), STDERR_LINES, 5000);
        assert_eq!(written, (0..5000).collect::<Vec<_>>());
    }

    /// A stop waits for a stderr that takes two seconds to take what was
    /// logged before it, past the second the old writer waited.
    #[test]
    fn a_stop_waits_for_a_slow_stderr_to_take_every_line() {
        let slow = Kept {
            slow: std::time::Duration::from_millis(5),
            ..Kept::default()
        };
        let written = logged_off_thread(slow, STDERR_LINES, 400);
        assert_eq!(written, (0..400).collect::<Vec<_>>());
    }

    /// A burst past the lines that may wait, to a slow stderr: the lines
    /// logged wait for room, and none is dropped.
    #[test]
    fn a_burst_past_the_room_to_a_slow_stderr_loses_no_line() {
        let slow = Kept {
            slow: std::time::Duration::from_micros(200),
            ..Kept::default()
        };
        let written = logged_off_thread(slow, 4, 300);
        assert_eq!(written, (0..300).collect::<Vec<_>>());
    }

    fn ring_of(lines: &[(LogLevel, &str)], capacity: usize) -> LogRing {
        let ring = LogRing::new(capacity);
        for (i, (level, text)) in lines.iter().enumerate() {
            ring.push(
                i as i64,
                *level,
                "spoolframe_server::test",
                (*text).to_owned(),
            );
        }
        ring
    }

    fn texts(page: &LogPage) -> Vec<&str> {
        page.lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn the_last_lines_are_kept_and_the_buffer_stays_at_its_size() {
        let ring = LogRing::new(3);
        for i in 0..10 {
            ring.push(i, LogLevel::Info, "t", format!("line {i}"));
        }
        let page = ring.page(&LogQuery::default());
        assert_eq!(texts(&page), ["line 7", "line 8", "line 9"]);
        assert_eq!((page.next, page.capacity), (10, 3));
        ring.set_capacity(2);
        assert_eq!(
            texts(&ring.page(&LogQuery::default())),
            ["line 8", "line 9"]
        );
    }

    #[test]
    fn lines_are_filtered_by_level_and_by_text_in_any_case() {
        let ring = ring_of(
            &[
                (LogLevel::Info, "Plex catalog ready"),
                (LogLevel::Warn, "Plex server unavailable"),
                (LogLevel::Error, "the admin listener failed"),
                (LogLevel::Debug, "plex request"),
            ],
            10,
        );
        let warn = ring.page(&LogQuery {
            level: Some(LogLevel::Warn),
            ..LogQuery::default()
        });
        assert_eq!(
            texts(&warn),
            ["Plex server unavailable", "the admin listener failed"]
        );
        let plex = ring.page(&LogQuery {
            text: Some("PLEX".into()),
            level: Some(LogLevel::Info),
            ..LogQuery::default()
        });
        assert_eq!(
            texts(&plex),
            ["Plex catalog ready", "Plex server unavailable"]
        );
    }

    /// A page follows new lines by asking after its last `next`.
    #[test]
    fn a_follower_gets_each_new_line_once_and_is_told_when_it_fell_behind() {
        let ring = LogRing::new(4);
        ring.push(0, LogLevel::Info, "t", "a".into());
        let first = ring.page(&LogQuery::default());
        assert_eq!(texts(&first), ["a"]);
        let none = ring.page(&LogQuery {
            after: Some(first.next),
            ..LogQuery::default()
        });
        assert!(none.lines.is_empty() && !none.missed);
        assert_eq!(none.next, first.next);
        for text in ["b", "c"] {
            ring.push(0, LogLevel::Info, "t", text.into());
        }
        let next = ring.page(&LogQuery {
            after: Some(first.next),
            ..LogQuery::default()
        });
        assert_eq!(texts(&next), ["b", "c"]);
        // Cut short by the limit: on from the last line given.
        for text in ["d", "e", "f", "g", "h"] {
            ring.push(0, LogLevel::Info, "t", text.into());
        }
        let behind = ring.page(&LogQuery {
            after: Some(next.next),
            limit: Some(2),
            ..LogQuery::default()
        });
        assert!(behind.missed, "{behind:?}");
        assert_eq!(texts(&behind), ["e", "f"]);
        let rest = ring.page(&LogQuery {
            after: Some(behind.next),
            ..LogQuery::default()
        });
        assert_eq!(texts(&rest), ["g", "h"]);
        assert!(!rest.missed);
    }

    #[test]
    fn an_event_is_its_spans_its_message_and_its_fields() {
        let ring = Arc::new(LogRing::new(10));
        let subscriber = tracing_subscriber::registry().with(RingLayer(ring.clone()));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("client request", request = "Items");
            let _in = span.enter();
            tracing::warn!(server = "plex", code = 3, "Plex server unavailable");
        });
        let page = ring.page(&LogQuery::default());
        assert_eq!(page.lines.len(), 1);
        let line = &page.lines[0];
        assert_eq!(line.level, LogLevel::Warn);
        assert_eq!(
            line.text,
            "client request: Plex server unavailable server=\"plex\" code=3"
        );
    }
}
