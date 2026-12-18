//! The catalog's replies kept in memory for a short while (foyer, without
//! a disk tier), so Home and browsing ask the Plex servers less.
//!
//! Only replies with nothing of a user's in them are kept, and that is so
//! by construction: a catalog's items carry no watch state (the Plex
//! catalog drops Plex's `viewOffset`, `viewCount` and `lastViewedAt`), and
//! each user's state is filled in from Spoolframe's own store after the
//! catalog is read ([`crate::watch::Watch::fill`]). A position written or
//! a sync from Plex a moment ago therefore shows on the next read, kept
//! reply or not. Plex's watch states themselves (the sync's) are read
//! from Plex, never from here.
//!
//! What can go stale is the library itself: an item added, edited or
//! removed in Plex. A reply is used for [`KEPT_FOR`] after it was asked
//! for, unless Plex's events say sooner that something it was built from
//! changed (RFC-007): each read is given the tags of what it reads, and a
//! reply stamped before a change of any of them is not used, nor answered
//! stale ([`spoolframe_plex::changes`]). Up to [`STALE_FOR`], it is still answered at once, and asked for
//! again in the background, once however many read it meanwhile: a new
//! episode shows on Home the time after next. A replaced catalog (a
//! library or Plex server added, removed or changed) forgets every reply,
//! those being fetched as it was replaced among them.
//!
//! An item that is not found, or not served, is kept as such for
//! [`MISSING_FOR`]: Home and the recently played row ask for the same
//! gone items more than once in one request. Any other failure is never
//! kept. Callers that miss one reply together share one fetch.
//!
//! A read made [`fresh_only`] takes a reply only within [`KEPT_FOR`]:
//! not one answered stale, nor a failure kept. A flush looks an item up
//! so, past a miss kept a minute, and a paired server's kept show is
//! built so, as it is reused far longer than a reply.
//!
//! Not kept: searches (each is typed once), files' paths (a playback
//! checks the file), artwork and preview indexes (their own caches).

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use spoolframe_catalog::flight::{Flights, Role};
use spoolframe_catalog::{CatalogError, ItemPage, ItemWithChildren};
use spoolframe_plex::{Changes, Stamp, Stamped, Tag};
use spoolframe_types::{Item, Library, LibraryId};

use crate::meter::Counter;
use crate::meter::caches::{CacheStats, Evictions};

/// How long a reply is used as it is.
pub const KEPT_FOR: Duration = Duration::from_secs(60);

/// How long a reply past [`KEPT_FOR`] is still answered, while it is
/// asked for again.
pub const STALE_FOR: Duration = Duration::from_secs(600);

/// How long an item not found, or not served, is answered so.
pub const MISSING_FOR: Duration = Duration::from_secs(60);

tokio::task_local! {
    /// Set in a read made [`fresh_only`].
    static FRESH_ONLY: ();
}

/// Run `f` with every kept reply it reads taken only within
/// [`KEPT_FOR`]: one past it is read again, not answered stale, and a
/// failure kept is asked again. What it reads is kept as any read's.
pub async fn fresh_only<F: Future>(f: F) -> F::Output {
    FRESH_ONLY.scope((), f).await
}

/// Whether this runs in [`fresh_only`].
pub(crate) fn fresh_only_now() -> bool {
    FRESH_ONLY.try_with(|_| ()).is_ok()
}

/// A catalog call, by what it asks for: ids as their text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Call {
    Libraries,
    /// A library, the offset and the limit.
    Items(String, u32, u32),
    Item(String),
    Episodes(String),
    ExternalIds(String),
    PersonItems(String),
    RecentlyAdded(u32),
}

impl Call {
    /// Whether the call is about a paired server's `fed:` id: an item, a
    /// library or a person of theirs.
    pub(super) fn is_federated(&self) -> bool {
        match self {
            Call::Libraries | Call::RecentlyAdded(_) => false,
            Call::Items(id, ..)
            | Call::Item(id)
            | Call::Episodes(id)
            | Call::ExternalIds(id)
            | Call::PersonItems(id) => spoolframe_protocol::federation::federated_id(id),
        }
    }
}

/// The sources a view does not serve (P9-12): `None` for the whole
/// catalog. Part of each reply's key, so a reply made for one person is
/// never served to another who may see less.
pub type Scope = Option<Arc<BTreeSet<LibraryId>>>;

/// A kept reply's key: the call, under the scope it was made for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    scope: Scope,
    call: Call,
}

