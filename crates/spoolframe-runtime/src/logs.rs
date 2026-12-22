//! The server's logging: stderr, off the logging thread, and the filter.
//! The last log lines, in memory (P3-14), for the web UI's Logs page, are
//! [`crate::log_ring`]'s: a `tracing` layer beside the one writing to
//! stderr, under the same filter, so it holds what the journal holds and
//! nothing more.
//!
//! A page follows new lines by asking again with the cursor it was given
//! (`after`): the admin API has no subscriptions, and a poll every few
//! seconds is what the page's other numbers do too.

use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::Subscriber;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::registry::LookupSpan;

/// The ring is a module of the kernel's: the tests of modules below this
/// one (transcode, metrics) read what they log from it (RFC-016).
pub use crate::log_ring::{DEFAULT_LINES, LogRing, RingLayer};

/// The filter when `SPOOLFRAME_LOG` does not give one: `level`, and only
/// errors from iroh's net report. Behind a NAT that maps ports per
/// destination it warns of it at every report, about every 20 s, which
/// was nearly every WARN of a day; the condition is the
/// `spoolframe_nat_mapping_varies` gauge instead, logged once when it
/// changes. iroh's other warnings stay.
pub fn default_filter(level: &str) -> String {
    format!("{level},iroh::net_report::report=error")
}

/// Dependencies whose lines below INFO are never logged: all of
/// jsonrpsee's crates (`jsonrpsee-server`, `jsonrpsee_core::...`), as a
/// target is a prefix.
const HELD_BELOW_INFO: &[&str] = &["jsonrpsee"];

/// A filter beside the one `SPOOLFRAME_LOG` or `-v` gives, which a line
/// must pass as well: nothing below INFO from [`HELD_BELOW_INFO`]
/// targets. Kept apart from that filter, as a more specific directive
/// there (`jsonrpsee_core=trace`) would win over one added to it.
///
/// It cannot be lifted, by `SPOOLFRAME_LOG` or anything else, and that is
/// deliberate: debugging the admin API's transport needs a build of its
/// own.
pub fn guard() -> tracing_subscriber::filter::Targets {
    HELD_BELOW_INFO.iter().fold(
        tracing_subscriber::filter::Targets::new().with_default(tracing::Level::TRACE),
        |targets, target| targets.with_target(*target, tracing::Level::INFO),
    )
}

/// The filter `-v` given `verbose` times or, overriding it, `env` (what
/// `SPOOLFRAME_LOG` holds) gives. `env` is a full filter expression, e.g.
/// `spoolframe_server=trace`; its `spoolframe_server` directives reach
/// the crates the server's modules move to as well (RFC-016).
pub fn filter(verbose: u8, env: Option<&str>) -> tracing_subscriber::EnvFilter {
    let level = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    tracing_subscriber::EnvFilter::new(match env {
        Some(env) => split_targets(env),
        None => default_filter(level),
    })
}

/// `base` with the server's logging on it, as every command has it:
/// `filter` and [`guard`], then the lines as text to `writer` and into
/// `ring` (the web UI's Logs page), the same lines.
pub fn subscriber<S, W>(
    base: S,
    filter: tracing_subscriber::EnvFilter,
    writer: W,
    colour: bool,
    ring: Arc<LogRing>,
) -> impl Subscriber + Send + Sync
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::layer::SubscriberExt as _;
    base.with(filter)
        .with(guard())
        .with(text_layer(writer, colour))
        .with(RingLayer(ring))
}

/// The library's crate split (RFC-016): which crate each top-level module
/// of `spoolframe_server` goes to, and the crates in order. The ratchet's
/// own table, so the two never differ.
const SPLIT: &str = include_str!("../../../scripts/layers/layers.json");

/// The crate the split names `key` (`alpn-client1`): `spoolframe_alpn_client1`.
fn split_crate(key: &str) -> String {
    format!("spoolframe_{}", key.replace('-', "_"))
}

