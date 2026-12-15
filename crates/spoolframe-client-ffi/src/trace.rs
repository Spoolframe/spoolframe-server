//! The app's trace, sent with each request (the SDK's
//! `ClientOptions::trace`), so the server's span of a request is a child
//! of the app's OpenTelemetry span and one trace shows both. The app
//! gives it to `SpoolClient.open` as a [`TraceContextSource`].
//!
//! The app's current span lives where the app made the call: a Java
//! `ThreadLocal` (OpenTelemetry's `Context`), a Swift task-local. The
//! request itself is made on the runtime's threads, where neither is. So
//! each call into the core asks every source on the caller's thread as
//! it starts ([`capture`], from `runtime::run`: UniFFI polls an exported
//! async function first on the thread the foreign code awaits it from),
//! and its work runs with the answers as its [`CallScope`], which the SDK
//! carries into the tasks it spawns for the call and waits on (a
//! playback's start, seek or track change). The SDK's [`TraceSource`]
//! reads them there: work outside any app call (a reconnect, a download)
//! has none, and sends no trace.
//!
//! A player's read (`SpoolPlayback.read`, on its loading thread) is not
//! answered by a request of its own: the playback's reader fetches ahead
//! of it on the runtime. So each read asks the sources once, on the
//! player's thread as it starts and before it takes any playback lock
//! ([`capture`]), and hands the answer to [`PlayerReads::read_starts`];
//! the reader's fetches run with it, kept as the latest read's
//! ([`PlayerReads::within`]): each request a fetch sends carries the
//! span of the player's read that was latest when it went out.

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use spoolframe_client_sdk::{CallScope, TraceParent, TraceSource};

/// Where the app's current span comes from, for the trace each request
/// carries.
///
/// Called as each call into the core starts, on the thread that made the
/// call (in Kotlin the coroutine's, in Swift within the calling task), so
/// the span current there is the one to give. Called before the request
/// takes a playback's revision lock; other locks of the core's may be
/// held. It must return immediately, and must not call into the core.
/// Throwing is taken as no trace.
#[uniffi::export(with_foreign)]
pub trait TraceContextSource: Send + Sync {
    /// The current span as a W3C `traceparent`
    /// (`00-<32 hex trace id>-<16 hex span id>-<2 hex flags>`, lowercase),
    /// or `None` for no trace. Anything else is taken as `None`: the
    /// request is sent with no trace, never refused.
    fn current_traceparent(&self) -> Option<String>;
}

/// Each source's answer, by its [`Registered`] (its address).
#[derive(Clone, Default)]
pub(crate) struct Captured(Vec<(usize, TraceParent)>);

impl Captured {
    /// What the source `key` names answered.
    fn of(&self, key: usize) -> Option<TraceParent> {
        self.0
            .iter()
            .find_map(|(of, parent)| (*of == key).then_some(*parent))
    }
}

/// What the sources answered on a player's thread as its latest read of
/// a playback started: the trace a playback reader's fetches send.
#[derive(Clone, Default)]
pub(crate) struct PlayerReads(Arc<Mutex<Captured>>);

impl PlayerReads {
    /// A read starts: keep what the sources gave on the player's thread
    /// as it started (`asked`, from [`capture`]) in place of the read
    /// before's. A read with no span current leaves the fetches with none.
    /// Asks no source itself: the caller asked once, holding no lock.
    pub(crate) fn read_starts(&self, asked: Captured) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = asked;
    }

    /// `work`, a fetch of the reader's: each request it sends carries the
    /// latest read's trace, as it is when the request goes out.
    pub(crate) fn within<F: Future>(&self, work: F) -> impl Future<Output = F::Output> + use<F> {
        CallScope::new(self.clone()).run(work)
    }

    fn of(&self, key: usize) -> Option<TraceParent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .of(key)
    }
}

/// One client's source, while its client is open.
struct Registered(Arc<dyn TraceContextSource>);

/// Every open client's source: a call into the core is not told which
/// client it is for, so it asks each. Mostly there is one.
static SOURCES: Mutex<Vec<Weak<Registered>>> = Mutex::new(Vec::new());