/// What a call answered.
#[derive(Debug, Clone)]
pub enum Reply {
    Libraries(Vec<Library>),
    Page(ItemPage),
    Item(Box<ItemWithChildren>),
    List(Vec<Item>),
    Ids(Vec<spoolframe_types::ExternalId>),
}

impl Reply {
    /// Whether nothing was left out of it: only a meta library's page can
    /// be partial.
    fn is_whole(&self) -> bool {
        match self {
            Reply::Page(page) => page.left_out.is_empty(),
            _ => true,
        }
    }
}

/// A failure kept: what was asked is not there, or not served.
#[derive(Debug, Clone)]
enum Missing {
    NotFound(String),
    NotServed(String),
}

impl Missing {
    fn of(e: &CatalogError) -> Option<Self> {
        match e {
            CatalogError::NotFound(id) => Some(Missing::NotFound(id.clone())),
            CatalogError::NotServed(id) => Some(Missing::NotServed(id.clone())),
            _ => None,
        }
    }

    fn error(&self) -> CatalogError {
        match self {
            Missing::NotFound(id) => CatalogError::NotFound(id.clone()),
            Missing::NotServed(id) => CatalogError::NotServed(id.clone()),
        }
    }
}

/// A reply or a failure kept, and under which catalog.
#[derive(Debug)]
struct Answer {
    generation: u64,
    answer: Result<Arc<Reply>, Missing>,
}

/// An answer kept, when it was asked for, and as its read started on the
/// changes' counter.
type Kept = Stamped<Answer>;

/// Replies let go of before the memory limit made them go: all of them
/// as the catalog was replaced (counted once per replace), and each one
/// found past [`KEPT_FOR`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Invalidated {
    pub replaced: u64,
    pub expired: u64,
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

pub struct Replies {
    inner: Arc<Inner>,
}

struct Inner {
    cache: foyer::Cache<Key, Kept>,
    /// Bumped as the catalog is replaced: a reply of another is not used.
    generation: AtomicU64,
    /// The fetches under way, so callers that miss together fetch once.
    /// Each with its read's stamp: a caller whose tags changed since
    /// starts its own.
    fetching: Flights<Key, Reply, CatalogError, Stamp>,
    /// The stale replies being asked for again in the background, by the
    /// generation they were asked in: one of a replaced catalog does not
    /// hold back the new catalog's.
    refreshing: Mutex<HashSet<(u64, Key)>>,
    /// [`KEPT_FOR`], but in tests.
    kept_for: Duration,
    now: Clock,
    /// What changed in Plex, which a reply's tags are checked against.
    changes: Arc<Changes>,
    /// The limit last set: foyer says only the one it was built with.
    limit: AtomicU64,
    hits: Counter,
    /// Reads that fetched from the catalog themselves: each one a Plex
    /// read.
    misses: Counter,
    /// Reads that missed but joined a fetch already under way: no Plex
    /// read of their own.
    joined: Counter,
    evictions: Arc<Counter>,
    replaced: Counter,
    expired: Counter,
}

impl std::fmt::Debug for Replies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replies")
            .field("limit", &self.limit())
            .finish_non_exhaustive()
    }
}

impl Replies {
    /// At most `bytes` of replies, about: a reply weighs as its items do
    /// as JSON.
    pub fn new(bytes: u64) -> Self {
        Self::following(bytes, Changes::new())
    }

    /// At most `bytes` of replies, which go out of date as `changes`
    /// says.
    pub fn following(bytes: u64, changes: Arc<Changes>) -> Self {
        Self::with_clock(bytes, KEPT_FOR, Arc::new(Instant::now), changes)
    }

    fn with_clock(bytes: u64, kept_for: Duration, now: Clock, changes: Arc<Changes>) -> Self {
        let evictions = Arc::new(Counter::default());
        let cache = foyer::CacheBuilder::new(bytes as usize)
            .with_name("plex-replies")
            .with_event_listener(Arc::new(Evictions::new(evictions.clone())))
            .with_eviction_config(foyer::LruConfig {
                high_priority_pool_ratio: 0.0,
            })
            .with_weighter(|key: &Key, kept: &Kept| weigh(key, kept))
            .build();
        Self {
            inner: Arc::new(Inner {
                cache,
                generation: AtomicU64::new(0),
                fetching: Flights::default(),
                refreshing: Mutex::default(),
                kept_for,
                now,
                changes,
                limit: AtomicU64::new(bytes),
                hits: Counter::default(),
                misses: Counter::default(),
                joined: Counter::default(),
                evictions,
                replaced: Counter::default(),
                expired: Counter::default(),
            }),
        }
    }

