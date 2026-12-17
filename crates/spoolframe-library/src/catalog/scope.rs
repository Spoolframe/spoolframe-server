//! Whose catalog a call is served from (P9-12): the sources hidden from
//! the person a request is for, carried with the request's task.
//!
//! A client's request reaches the catalog through many services (watch
//! state, playlists, artwork, playback, downloads), each holding the one
//! live catalog. Rather than hand each of them a narrowed view, the
//! request runs [`within`] the person's hidden sources, and the live
//! catalog serves every call made in it from the view without them
//! ([`super::LiveCatalog`]).
//!
//! Every catalog read names whose it is. A person's request runs
//! [`within`] what is hidden from them; work of the server's own (the
//! admin, background jobs, a paired server's sync, start-up and the CLI)
//! runs in [`whole`], with a reason, wrapped where the task or loop
//! begins. A read in neither fails closed: a debug or test build panics,
//! naming the fix, and a release build logs a warning and serves that
//! read nothing, as if it were nobody's. The whole catalog is never the
//! default: that default is how a person was served a library hidden
//! from them.
//!
//! A task spawned from a request does not carry it: tokio's task-locals
//! stay with the task that set them. Work spawned on a person's behalf
//! that reads the catalog wraps its future in [`carry`] at the spawn site.
//! Work that outlives a request, or is shared between people, is served
//! the whole catalog ([`whole`]) and must filter what it hands back
//! itself, as All's tracks do.
//!
//! [`carry`] fails closed the same way: called where no request is in
//! progress, the work it wraps has lost whose it is.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spoolframe_types::LibraryId;

/// Whose catalog the work in a task is served.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    /// A person's request: the sources hidden from them, if any.
    Person(Option<Arc<BTreeSet<LibraryId>>>),
    /// Work shared between people, which filters what it hands each.
    Whole,
    /// Work on someone's behalf that lost whose it is: served nothing.
    Nothing,
}

tokio::task_local! {
    static SCOPE: Scope;
}

/// Whether a catalog read outside any scope, or [`carry`] outside a
/// request, panics rather than serving the work nothing: in debug and
/// test builds, where a test finds the call that named no scope.
const STRICT: bool = cfg!(any(debug_assertions, feature = "test-support"));

/// Run `f` with `hidden` hidden from every catalog call it makes; none
/// hidden runs it on the whole catalog.
///
/// Not an `async fn`, nor is [`within_shared`]: each would be one more
/// state machine holding `f`, and an unoptimized build gives each its own
/// copy of `f` on the stack when polled. A test's whole body runs in one
/// of these, and the copies overflowed its thread's stack.
pub fn within<F: Future>(hidden: BTreeSet<LibraryId>, f: F) -> impl Future<Output = F::Output> {
    let hidden = (!hidden.is_empty()).then(|| Arc::new(hidden));
    SCOPE.scope(Scope::Person(hidden), f)
}

/// [`within`], of sources a request already holds shared: a service's
/// caller carries them from one request's start to each call it makes.
pub fn within_shared<F: Future>(
    hidden: Arc<BTreeSet<LibraryId>>,
    f: F,
) -> impl Future<Output = F::Output> {
    let hidden = (!hidden.is_empty()).then_some(hidden);
    SCOPE.scope(Scope::Person(hidden), f)
}

/// Run `f` on the whole catalog, whoever's request it is in: for the
/// server's own work (the admin, background jobs, a paired server's sync,
/// start-up), and work shared between people, which filters what it
/// hands each one itself. `reason` says which, for the reader: wrap the
/// task or loop where it begins, not each call.
pub async fn whole<F: Future>(_reason: &'static str, f: F) -> F::Output {
    SCOPE.scope(Scope::Whole, f).await
}

/// The scope a catalog read in this task is served by. Outside any, the
/// read named no one: it fails closed ([`unscoped`]).
fn now() -> Scope {
    SCOPE
        .try_with(Clone::clone)
        .unwrap_or_else(|_| unscoped(STRICT))
}

/// A catalog read outside any scope: a panic if `strict`, else a warning
/// ([`warn_lost`]) and nothing served.
fn unscoped(strict: bool) -> Scope {
    counted(strict);
    assert!(
        !strict,
        "catalog read outside any scope (P9-12): wrap the request in \
         `catalog::scope::within(hidden, ..)` for a person, or the task in \
         `catalog::scope::whole(reason, ..)` for the server's own work"
    );
    warn_lost("a catalog read named no scope; it is served nothing (P9-12)");
    Scope::Nothing
}