fn key(registered: &Arc<Registered>) -> usize {
    Arc::as_ptr(registered) as usize
}

/// `app` as the SDK takes it: the answer `app` gave on the caller's
/// thread as the call started, if the request is part of one.
pub(crate) fn source(app: Arc<dyn TraceContextSource>) -> TraceSource {
    let registered = register(app);
    TraceSource::new(move || from_caller(&registered))
}

/// What `source` asks, as a request made now asks it: for tests, which
/// cannot ask a `TraceSource`.
#[cfg(test)]
pub(crate) fn probe(
    app: Arc<dyn TraceContextSource>,
) -> impl Fn() -> Option<TraceParent> + Send + Sync {
    let registered = register(app);
    move || from_caller(&registered)
}

/// `app`, asked by each call into the core while it is held.
fn register(app: Arc<dyn TraceContextSource>) -> Arc<Registered> {
    let registered = Arc::new(Registered(app));
    let mut sources = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    sources.retain(|source| source.strong_count() > 0);
    sources.push(Arc::downgrade(&registered));
    registered
}

/// What `registered` answered for the call this runs in, if any: as the
/// call started, or, for a playback reader's fetch, as the player's
/// latest read did.
fn from_caller(registered: &Arc<Registered>) -> Option<TraceParent> {
    let key = key(registered);
    let scope = CallScope::current()?;
    if let Some(reads) = scope.get::<PlayerReads>() {
        return reads.of(key);
    }
    scope.get::<Captured>()?.of(key)
}

/// Ask every open client's source, here: on the caller's thread, as a
/// call into the core starts.
///
/// That this is the caller's thread rests on UniFFI 0.32 (0.32.2 here):
/// its Kotlin and Swift bindings first poll an exported async function
/// inside `suspendCancellableCoroutine` / `withUnsafeContinuation`, on
/// the thread that awaits it. A UniFFI that polls from a thread of its
/// own would have every source asked off the app's context, and every
/// call would carry no trace: check this before upgrading it.
pub(crate) fn capture() -> Captured {
    let live: Vec<Arc<Registered>> = SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    Captured(
        live.iter()
            .filter_map(|registered| Some((key(registered), parent(registered.0.as_ref())?)))
            .collect(),
    )
}

/// `work`, with `captured` as its caller's trace. A call no source
/// answered for (an app with none) runs in no scope: it has nothing to
/// carry.
pub(crate) async fn within<F: Future>(captured: Captured, work: F) -> F::Output {
    if captured.0.is_empty() {
        return work.await;
    }
    CallScope::new(captured).run(work).await
}