    /// Forget every reply and every failure kept, and every fetch under
    /// way: the catalog was replaced.
    pub fn forget(&self) {
        let inner = &self.inner;
        inner.generation.fetch_add(1, Ordering::SeqCst);
        inner.fetching.forget(|_| true);
        inner.cache.clear();
        inner.replaced.inc();
    }

    /// Change the limit; a lower one evicts at once.
    pub fn set_limit(&self, bytes: u64) {
        self.inner.limit.store(bytes, Ordering::Relaxed);
        if let Err(e) = self.inner.cache.resize(bytes as usize) {
            tracing::warn!(error = %e, "cannot change the Plex replies' memory limit");
        }
    }

    /// The most they may take, in bytes.
    pub fn limit(&self) -> u64 {
        self.inner.limit.load(Ordering::Relaxed)
    }

    /// Bytes kept now.
    pub fn memory_bytes(&self) -> u64 {
        self.inner.cache.usage() as u64
    }

    /// Their memory, reads and evictions now; no disk (P3-14).
    pub fn stats(&self) -> CacheStats {
        let inner = &self.inner;
        CacheStats {
            memory_bytes: self.memory_bytes(),
            disk_bytes: None,
            hits: inner.hits.get(),
            misses: inner.misses.get(),
            joined: Some(inner.joined.get()),
            evictions: inner.evictions.get(),
        }
    }

    pub fn invalidated(&self) -> Invalidated {
        Invalidated {
            replaced: self.inner.replaced.get(),
            expired: self.inner.expired.get(),
        }
    }

    /// `call`'s reply in `scope`: kept, if it was asked for less than
    /// [`KEPT_FOR`] ago under this catalog and that scope, and none of
    /// `tags`, what it is built from, changed since; kept and asked
    /// for again in the background, up to [`STALE_FOR`]; otherwise
    /// `fetch`ed, once for every caller missing it together. It is kept
    /// if it succeeds whole: a meta library's page that left a source out
    /// is not kept (review of PR #80), its walk being kept a moment by the
    /// composite with what was left out. Not found and not served are
    /// kept [`MISSING_FOR`]; no other failure is.
    ///
    /// `of` finds the reply's value, `into` makes one of it. `fetch` makes
    /// the fetch, and is called only after this catalog's generation is
    /// read: what it chooses to read from (the catalog served now) is
    /// then never older than the generation its reply is kept under. The
    /// fetch it makes owns what it reads with: it may run after this
    /// caller has gone. A paired server's call is only fetched.
    pub async fn read<T, M, F>(
        &self,
        scope: Option<&Arc<BTreeSet<LibraryId>>>,
        call: Call,
        tags: &[Tag],
        of: fn(&Reply) -> Option<&T>,
        into: fn(T) -> Reply,
        fetch: M,
    ) -> Result<T, CatalogError>
    where
        T: Clone + Send + 'static,
        M: FnOnce() -> F,
        F: Future<Output = Result<T, CatalogError>> + Send + 'static,
    {
        self.read_noted(scope, call, tags, of, into, fetch).await.0
    }