/// Work served nothing because it named no scope: said the first time,
/// with where it was (a backtrace), then at most once a minute, so a path
/// that names none does not flood the log.
fn warn_lost(what: &str) {
    match warn_now() {
        None => {}
        Some(true) => tracing::warn!(
            backtrace = %std::backtrace::Backtrace::force_capture(),
            "{what}. This is a bug: please report it"
        ),
        Some(false) => tracing::warn!("{what}. This is a bug: please report it"),
    }
}

/// Whether to warn of work served nothing now, and if so whether it is
/// the first time: the first time, then at most once a minute.
fn warn_now() -> Option<bool> {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    /// Seconds after `START` of the last warning, plus one; 0 is never.
    static LAST: AtomicU64 = AtomicU64::new(0);
    const EVERY: Duration = Duration::from_secs(60);
    let now = START.get_or_init(Instant::now).elapsed().as_secs() + 1;
    let last = LAST.load(Ordering::Relaxed);
    ((last == 0 || now >= last + EVERY.as_secs())
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok())
    .then_some(last == 0)
}

/// How many reads named no scope, and spawns carried none, in this
/// process: in a debug or test build each also panics, but a panic in a
/// task nobody joins is only logged, so a test server's stop asserts
/// none happened ([`unscoped_reads`]).
static UNSCOPED: AtomicU64 = AtomicU64::new(0);

/// Count a read or spawn with no scope, where it panics too.
fn counted(strict: bool) {
    if strict {
        UNSCOPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// How many catalog reads named no scope, and spawns carried none, in
/// this process so far: each a bug, even one in a task that is never
/// joined, whose panic only the log shows. For a test to assert 0.
#[cfg(any(test, feature = "test-support"))]
pub fn unscoped_reads() -> u64 {
    UNSCOPED.load(Ordering::Relaxed)
}

/// `f`, to be run on a task of its own, served as the request this is
/// called in is: for work spawned on a person's behalf that reads the
/// catalog. Wrap the future at the spawn site, while the request's scope
/// is still at hand: `tokio::spawn(scope::carry(work))`.
///
/// Called where no request is in progress, the work has lost whose it
/// is: a debug or test build panics, and a release build logs a warning
/// and serves it nothing (every call is `NotSetUp`).
pub fn carry<F: Future>(f: F) -> impl Future<Output = F::Output> {
    carry_as(STRICT, f)
}

/// [`carry`], panicking outside a request only if `strict`.
pub(super) fn carry_as<F: Future>(strict: bool, f: F) -> impl Future<Output = F::Output> {
    let scope = SCOPE.try_with(Clone::clone).unwrap_or_else(|_| {
        counted(strict);
        assert!(
            !strict,
            "catalog::scope::carry outside a request: the work spawned here \
             would read the catalog as nobody's (P9-12)"
        );
        warn_lost("work spawned on a person's behalf lost whose it is; it is served no catalog");
        Scope::Nothing
    });
    SCOPE.scope(scope, f)
}

/// `f`, to be run on a task of its own, in the scope this is called in,
/// if any: for a helper that spawns whatever work it is handed, as
/// `spoolframe_server::runtime::to_the_end` does. Called outside any scope, `f` has
/// none either, and its catalog reads fail closed as the caller's would.
pub fn pass_on<F: Future>(f: F) -> impl Future<Output = F::Output> {
    let scope = SCOPE.try_with(Clone::clone).ok();
    async move {
        match scope {
            Some(scope) => SCOPE.scope(scope, f).await,
            None => f.await,
        }
    }
}

/// What the work in a task may see of the catalog: every source, every
/// source but some, or none. Each caller says what it does with each, so
/// none takes work served nothing for work that sees everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// Every source: the server's own work ([`whole`]), or a person
    /// nothing is hidden from.
    Everything,
    /// Every source but these: a person some are hidden from.
    Without(Arc<BTreeSet<LibraryId>>),
    /// No source: work that named no scope (in a release build), or lost
    /// the one it had ([`carry`]).
    Nothing,
}

/// What the work this runs in may see. Outside any scope, it named no
/// one: a debug or test build panics, and a release build sees
/// [`Seen::Nothing`].
pub fn seen_now() -> Seen {
    match now() {
        Scope::Person(None) | Scope::Whole => Seen::Everything,
        Scope::Person(Some(hidden)) => Seen::Without(hidden),
        Scope::Nothing => Seen::Nothing,
    }
}

/// The hidden sources as text, for a cache shared between people to key
/// its entries by: empty for the whole catalog, and never empty for work
/// served nothing, so it never takes the whole catalog's entries.
pub fn key_now() -> String {
    match seen_now() {
        Seen::Everything => String::new(),
        Seen::Without(hidden) => hidden
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" "),
        Seen::Nothing => "!nothing".into(),
    }
}