/// `filter` (a `SPOOLFRAME_LOG` expression) with each of its directives
/// for `spoolframe_server` kept, and repeated for the crates its code
/// moves to (RFC-016 §6, risk 1): `spoolframe_server` for every server
/// crate, `spoolframe_server::<path>` for `<crate>::<path>`, whatever its
/// spans and level. So `spoolframe_server=debug` keeps reaching every line
/// of the server as its modules move. A target that begins no module's
/// name, and every other directive, stay as they are.
///
/// `EnvFilter` matches a target as a prefix of the line's:
/// `spoolframe_server::playback` reaches `playback_debug` too, and
/// `spoolframe_server::play` every module whose name begins so. So a path
/// is repeated for each crate with a module it reaches there: its first
/// segment names that module whole when the path goes on (`playback::x`),
/// and begins its name when it does not (`playback`, `play`). A target
/// named in the code is kept, and repeated too where it begins a module's
/// name: `spoolframe_server::link` reaches `link_stats` today. Of repeats
/// with one target, only those from the longest target as given stay, as
/// that one decided before.
pub fn split_targets(filter: &str) -> String {
    // The table is the ratchet's and checked by it, and this crate's
    // tests parse it: it cannot fail to read.
    let split: serde_json::Value = serde_json::from_str(SPLIT).expect("layers.json is JSON");
    let names = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    // Each crate of the split, in order, with the modules it is given.
    let crates: Vec<(String, Vec<String>)> = names(&split["order"])
        .into_iter()
        .map(|key| (split_crate(&key), names(&split["crates"][key.as_str()])))
        .collect();
    // Each directive with what `EnvFilter` tells it apart by, its target
    // and spans, and how specific it was: a directive as given more than
    // any repeat, and a repeat as its target as given was.
    let mut directives: Vec<(String, String, usize)> = Vec::new();
    for directive in filter.split(',') {
        let trimmed = directive.trim();
        // The target ends where its spans (`[`) or its level (`=`) begin.
        let end = trimmed.find(['[', '=']).unwrap_or(trimmed.len());
        let (target, rest) = trimmed.split_at(end);
        let spans = rest.rfind(']').map_or("", |last| &rest[..=last]);
        directives.push((directive.to_owned(), format!("{target}{spans}"), usize::MAX));
        let mut repeat = |target: String| {
            let key = format!("{target}{spans}");
            directives.push((format!("{target}{rest}"), key, end));
        };
        // A target is a prefix to `EnvFilter`: `spoolframe_serv` reached
        // every line of the server's as `spoolframe_server` did, so it is
        // repeated for each crate it does not reach as given.
        if !target.is_empty() && "spoolframe_server".starts_with(target) {
            for (c, _) in crates.iter().filter(|(c, _)| !c.starts_with(target)) {
                repeat(c.clone());
            }
        } else if let Some(path) = target.strip_prefix("spoolframe_server::") {
            let reaches: &dyn Fn(&str) -> bool = match path.split_once("::") {
                Some((first, _)) => &move |module: &str| module == first,
                None => &|module: &str| module.starts_with(path),
            };
            for (owner, modules) in &crates {
                if modules.iter().any(|m| reaches(m)) {
                    repeat(format!("{owner}::{path}"));
                }
            }
        }
    }
    // Two repeats with one target are one directive to `EnvFilter`, and the
    // later wins; as given, the longer target won, whatever the order
    // (`spoolframe_server=debug,spoolframe_serv=off`). So only the most
    // specific of those with one target and spans stays; of equals, every
    // one, for `EnvFilter` to decide as it did.
    let mut most: HashMap<&str, usize> = HashMap::new();
    for (_, key, specific) in &directives {
        let at = most.entry(key.as_str()).or_default();
        *at = (*at).max(*specific);
    }
    directives
        .iter()
        .filter(|(_, key, specific)| most[key.as_str()] == *specific)
        .map(|(directive, _, _)| directive.as_str())
        .collect::<Vec<_>>()
        .join(",")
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

#[cfg(test)]
mod tests {
    use spoolframe_admin_api::{LogLevel, LogPage, LogQuery};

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

    /// `spoolframe_server` reaches every crate of the split, at its level
    /// and with its spans; a module reaches the crate it moves to; the
    /// directive as given stays, for the code not moved yet.
    #[test]
    fn a_spoolframe_server_directive_reaches_the_crates_of_the_split() {
        assert_eq!(
            split_targets("info,spoolframe_server=debug"),
            "info,spoolframe_server=debug,spoolframe_kernel=debug,spoolframe_session=debug,\
             spoolframe_library=debug,spoolframe_vod=debug,spoolframe_bulk=debug,\
             spoolframe_peering=debug,spoolframe_services=debug,\
             spoolframe_alpn_client1=debug,spoolframe_http_playback=debug,\
             spoolframe_runtime=debug"
        );
        assert_eq!(
            split_targets("spoolframe_se=debug"),
            "spoolframe_se=debug,spoolframe_kernel=debug,spoolframe_library=debug,\
             spoolframe_vod=debug,spoolframe_bulk=debug,spoolframe_peering=debug,\
             spoolframe_alpn_client1=debug,spoolframe_http_playback=debug,\
             spoolframe_runtime=debug",
            "a part of the crate's name, as given, reaches the crates whose names begin so"
        );
        assert_eq!(
            split_targets("spoolframe_server::store::users=trace"),
            "spoolframe_server::store::users=trace,spoolframe_kernel::store::users=trace"
        );
        assert_eq!(
            split_targets("spoolframe_server::client[connection]=debug"),
            "spoolframe_server::client[connection]=debug,\
             spoolframe_alpn_client1::client[connection]=debug"
        );
        assert_eq!(
            split_targets("spoolframe_server::http_playback"),
            "spoolframe_server::http_playback,spoolframe_http_playback::http_playback"
        );
    }

    /// The targets of the lines `filter` lets through, of real ones: the
    /// kernel's (`spoolframe_kernel::identity`, as it makes a server id),
    /// the session layer's (`spoolframe_session::auth`, as paired servers'
    /// sessions end), the library layer's (`spoolframe_library::catalog::meta`,
    /// a meta library's source failing), the vod layer's
    /// (`spoolframe_vod::playback`, a start's times), the assets layer's
    /// (`spoolframe_bulk::hybrid`, a new previews cache), the paired
    /// servers' layer's (`spoolframe_peering::relay_access`, an invite's
    /// lookup failing, which `spoolframe_session::invites` logs first), the
    /// use-case layer's (`spoolframe_services::metrics`, the NAT's mapping
    /// found to vary), and at the targets of the two handlers' modules
    /// ([`CLIENT`], [`HTTP_PLAYBACK`], read from their types) and of the
    /// runtime (this test's own). None is an ERROR, so a bare `error`
    /// passes none of them.
    #[expect(
        clippy::disallowed_methods,
        reason = "test code: a plain test thread, no async worker to block"
    )]
    fn targets_passed(filter: &str) -> Vec<String> {
        let ring = Arc::new(LogRing::new(20));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::try_new(filter).unwrap())
            .with(RingLayer(ring.clone()));
        let dir = spoolframe_test_dir::TestDir::new_blocking("spoolframe-logs-split");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Opened before the filter is in place, so its own lines are not
        // counted; closed while the runtime still runs.
        let _in_runtime = runtime.enter();
        let store = runtime.block_on(crate::store::test_helpers::test_store(
            "spoolframe-logs-split",
        ));
        let auth = crate::auth::Auth::new(store.store.clone());
        // A relay's question the store cannot answer: its invites are gone.
        let server = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let device = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let access = crate::relay_access::RelayAccess::new(Vec::new(), server, auth.clone(), None);
        let invite = spoolframe_protocol::relay_access::invite_token(
            "QW7K2MFPXR4T",
            &spoolframe_protocol::EndpointKey::from_bytes(*device.as_bytes()),
        )
        .unwrap();
        runtime
            .block_on(sqlx::query("DROP TABLE invites").execute(store.store.pool()))
            .unwrap();
        let previews = tracing::subscriber::with_default(subscriber, || {
            crate::identity::load_or_create_server_id(dir.path()).unwrap();
            auth.remote_sessions_ended(1, "a test");
            let source =
                spoolframe_types::LibraryId::new(spoolframe_types::Namespace::Plex, "1").unwrap();
            let failed: Result<(), _> =
                Err(spoolframe_catalog::CatalogError::NotFound("a test".into()));
            crate::catalog::meta::answered("a test", vec![(source, failed)]).unwrap_err();
            let item = spoolframe_types::MediaId::new(
                spoolframe_types::Namespace::Plex,
                spoolframe_types::MediaKind::Movie,
                "1",
            )
            .unwrap();
            crate::playback::StartTimes {
                plan: std::time::Duration::ZERO,
                keyframes: None,
                first_segment: crate::playback::FirstSegment::Direct,
            }
            .log(&item);
            let tiers = crate::hybrid::Tiers {
                memory: 1 << 20,
                disk: 8 << 20,
            };
            let previews = runtime
                .block_on(crate::previews::cache::Cache::open(
                    &dir.path().join("previews"),
                    tiers,
                ))
                .unwrap();
            runtime.block_on(access.tier(&device.to_string(), Some(&invite)));
            crate::metrics::Metrics::default().nat_mapping_varies(Some(true));
            tracing::info!(target: CLIENT, "a line of the client/1 handler's");
            tracing::info!(target: HTTP_PLAYBACK, "a line of the HTTP playback port's");
            tracing::info!("a line of the runtime's");
            previews
        });
        runtime.block_on(previews.close());
        drop((access, auth, store));
        ring.page(&LogQuery::default())
            .lines
            .into_iter()
            .map(|line| line.target)
            .collect()
    }

    /// RFC-016 §5.1: `spoolframe_server=info`, expanded, lets through a
    /// line of every crate of the server's cut so far; as given, the
    /// kernel's would be lost. Each crate the split cuts adds its line.
    #[test]
    fn a_spoolframe_server_directive_lets_through_a_line_of_every_server_crate() {
        // Alone: tracing decides once per call site, for every thread,
        // whether its lines are wanted, and a call site another test
        // reached first, with no subscriber, stays off here too.
        if !crate::test_support::alone(
            module_path!(),
            "a_spoolframe_server_directive_lets_through_a_line_of_every_server_crate",
        ) {
            return;
        }
        let every = targets_passed(&split_targets("error,spoolframe_server=info"));
        assert_eq!(
            every,
            [
                "spoolframe_kernel::identity",
                "spoolframe_session::auth",
                "spoolframe_library::catalog::meta",
                "spoolframe_vod::playback",
                "spoolframe_bulk::hybrid",
                "spoolframe_session::invites",
                "spoolframe_peering::relay_access",
                "spoolframe_services::metrics",
                CLIENT,
                HTTP_PLAYBACK,
                "spoolframe_runtime::logs::tests"
            ]
        );
        let unexpanded = targets_passed("error,spoolframe_server=info");
        assert_eq!(unexpanded, Vec::<String>::new());
        // A part of the name reached every line of the server's, and does
        // still.
        let abbreviated = targets_passed(&split_targets("error,spoolframe_serv=info"));
        assert_eq!(abbreviated, every);
    }

    /// A target is a prefix to `EnvFilter`: `spoolframe_server::playback`
    /// reaches `playback_debug` as well, so it is repeated for the crate of
    /// each, and a part of a name (`play`) for every crate with a module
    /// whose name begins so. A path that goes on names its module whole.
    #[test]
    fn a_directive_reaches_every_module_its_target_begins() {
        assert_eq!(
            split_targets("spoolframe_server::playback=off"),
            "spoolframe_server::playback=off,spoolframe_vod::playback=off,\
             spoolframe_services::playback=off"
        );
        assert_eq!(
            split_targets("spoolframe_server::play=debug"),
            "spoolframe_server::play=debug,spoolframe_library::play=debug,\
             spoolframe_vod::play=debug,spoolframe_services::play=debug"
        );
        // A target named in the code that also begins `link_stats`.
        assert_eq!(
            split_targets("spoolframe_server::link=debug"),
            "spoolframe_server::link=debug,spoolframe_kernel::link=debug"
        );
        assert_eq!(
            split_targets("spoolframe_server::playback::x=debug"),
            "spoolframe_server::playback::x=debug,spoolframe_vod::playback::x=debug"
        );
    }

    /// The module of `T`, which is the target `tracing` gives a line logged
    /// there: read from the code, not written out.
    fn module_of<T>() -> &'static str {
        std::any::type_name::<T>().rsplit_once("::").unwrap().0
    }

    /// The targets of the client/1 handler's lines, the HTTP playback
    /// port's and the runtime's logs': written out, as `tracing` takes only
    /// a constant, and checked against the code by
    /// [`a_module_directive_reaches_the_crate_the_module_moved_to`].
    const CLIENT: &str = "spoolframe_alpn_client1::client";
    const HTTP_PLAYBACK: &str = "spoolframe_http_playback::http_playback";
    const RUNTIME_LOGS: &str = "spoolframe_runtime::logs";

    /// The texts of the lines `filter` lets through, of a DEBUG line at
    /// each of [`CLIENT`], [`HTTP_PLAYBACK`] and [`RUNTIME_LOGS`].
    fn moved_lines_passed(filter: &str) -> Vec<String> {
        let ring = Arc::new(LogRing::new(10));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::try_new(filter).unwrap())
            .with(RingLayer(ring.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: CLIENT, "client");
            tracing::debug!(target: HTTP_PLAYBACK, "http playback");
            tracing::debug!(target: RUNTIME_LOGS, "runtime logs");
        });
        ring.page(&LogQuery::default())
            .lines
            .into_iter()
            .map(|line| line.text)
            .collect()
    }

    /// The modules cut in steps 25 and 26 keep their names inside their
    /// crates (the HTTP playback port's is
    /// `spoolframe_http_playback::http_playback`, not the crate's root), so
    /// `spoolframe_server::<module>` still reaches their lines, and the
    /// directive as given reaches none of them.
    #[test]
    fn a_module_directive_reaches_the_crate_the_module_moved_to() {
        assert_eq!(module_of::<crate::client::ClientProtocol>(), CLIENT);
        assert_eq!(
            module_of::<crate::http_playback::HttpPlayback>(),
            HTTP_PLAYBACK
        );
        assert_eq!(module_of::<OffThread>(), RUNTIME_LOGS);
        let given = "info,spoolframe_server::http_playback=debug,spoolframe_server::logs=debug";
        assert_eq!(
            moved_lines_passed(&split_targets(given)),
            ["http playback", "runtime logs"]
        );
        assert_eq!(moved_lines_passed(given), Vec::<String>::new());
    }

    /// Of two directives for the server whose targets overlap, the longer
    /// one decided for every line of the server's, as `EnvFilter` takes
    /// the most specific, in whichever order they were given. Both expand
    /// to the same crate targets, where the later would win: the one from
    /// the longer target is kept, so the moved lines are decided as before.
    #[test]
    fn the_longer_of_two_overlapping_server_targets_wins_in_either_order() {
        for filter in [
            "spoolframe_server=debug,spoolframe_serv=off",
            "spoolframe_serv=off,spoolframe_server=debug",
        ] {
            assert_eq!(
                moved_lines_passed(&split_targets(filter)),
                ["client", "http playback", "runtime logs"],
                "{filter}"
            );
        }
        for filter in [
            "spoolframe_server=off,spoolframe_serv=debug",
            "spoolframe_serv=debug,spoolframe_server=off",
        ] {
            assert_eq!(
                moved_lines_passed(&split_targets(filter)),
                Vec::<String>::new(),
                "{filter}"
            );
        }
    }

    /// What `tracing` does with the expanded filter: `playback=off` silences
    /// the lines of `playback` and of `playback_debug`, in the crates they
    /// move to and where they are now, and no other module's.
    #[test]
    fn a_module_turned_off_stays_off_in_every_crate_it_reaches() {
        let ring = Arc::new(LogRing::new(10));
        let filter = split_targets("info,spoolframe_server::playback=off");
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::try_new(&filter).unwrap())
            .with(RingLayer(ring.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "spoolframe_vod::playback", "vod playback");
            tracing::info!(target: "spoolframe_services::playback_debug", "services playback_debug");
            tracing::info!(target: "spoolframe_server::playback_debug", "server playback_debug");
            tracing::info!(target: "spoolframe_vod::reads", "vod reads");
            tracing::info!(target: "spoolframe_library::playlists", "library playlists");
        });
        assert_eq!(
            texts(&ring.page(&LogQuery::default())),
            ["vod reads", "library playlists"]
        );
    }

    /// A target that begins no module's name, other crates' directives and
    /// a bare level are left alone.
    #[test]
    fn other_directives_are_left_as_they_are() {
        for filter in [
            "debug",
            "spoolframe_server::no_such_module=debug",
            "spoolframe_perf=trace,iroh::net_report::report=error",
            "spoolframe_server_extra=debug",
        ] {
            assert_eq!(split_targets(filter), filter);
        }
        assert_eq!(
            split_targets(&default_filter("info")),
            default_filter("info")
        );
    }

    /// Every module of the table reaches a crate, and what comes out is a
    /// filter `tracing` takes.
    #[test]
    fn every_module_of_the_split_has_a_crate_and_the_filter_parses() {
        let split: serde_json::Value = serde_json::from_str(SPLIT).unwrap();
        for (key, modules) in split["crates"].as_object().unwrap() {
            for module in modules.as_array().unwrap() {
                let module = module.as_str().unwrap();
                let expanded = split_targets(&format!("spoolframe_server::{module}=debug"));
                let own = format!("{}::{module}=debug", split_crate(key));
                assert!(expanded.split(',').any(|d| d == own), "{expanded}");
                tracing_subscriber::EnvFilter::try_new(&expanded).unwrap();
            }
        }
        tracing_subscriber::EnvFilter::try_new(split_targets("spoolframe_server=debug")).unwrap();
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