    /// [`Self::read`], and how it was answered, for a span's `cache`:
    /// `hit`, `stale`, `missing` (a failure kept), `miss`, `joined` (a
    /// fetch under way), or `none` (a paired server's call).
    pub async fn read_noted<T, M, F>(
        &self,
        scope: Option<&Arc<BTreeSet<LibraryId>>>,
        call: Call,
        tags: &[Tag],
        of: fn(&Reply) -> Option<&T>,
        into: fn(T) -> Reply,
        fetch: M,
    ) -> (Result<T, CatalogError>, &'static str)
    where
        T: Clone + Send + 'static,
        M: FnOnce() -> F,
        F: Future<Output = Result<T, CatalogError>> + Send + 'static,
    {
        // Replies are kept for Plex's answers only: a paired server's
        // cache (`fed:` ids) is read from this server's own database, and
        // a sync changes it at any time.
        if call.is_federated() {
            return (fetch().await, "none");
        }
        let inner = &self.inner;
        // Before `fetch` chooses which catalog is served: a reply of one
        // replaced after this is never kept, as a replace swaps the
        // catalog before it bumps the generation.
        let generation = inner.generation.load(Ordering::SeqCst);
        let key = Key {
            scope: scope.cloned(),
            call,
        };
        let mut stale = None;
        let any = !fresh_only_now();
        // One that changed in Plex since its read started is not used,
        // not even stale: it is a miss.
        if let Some(entry) = inner.cache.get(&key)
            && entry.value().value.generation == generation
            && inner.changes.fresh(entry.value().stamp, tags)
        {
            let kept = entry.value();
            let age = (inner.now)().saturating_duration_since(kept.at);
            match &kept.value.answer {
                Err(missing) if any && age < MISSING_FOR => {
                    inner.hit();
                    return (Err(missing.error()), "missing");
                }
                Ok(reply) => match of(reply) {
                    Some(value) if age < inner.kept_for => {
                        inner.hit();
                        return (Ok(value.clone()), "hit");
                    }
                    Some(value) if any && age < STALE_FOR => stale = Some(value.clone()),
                    _ => {}
                },
                Err(_) => {}
            }
            inner.expired.inc();
        }
        // As the read begins: a fetch under way that began before a
        // change of `tags` is not joined.
        let stamp = inner.changes.stamp();
        let fill = Inner::fill(inner.clone(), key.clone(), generation, stamp, fetch(), into);
        if let Some(value) = stale {
            inner.hit();
            inner.refresh(key, generation, stamp, tags.to_vec(), fill);
            return (Ok(value), "stale");
        }
        crate::meter::caches::record_hit(false);
        let (answer, role) = inner
            .fetching
            .run_from(key, generation, stamp, inner.changes.joins(tags), fill)
            .await;
        // Counted once the read knows whether it fetched: a miss is a
        // read of the catalog's own, a joined one is not.
        let outcome = if role == Role::Joined {
            inner.joined.inc();
            "joined"
        } else {
            inner.misses.inc();
            "miss"
        };
        let value = answer.map_err(CatalogError::from_shared).and_then(|reply| {
            of(&reply).cloned().ok_or_else(|| CatalogError::Backend {
                url: String::new(),
                call: "a kept reply".into(),
                item: None,
                message: "the reply kept is of another call".into(),
            })
        });
        (value, outcome)
    }

    /// How many stale replies are being asked for again, for tests.
    #[cfg(test)]
    fn refreshing(&self) -> usize {
        self.inner.refreshing.lock().len()
    }
}

impl Inner {
    fn hit(&self) {
        self.hits.inc();
        crate::meter::caches::record_hit(true);
    }

    /// `fetch`, begun at `stamp`, its reply kept whole, or its failure
    /// kept when it is one that is, unless the catalog was replaced since
    /// `generation`.
    async fn fill<T, F>(
        inner: Arc<Self>,
        key: Key,
        generation: u64,
        stamp: Stamp,
        fetch: F,
        into: fn(T) -> Reply,
    ) -> Result<Arc<Reply>, CatalogError>
    where
        F: Future<Output = Result<T, CatalogError>>,
    {
        let at = (inner.now)();
        let answer = fetch.await.map(|value| Arc::new(into(value)));
        let kept = match &answer {
            Ok(reply) if reply.is_whole() => Some(Ok(reply.clone())),
            Ok(_) => None,
            Err(e) => Missing::of(e).map(Err),
        };
        if let Some(answer) = kept
            && inner.generation.load(Ordering::SeqCst) == generation
        {
            inner
                .cache
                .insert(key, Stamped::new(at, stamp, Answer { generation, answer }));
        }
        answer
    }

    /// Ask for `key` again in the background with `fill`, unless it is
    /// asked for already. A failure leaves the stale reply as it is.
    fn refresh(
        self: &Arc<Self>,
        key: Key,
        generation: u64,
        stamp: Stamp,
        tags: Vec<Tag>,
        fill: impl Future<Output = Result<Arc<Reply>, CatalogError>> + Send + 'static,
    ) {
        let refreshing = (generation, key.clone());
        if !self.refreshing.lock().insert(refreshing.clone()) {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            // Gone however the refresh ends, a panic in it too.
            struct Done(Arc<Inner>, (u64, Key));
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.refreshing.lock().remove(&self.1);
                }
            }
            let _done = Done(inner.clone(), refreshing);
            let joins = inner.changes.joins(&tags);
            if let (Err(e), _) = inner
                .fetching
                .run_from(key, generation, stamp, joins, fill)
                .await
            {
                tracing::debug!(error = %e, "a stale catalog reply could not be asked for again");
            }
        });
    }
}