/// Run a test's `f` as a person who sees every library: what a test of a
/// person's request means when it is not about sharing.
#[cfg(any(test, feature = "test-support"))]
pub async fn as_person<F: Future>(f: F) -> F::Output {
    within(BTreeSet::new(), f).await
}

/// Run a test's `f` as the server's own work: what a test of the catalog,
/// or of a background job, means.
#[cfg(any(test, feature = "test-support"))]
pub async fn as_server<F: Future>(f: F) -> F::Output {
    whole("a test of the server's own work", f).await
}

/// Run a test's `f` as work that lost whose it is: what a release build
/// serves a read that named no scope ([`Seen::Nothing`]).
#[cfg(any(test, feature = "test-support"))]
pub async fn as_lost<F: Future>(f: F) -> F::Output {
    SCOPE.scope(Scope::Nothing, f).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<LibraryId> {
        ids.iter().map(|id| id.parse().unwrap()).collect()
    }

    #[tokio::test]
    async fn a_request_carries_its_hidden_sources_and_whole_hides_none() {
        let inside = within(set(&["plex:2"]), async {
            let seen = seen_now();
            let whole = whole("a test", async { seen_now() }).await;
            (seen, whole, key_now())
        })
        .await;
        assert_eq!(inside.0, Seen::Without(Arc::new(set(&["plex:2"]))));
        assert_eq!(inside.1, Seen::Everything);
        assert_eq!(inside.2, "plex:2");
        assert_eq!(
            within(set(&[]), async { seen_now() }).await,
            Seen::Everything
        );
        assert_eq!(whole("a test", async { key_now() }).await, "");
    }

    #[tokio::test]
    #[should_panic(expected = "catalog read outside any scope")]
    async fn asking_whose_read_this_is_outside_any_scope_panics_in_a_test_build() {
        drop(seen_now());
    }

    #[test]
    fn a_read_outside_any_scope_in_a_release_build_is_served_nothing() {
        assert_eq!(unscoped(false), Scope::Nothing);
    }

    #[tokio::test]
    async fn a_spawned_task_carries_the_request_s_scope_only_when_wrapped() {
        let (bare, carried) = within(set(&["plex:2"]), async {
            let bare = tokio::spawn(async { SCOPE.try_with(|_| ()).is_ok() });
            let carried = tokio::spawn(carry(async { seen_now() }));
            (bare.await.unwrap(), carried.await.unwrap())
        })
        .await;
        assert!(!bare, "tokio does not carry task-locals");
        assert_eq!(carried, Seen::Without(Arc::new(set(&["plex:2"]))));
    }

    #[tokio::test]
    async fn a_request_that_hides_nothing_is_still_a_request_to_carry() {
        let carried = within(set(&[]), async {
            tokio::spawn(carry(async { seen_now() })).await.unwrap()
        })
        .await;
        assert_eq!(carried, Seen::Everything);
    }

    #[tokio::test]
    async fn passing_on_keeps_the_scope_there_is_and_makes_none_up() {
        let kept = within(set(&["plex:2"]), async {
            tokio::spawn(pass_on(async { seen_now() })).await.unwrap()
        })
        .await;
        assert_eq!(kept, Seen::Without(Arc::new(set(&["plex:2"]))));
        let none = tokio::spawn(pass_on(async { SCOPE.try_with(|_| ()).is_ok() }))
            .await
            .unwrap();
        assert!(!none, "outside any scope, the work has none either");
    }

    #[tokio::test]
    #[should_panic(expected = "carry outside a request")]
    async fn carrying_outside_a_request_panics_in_a_test_build() {
        drop(carry(async {}));
    }

    #[tokio::test]
    async fn carrying_outside_a_request_in_a_release_build_serves_nothing() {
        let (seen, key) = carry_as(false, async { (seen_now(), key_now()) }).await;
        assert_eq!(seen, Seen::Nothing, "served nothing, not everything");
        assert_ne!(key, "", "never the whole catalog's cache entries");
    }

    #[test]
    fn work_served_nothing_is_warned_of_with_where_the_first_time_only() {
        // The limiter is the process's: whichever test asks first is
        // told it is the first.
        let first = warn_now();
        let again = warn_now();
        assert!(matches!(first, Some(true) | None), "{first:?}");
        assert_eq!(again, None, "a second warning within the minute");
    }

    #[tokio::test]
    async fn a_read_or_spawn_with_no_scope_is_counted_where_it_panics() {
        let before = unscoped_reads();
        let read = std::panic::catch_unwind(|| unscoped(true));
        assert!(read.is_err());
        let spawned = std::panic::catch_unwind(|| drop(carry_as(true, async {})));
        assert!(spawned.is_err());
        assert!(unscoped_reads() >= before + 2);
    }
}