/// The parent `app` gives now, if it gives a valid one. A source that
/// throws is no trace: UniFFI lifts a Kotlin or Swift exception from this
/// callback, which has no error type, as a panic.
fn parent(app: &dyn TraceContextSource) -> Option<TraceParent> {
    let Ok(text) = catch_unwind(AssertUnwindSafe(|| app.current_traceparent())) else {
        tracing::debug!("the app's trace source failed; the request is sent with no trace");
        return None;
    };
    let parent = TraceParent::parse(&text?);
    if parent.is_none() {
        // Never the value: an app that hands over something else by
        // mistake (an Authorization header) must not log it.
        tracing::debug!("the app's trace is not a W3C traceparent; the request is sent with none");
    }
    parent
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<String>);

    impl TraceContextSource for Fixed {
        fn current_traceparent(&self) -> Option<String> {
            self.0.clone()
        }
    }

    fn given(text: &str) -> Fixed {
        Fixed(Some(text.to_owned()))
    }

    const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn the_apps_traceparent_is_the_requests_parent() {
        let parent = parent(&given(VALID)).expect("a valid traceparent");
        assert_eq!(parent.to_string(), VALID);
    }

    #[test]
    fn a_value_that_is_not_a_traceparent_is_no_trace() {
        for bad in ["", "not a traceparent", &VALID.to_uppercase()] {
            assert_eq!(parent(&given(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn no_traceparent_is_no_trace() {
        assert_eq!(parent(&Fixed(None)), None);
    }

    /// What `ask` logs at every level, as text.
    fn logged_while(ask: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Text(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Text {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let text = Text::default();
        let writer = text.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, ask);
        String::from_utf8_lossy(&text.0.lock().unwrap()).into_owned()
    }

    /// An app that hands over something else by mistake (an
    /// `Authorization` header) never has it written to the log: only
    /// that it was no traceparent.
    #[test]
    fn a_value_that_is_not_a_traceparent_is_not_logged() {
        let log = logged_while(|| {
            assert_eq!(parent(&given("Bearer s3cret-token")), None);
        });
        assert!(log.contains("not a W3C traceparent"), "{log}");
        assert!(!log.contains("s3cret"), "the value was logged: {log}");
    }

    std::thread_local! {
        /// The span current on this thread, as an app's tracer keeps it.
        static CURRENT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    }

    /// An app's tracer: the span current on the thread that asks.
    struct ThreadSpan;

    impl TraceContextSource for ThreadSpan {
        fn current_traceparent(&self) -> Option<String> {
            CURRENT.with_borrow(Clone::clone)
        }
    }

    const OTHER: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    /// Two calls at once, from two threads with a span of their own
    /// each: each call's work, on the runtime, has its own caller's.
    #[test]
    fn each_call_has_the_span_current_on_its_callers_thread() {
        let registered = Arc::new(Registered(Arc::new(ThreadSpan)));
        SOURCES.lock().unwrap().push(Arc::downgrade(&registered));
        let answers: Vec<_> = [VALID, OTHER]
            .map(|span| {
                let registered = registered.clone();
                std::thread::spawn(move || {
                    CURRENT.set(Some(span.to_owned()));
                    let caller = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap();
                    caller.block_on(crate::runtime::run(async move {
                        from_caller(&registered).map(|p| p.to_string())
                    }))
                })
            })
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .collect();
        assert_eq!(answers, [Some(VALID.to_owned()), Some(OTHER.to_owned())]);
    }

    /// The core's own work (a reconnect, a download) is no app call: its
    /// requests carry no trace, whatever the thread has current.
    #[test]
    fn work_outside_an_apps_call_has_no_trace() {
        let registered = Arc::new(Registered(Arc::new(ThreadSpan)));
        SOURCES.lock().unwrap().push(Arc::downgrade(&registered));
        CURRENT.set(Some(VALID.to_owned()));
        assert_eq!(from_caller(&registered), None);
    }

    /// A playback reader's fetch, on the runtime, sends the span current
    /// on the player's thread as its latest read started, as it is when
    /// each request goes out; a read with none current leaves none.
    #[test]
    fn a_fetch_carries_the_player_s_latest_read() {
        let registered = Arc::new(Registered(Arc::new(ThreadSpan)));
        SOURCES.lock().unwrap().push(Arc::downgrade(&registered));
        let reads = PlayerReads::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let sent_now = || {
            let registered = registered.clone();
            // Not this thread's span: the fetch runs on the runtime.
            CURRENT.set(None);
            runtime.block_on(
                reads.within(async move { from_caller(&registered).map(|p| p.to_string()) }),
            )
        };
        let mut sent = Vec::new();
        for span in [Some(VALID), Some(OTHER), None] {
            let reads = reads.clone();
            std::thread::spawn(move || {
                CURRENT.set(span.map(str::to_owned));
                reads.read_starts(capture());
            })
            .join()
            .unwrap();
            sent.push(sent_now());
        }
        assert_eq!(sent, [Some(VALID.to_owned()), Some(OTHER.to_owned()), None]);
    }

    struct Panics;

    impl TraceContextSource for Panics {
        fn current_traceparent(&self) -> Option<String> {
            panic!("the app's tracer threw")
        }
    }

    /// A source that throws (UniFFI lifts a Kotlin or Swift exception
    /// from a callback with no error type as a panic) is no trace, and
    /// the call goes on.
    #[test]
    fn a_source_that_panics_is_no_trace() {
        let log = logged_while(|| assert_eq!(parent(&Panics), None));
        assert!(log.contains("trace source failed"), "{log}");
    }
}