/// About how much memory `key` and what is kept of it take: the items as
/// JSON.
fn weigh(key: &Key, kept: &Kept) -> usize {
    let call = &key.call;
    let scope = key.scope.as_ref().map_or(0, |hidden| {
        hidden.iter().map(|id| id.key().len() + 16).sum()
    });
    let items = |items: &[Item]| -> usize {
        items
            .iter()
            .map(|i| serde_json::to_vec(i).map_or(1024, |j| j.len()))
            .sum()
    };
    let reply = match &kept.value.answer {
        Err(Missing::NotFound(id) | Missing::NotServed(id)) => id.len(),
        Ok(reply) => match &**reply {
            Reply::Libraries(libraries) => libraries.len() * 256,
            Reply::Page(page) => items(&page.items),
            Reply::Item(item) => {
                items(std::slice::from_ref(&item.item)) + items(&item.children) + 256
            }
            Reply::List(list) => items(list),
            Reply::Ids(ids) => ids.iter().map(|id| id.as_str().len()).sum(),
        },
    };
    let call = match call {
        Call::Libraries | Call::RecentlyAdded(_) => 0,
        Call::Items(id, ..)
        | Call::Item(id)
        | Call::Episodes(id)
        | Call::ExternalIds(id)
        | Call::PersonItems(id) => id.len(),
    };
    std::mem::size_of::<Key>() + std::mem::size_of::<Kept>() + scope + call + reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt as _;
    use std::sync::atomic::AtomicUsize;

    fn ids(reply: &Reply) -> Option<&Vec<spoolframe_types::ExternalId>> {
        match reply {
            Reply::Ids(ids) => Some(ids),
            _ => None,
        }
    }

    /// Replies on a clock the test moves.
    fn clocked() -> (Replies, Arc<Mutex<Instant>>) {
        let at = Arc::new(Mutex::new(Instant::now()));
        let clock = at.clone();
        let replies = Replies::with_clock(
            1 << 20,
            KEPT_FOR,
            Arc::new(move || *clock.lock()),
            Changes::new(),
        );
        (replies, at)
    }

    fn call() -> Call {
        Call::ExternalIds("plex:movie:1".into())
    }

    /// `replies`' answer to one call, counting the fetches in `asked`; the
    /// fetch answers `answer`.
    async fn ask_for(
        replies: &Replies,
        asked: &Arc<AtomicUsize>,
        answer: Result<&'static str, CatalogError>,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        let asked = asked.clone();
        replies
            .read(None, call(), &[], ids, Reply::Ids, move || async move {
                asked.fetch_add(1, Ordering::SeqCst);
                answer.map(|a| vec![a.into()])
            })
            .await
    }

    async fn ask(
        replies: &Replies,
        asked: &Arc<AtomicUsize>,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        ask_for(replies, asked, Ok("imdb://tt0078748")).await
    }

    #[tokio::test]
    async fn a_reply_is_kept_for_its_time() {
        let (replies, _) = clocked();
        let asked = Arc::default();
        for _ in 0..3 {
            assert_eq!(ask(&replies, &asked).await.unwrap(), ["imdb://tt0078748"]);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let stats = replies.stats();
        assert_eq!((stats.hits, stats.misses), (2, 1));
        assert!(stats.memory_bytes > 0);
    }

    /// Past its time, a reply is answered at once and asked for again in
    /// the background, once for every read of it meanwhile; the next read
    /// has the new one.
    #[tokio::test]
    async fn a_stale_reply_is_answered_and_asked_for_again_once() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        ask_for(&replies, &asked, Ok("old")).await.unwrap();
        *clock.lock() += KEPT_FOR;
        assert_eq!(ask_for(&replies, &asked, Ok("new")).await.unwrap(), ["old"]);
        assert_eq!(
            ask_for(&replies, &asked, Ok("newer")).await.unwrap(),
            ["old"]
        );
        while replies.refreshing() > 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(
            ask_for(&replies, &asked, Ok("newest")).await.unwrap(),
            ["new"]
        );
        assert_eq!(replies.invalidated().expired, 2);
    }

    #[tokio::test]
    async fn a_reply_past_its_stale_time_is_asked_for_at_once() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        ask_for(&replies, &asked, Ok("old")).await.unwrap();
        *clock.lock() += STALE_FOR;
        assert_eq!(ask_for(&replies, &asked, Ok("new")).await.unwrap(), ["new"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A refresh that fails leaves the stale reply to answer.
    #[tokio::test]
    async fn a_failed_refresh_keeps_the_stale_reply() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        ask_for(&replies, &asked, Ok("old")).await.unwrap();
        *clock.lock() += KEPT_FOR;
        let down = Err(CatalogError::NotSetUp);
        assert_eq!(ask_for(&replies, &asked, down).await.unwrap(), ["old"]);
        while replies.refreshing() > 0 {
            tokio::task::yield_now().await;
        }
        let down = Err(CatalogError::NotSetUp);
        assert_eq!(ask_for(&replies, &asked, down).await.unwrap(), ["old"]);
    }

    #[tokio::test]
    async fn a_lower_limit_evicts_at_once() {
        let replies = Replies::new(1 << 20);
        let asked = Arc::default();
        ask(&replies, &asked).await.unwrap();
        assert!(replies.memory_bytes() > 0);
        replies.set_limit(0);
        assert_eq!(replies.memory_bytes(), 0);
        assert_eq!(replies.limit(), 0);
    }

    /// Not found is answered so for a minute, then asked again.
    #[tokio::test]
    async fn an_item_not_found_is_kept_so_for_its_time() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        let gone = || Err(CatalogError::NotFound("plex:movie:1".into()));
        for _ in 0..2 {
            let read = ask_for(&replies, &asked, gone()).await;
            assert!(matches!(read, Err(CatalogError::NotFound(_))), "{read:?}");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        *clock.lock() += MISSING_FOR;
        assert_eq!(ask(&replies, &asked).await.unwrap(), ["imdb://tt0078748"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn another_failure_is_not_kept() {
        let (replies, _) = clocked();
        let asked = Arc::default();
        let down = Err(CatalogError::NotSetUp);
        assert!(ask_for(&replies, &asked, down).await.is_err());
        ask(&replies, &asked).await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// Two reads that miss together fetch once, and both have its answer;
    /// the one that joined is not counted as a miss.
    #[tokio::test]
    async fn reads_that_miss_together_fetch_once() {
        let (replies, _) = clocked();
        let asked = Arc::new(AtomicUsize::new(0));
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let wait = wait.shared();
        let read = |wait: futures_util::future::Shared<tokio::sync::oneshot::Receiver<()>>| {
            let asked = asked.clone();
            replies.read(None, call(), &[], ids, Reply::Ids, move || async move {
                asked.fetch_add(1, Ordering::SeqCst);
                let _ = wait.await;
                Ok(vec!["one".into()])
            })
        };
        let mut first = Box::pin(read(wait.clone()));
        assert!((&mut first).now_or_never().is_none());
        // Polled before the fetch ends, so it joins it.
        let mut second = Box::pin(read(wait));
        assert!((&mut second).now_or_never().is_none());
        go.send(()).unwrap();
        let (a, b) = tokio::join!(first, second);
        assert_eq!(
            (a.unwrap(), b.unwrap()),
            (vec!["one".into()], vec!["one".into()])
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // One read of the catalog, so one miss; the other joined it.
        let stats = replies.stats();
        assert_eq!((stats.hits, stats.misses, stats.joined), (0, 1, Some(1)));
    }

    /// P9-12: a reply made for one scope is not served to another: the
    /// whole catalog's is not served to a person with a source hidden,
    /// nor theirs to someone who may see it.
    #[tokio::test]
    async fn a_reply_is_kept_apart_for_each_scope() {
        let replies = Replies::new(1 << 20);
        let narrowed: Arc<BTreeSet<LibraryId>> = Arc::new(["plex:2".parse().unwrap()].into());
        let asked = Arc::new(AtomicUsize::new(0));
        let read = async |scope: Option<&Arc<BTreeSet<LibraryId>>>, answer: &'static str| {
            let asked = asked.clone();
            replies
                .read(
                    scope,
                    Call::Item("plex:movie:22".into()),
                    &[],
                    ids,
                    Reply::Ids,
                    move || async move {
                        asked.fetch_add(1, Ordering::SeqCst);
                        Ok(vec![answer.into()])
                    },
                )
                .await
                .unwrap()
        };
        assert_eq!(read(None, "whole").await, ["whole"]);
        assert_eq!(read(Some(&narrowed), "narrowed").await, ["narrowed"]);
        assert_eq!(read(None, "again").await, ["whole"]);
        assert_eq!(read(Some(&narrowed), "again").await, ["narrowed"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A replaced catalog forgets every reply and every failure kept, and
    /// one fetched from the catalog it replaced while that happened is
    /// neither kept nor joined.
    #[tokio::test]
    async fn a_replaced_catalog_forgets_and_keeps_nothing_of_the_old_one() {
        let (replies, _) = clocked();
        let asked = Arc::default();
        ask(&replies, &asked).await.unwrap();
        replies.forget();
        ask(&replies, &asked).await.unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(replies.invalidated().replaced, 1);
        // A failure kept is forgotten too.
        replies.forget();
        let gone = Err(CatalogError::NotFound("plex:movie:1".into()));
        assert!(ask_for(&replies, &asked, gone).await.is_err());
        replies.forget();
        assert_eq!(
            ask_for(&replies, &asked, Ok("back")).await.unwrap(),
            ["back"]
        );
        // Replaced while the old catalog answers: a read after it fetches
        // on its own, and the old answer is not kept.
        replies.forget();
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let mut old =
            Box::pin(
                replies.read(None, call(), &[], ids, Reply::Ids, move || async move {
                    let _ = wait.await;
                    Ok(vec!["old".into()])
                }),
            );
        assert!((&mut old).now_or_never().is_none());
        replies.forget();
        let new = ask_for(&replies, &asked, Ok("new")).await.unwrap();
        assert_eq!(new, ["new"]);
        go.send(()).unwrap();
        assert_eq!(old.await.unwrap(), ["old"]);
        assert_eq!(
            ask_for(&replies, &asked, Ok("newer")).await.unwrap(),
            ["new"]
        );
    }

    /// The catalog a read fetches from is chosen after the generation is
    /// read: a read made ready while the old catalog was served, and
    /// polled after it was replaced, reads the new one, and keeps that.
    /// Chosen before (as the fetch's own future once was), it read the
    /// old catalog and kept it under the new generation.
    #[tokio::test]
    async fn a_read_chooses_its_catalog_after_the_generation() {
        let (replies, _) = clocked();
        let served = Arc::new(Mutex::new("old"));
        let read = |served: Arc<Mutex<&'static str>>| {
            replies.read(None, call(), &[], ids, Reply::Ids, move || {
                let catalog = *served.lock();
                async move { Ok(vec![catalog.into()]) }
            })
        };
        let ready = read(served.clone());
        *served.lock() = "new";
        replies.forget();
        assert_eq!(ready.await.unwrap(), ["new"]);
        let asked = Arc::default();
        assert_eq!(
            ask_for(&replies, &asked, Ok("fetched")).await.unwrap(),
            ["new"]
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    /// A refresh of a replaced catalog's reply still under way does not
    /// hold back the new catalog's refresh of the same call.
    #[tokio::test]
    async fn an_old_catalog_s_refresh_does_not_hold_back_the_new_one_s() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        ask_for(&replies, &asked, Ok("old")).await.unwrap();
        *clock.lock() += KEPT_FOR;
        let (_hold, wait) = tokio::sync::oneshot::channel::<()>();
        let stale = replies
            .read(None, call(), &[], ids, Reply::Ids, move || async move {
                let _ = wait.await;
                Ok(vec!["never".into()])
            })
            .await
            .unwrap();
        assert_eq!(stale, ["old"]);
        assert_eq!(replies.refreshing(), 1);
        replies.forget();
        ask_for(&replies, &asked, Ok("new")).await.unwrap();
        *clock.lock() += KEPT_FOR;
        assert_eq!(
            ask_for(&replies, &asked, Ok("newer")).await.unwrap(),
            ["new"]
        );
        assert_eq!(replies.refreshing(), 2, "the new catalog's refresh");
    }

    /// A read made fresh only takes no reply past its minute, and no
    /// failure kept: it waits for the catalog, and keeps what it read.
    #[tokio::test]
    async fn a_fresh_only_read_takes_neither_a_stale_reply_nor_a_kept_miss() {
        let (replies, clock) = clocked();
        let asked = Arc::default();
        ask_for(&replies, &asked, Ok("old")).await.unwrap();
        *clock.lock() += KEPT_FOR;
        let read = fresh_only(ask_for(&replies, &asked, Ok("new"))).await;
        assert_eq!(read.unwrap(), ["new"]);
        assert_eq!(replies.refreshing(), 0, "answered stale");
        let gone = || Err(CatalogError::NotFound("plex:movie:1".into()));
        *clock.lock() += STALE_FOR;
        assert!(ask_for(&replies, &asked, gone()).await.is_err());
        let read = fresh_only(ask_for(&replies, &asked, Ok("back"))).await;
        assert_eq!(read.unwrap(), ["back"]);
        assert_eq!(ask(&replies, &asked).await.unwrap(), ["back"], "kept");
        assert_eq!(asked.load(Ordering::SeqCst), 4);
    }

    /// Replies following `changes`, and a read of `call` tagged `tags`
    /// that answers `answer` and counts its fetches in `asked`.
    async fn tagged(
        replies: &Replies,
        call: Call,
        tags: &[Tag],
        asked: &Arc<AtomicUsize>,
        answer: &'static str,
    ) -> Vec<spoolframe_types::ExternalId> {
        let asked = asked.clone();
        replies
            .read(None, call, tags, ids, Reply::Ids, move || async move {
                asked.fetch_add(1, Ordering::SeqCst);
                Ok(vec![answer.into()])
            })
            .await
            .unwrap()
    }

    /// RFC-007: an item edited in Plex is read again at the next read,
    /// within its minute; another item's reply stays kept.
    #[tokio::test]
    async fn a_reply_whose_item_changed_is_read_again_and_the_others_stay() {
        let changes = Changes::new();
        let replies = Replies::following(1 << 20, changes.clone());
        let (one, two) = (Arc::default(), Arc::default());
        let tags_of = |key: &str| [Tag::item("plex", key), Tag::server("plex")];
        let call = |key: &str| Call::ExternalIds(format!("plex:movie:{key}"));
        tagged(&replies, call("1"), &tags_of("1"), &one, "before").await;
        tagged(&replies, call("2"), &tags_of("2"), &two, "kept").await;
        changes.touch([Tag::item("plex", "1")]);
        assert_eq!(
            tagged(&replies, call("1"), &tags_of("1"), &one, "after").await,
            ["after"]
        );
        assert_eq!(
            tagged(&replies, call("2"), &tags_of("2"), &two, "again").await,
            ["kept"]
        );
        assert_eq!(one.load(Ordering::SeqCst), 2);
        assert_eq!(two.load(Ordering::SeqCst), 1);
    }

    /// RFC-007: a reply past its minute whose item changed is not
    /// answered stale: the read waits for Plex.
    #[tokio::test]
    async fn a_changed_reply_is_not_answered_stale() {
        let (replies, clock) = {
            let at = Arc::new(Mutex::new(Instant::now()));
            let clock = at.clone();
            let changes = Changes::new();
            (
                Replies::with_clock(1 << 20, KEPT_FOR, Arc::new(move || *clock.lock()), changes),
                at,
            )
        };
        let tags = [Tag::Recent];
        let asked = Arc::default();
        tagged(&replies, Call::RecentlyAdded(5), &tags, &asked, "old").await;
        *clock.lock() += KEPT_FOR;
        replies.inner.changes.touch([Tag::Recent]);
        assert_eq!(
            tagged(&replies, Call::RecentlyAdded(5), &tags, &asked, "new").await,
            ["new"]
        );
    }

    /// RFC-007: a read under way as its item changes is answered, but
    /// what it read is not kept: the next read asks Plex again.
    #[tokio::test]
    async fn a_read_under_way_as_its_item_changes_is_not_kept() {
        let changes = Changes::new();
        let replies = Replies::following(1 << 20, changes.clone());
        let tags = [Tag::item("plex", "1"), Tag::server("plex")];
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let mut under_way =
            Box::pin(
                replies.read(None, call(), &tags, ids, Reply::Ids, move || async move {
                    let _ = wait.await;
                    Ok(vec!["read before the edit".into()])
                }),
            );
        assert!((&mut under_way).now_or_never().is_none());
        changes.touch([Tag::item("plex", "1")]);
        go.send(()).unwrap();
        assert_eq!(under_way.await.unwrap(), ["read before the edit"]);
        let asked = Arc::default();
        assert_eq!(
            tagged(&replies, call(), &tags, &asked, "read after").await,
            ["read after"]
        );
    }

    /// A request after an event, while a read begun before it is under
    /// way, does not join that read: its answer is already out of date.
    /// The request reads Plex again, at once.
    #[tokio::test]
    async fn a_request_after_a_change_does_not_join_a_read_under_way() {
        let changes = Changes::new();
        let replies = Replies::following(1 << 20, changes.clone());
        let tags = [Tag::item("plex", "1"), Tag::server("plex")];
        let (_go, wait) = tokio::sync::oneshot::channel::<()>();
        let mut under_way =
            Box::pin(
                replies.read(None, call(), &tags, ids, Reply::Ids, move || async move {
                    let _ = wait.await;
                    Ok(vec!["read before the edit".into()])
                }),
            );
        assert!((&mut under_way).now_or_never().is_none());
        changes.touch([Tag::item("plex", "1")]);
        let asked = Arc::default();
        let second = tokio::time::timeout(
            Duration::from_secs(5),
            tagged(&replies, call(), &tags, &asked, "read after"),
        )
        .await
        .expect("joined the read under way");
        assert_eq!(second, ["read after"]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
