//! Catalog reads kept in memory and answered at once, read again behind
//! what is shown once they are old (stale-while-revalidate): Home, the
//! libraries, a library's pages, an item's details and the playlists
//! ([`crate::ClientOptions::catalog_cache`], off by default).
//!
//! A kept value comes back at once. When it is older than its kind's
//! freshness, one re-read starts behind it; when what comes back
//! differs, [`crate::Session::catalog_changes`] says which read changed,
//! and the screen showing it reads it again, getting the new value.
//!
//! Entries are kept per session (server and user), so a profile never
//! sees another's. A change made through the session clears what it
//! touches before it is sent and after it is answered, whatever the
//! answer (a change that timed out may still have been made): watch
//! state clears all but the libraries and the playlists list; a playlist
//! or a heart Home, the items and the playlists; a Home row or the
//! recently played preferences Home; a pairing everything. The server's
//! playlist, heart and library events clear what they name for every
//! session on that server, and
//! [`crate::Client::watch_changed`] the items it is given, their shows
//! and Home. A read begun before a clear is not kept. Nothing is kept on
//! disk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tracing::Instrument as _;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, WeakShared};

use parking_lot::Mutex;
use spoolframe_protocol::playlists::PlaylistPage;
use spoolframe_protocol::{HomeScreen, Request};
use spoolframe_types::{
    Item, ItemFilter, ItemFilterValues, ItemSort, Library, LibraryId, MediaId, MetaScope,
};
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::{ItemDetail, ItemsPage, PlaylistList, SdkError};

/// The catalog cache's settings ([`crate::ClientOptions::catalog_cache`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    /// The most reads kept, over every session; the least recently read
    /// go first.
    pub capacity: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self { capacity: 3000 }
    }
}

/// One read the cache keeps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum CatalogKey {
    Home,
    Libraries,
    /// A page of a library. `order`: its sort and filter, as the SDK
    /// keys them; empty for the plain listing.
    Items {
        library: LibraryId,
        offset: u32,
        limit: u32,
        order: String,
    },
    Item(MediaId),
    Playlists,
    /// A page of a playlist's entries.
    Playlist {
        id: String,
        offset: u32,
        limit: u32,
    },
    /// What a library can be sorted and filtered by, in `scope` as it
    /// was asked: `None` and `Some(Home)` are kept apart, as only a meta
    /// library takes them as one.
    FilterValues {
        library: LibraryId,
        scope: Option<MetaScope>,
    },
}

impl CatalogKey {
    /// The key of [`crate::Session::items_sorted`]'s page of `library`,
    /// as the cache keeps it: build it for the query a screen shows and
    /// compare it, `==`, with [`CatalogChanged::key`] to know whether a
    /// change is that screen's. An empty filter is no filter, and a
    /// filter's lists are taken as sets, as `items_sorted` takes them.
    /// `None` when the sort and filter cannot be keyed: such a page is
    /// never kept, so no change names it.
    pub fn items(
        library: &LibraryId,
        offset: u32,
        limit: u32,
        sort: Option<&ItemSort>,
        filter: Option<&ItemFilter>,
    ) -> Option<CatalogKey> {
        let filter = filter.filter(|f| !f.is_empty());
        Some(CatalogKey::Items {
            library: library.clone(),
            offset,
            limit,
            order: order_key(sort, filter)?,
        })
    }
}

/// How the catalog cache keys a page's `sort` and `filter`: empty for the
/// plain listing; `None` when they cannot be written, so the page is
/// asked and never kept (under `""` it would be taken for the plain
/// listing). A filter's lists are sets, so their order and repeats do not
/// make another key; the request itself is sent as given.
pub(crate) fn order_key(sort: Option<&ItemSort>, filter: Option<&ItemFilter>) -> Option<String> {
    /// `items` in one order, each once.
    fn as_set<T: serde::Serialize>(items: &mut Vec<T>) {
        let mut keyed: Vec<(String, T)> = items
            .drain(..)
            .map(|item| (serde_json::to_string(&item).unwrap_or_default(), item))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed.dedup_by(|a, b| a.0 == b.0);
        items.extend(keyed.into_iter().map(|(_, item)| item));
    }
    if sort.is_none() && filter.is_none() {
        return Some(String::new());
    }
    let filter = filter.cloned().map(|mut f| {
        as_set(&mut f.watched);
        as_set(&mut f.genres);
        as_set(&mut f.resolutions);
        as_set(&mut f.dynamic_ranges);
        as_set(&mut f.content_ratings);
        as_set(&mut f.sources);
        f
    });
    serde_json::to_string(&(sort, filter)).ok()
}

/// A kept read of this session whose re-read came back different: read
/// it again ([`crate::Session::catalog_changes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogChanged {
    pub key: CatalogKey,
}

/// A session's [`CatalogChanged`]s, as they come.
pub struct CatalogChanges {
    scope: Scope,
    changes: Option<broadcast::Receiver<(Scope, CatalogKey)>>,
}

impl CatalogChanges {
    pub(crate) fn of(scope: Scope, catalog: Option<&CatalogCache>) -> Self {
        Self {
            scope,
            changes: catalog.map(CatalogCache::changes),
        }
    }

    /// The next change; `None` once the client is gone, and at once with
    /// the cache off. Changes missed while not listening are skipped: the
    /// screen reads again what it shows.
    pub async fn recv(&mut self) -> Option<CatalogChanged> {
        let changes = self.changes.as_mut()?;
        loop {
            match changes.recv().await {
                Ok((scope, key)) if scope == self.scope => return Some(CatalogChanged { key }),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// A read's answer, as kept.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Home(Box<HomeScreen>),
    Libraries(Vec<Library>),
    Items(ItemsPage),
    Item(Box<ItemDetail>),
    Playlists(Box<PlaylistList>),
    Playlist(Box<PlaylistPage>),
    FilterValues(Box<ItemFilterValues>),
}

impl Value {
    /// How long it is shown before a re-read starts behind it: what
    /// changes often (Home, the playlists) soonest, music latest.
    fn freshness(&self) -> Duration {
        const SECOND: Duration = Duration::from_secs(1);
        const MINUTE: Duration = Duration::from_secs(60);
        match self {
            Value::Home(_) => 10 * SECOND,
            Value::Playlists(_) | Value::Playlist(_) | Value::FilterValues(_) => 30 * SECOND,
            Value::Items(_) => 2 * MINUTE,
            Value::Libraries(_) => 10 * MINUTE,
            Value::Item(detail) => match detail.item {
                Item::Movie(_) | Item::Episode(_) | Item::Show(_) | Item::Season(_) => 5 * MINUTE,
                Item::Artist(_) | Item::Album(_) | Item::Track(_) => 10 * MINUTE,
            },
        }
    }
}

/// What a change clears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Clear {
    /// Watch state: all but the libraries, the playlists list and the
    /// filter values (which count no watch state).
    Watch,
    /// A heart, or a playlist's entries: Home, the items, the playlists
    /// and the filter values.
    Items,
    /// Playlist `id` changed or went: its pages, the list, the items
    /// (which name their playlists) and Home.
    Playlist(String),
    /// Pinned changed: the list and Home.
    Pins,
    /// A Home row.
    Home,
    /// Items whose watch state changed elsewhere, their shows and
    /// seasons with them: those and Home.
    Watched(HashSet<MediaId>),
    Everything,
}

impl Clear {
    fn clears(&self, key: &CatalogKey) -> bool {
        use CatalogKey as K;
        match self {
            Clear::Everything => true,
            Clear::Home => matches!(key, K::Home),
            Clear::Pins => matches!(key, K::Home | K::Playlists),
            Clear::Items => matches!(
                key,
                K::Home | K::Item(_) | K::Playlists | K::Playlist { .. } | K::FilterValues { .. }
            ),
            Clear::Playlist(id) => match key {
                K::Home | K::Item(_) | K::Playlists => true,
                K::Playlist { id: kept, .. } => kept == id,
                _ => false,
            },
            Clear::Watch => !matches!(key, K::Libraries | K::Playlists | K::FilterValues { .. }),
            Clear::Watched(ids) => match key {
                K::Home => true,
                K::Item(id) => ids.contains(id),
                _ => false,
            },
        }
    }
}

/// What `request` changes of what is kept, if anything.
pub(crate) fn clears(request: &Request) -> Option<Clear> {
    use Request as R;
    Some(match request {
        // A paired server's item, reported to this one: that item, not the
        // whole of watch state.
        R::UpdateWatchProgress { id, .. } => Clear::Watched(HashSet::from([id.clone()])),
        R::StartPlayback { .. }
        | R::StopPlayback { .. }
        | R::MarkWatched { .. }
        | R::MarkUnwatched { .. }
        | R::HideFromContinueWatching { .. }
        | R::UnhideFromContinueWatching { .. }
        | R::SetPlayFrom { .. }
        | R::PlayPlaylist { .. }
        | R::NextInPlaylist { .. }
        | R::SyncOfflineWatch { .. } => Clear::Watch,
        R::CreatePlaylist { .. }
        | R::UpdatePlaylist { .. }
        | R::EditPlaylist { .. }
        | R::DeletePlaylist { .. }
        | R::SetPlaylistSettings { .. }
        | R::ImportPlexPlaylists { .. }
        | R::RemovePlaylistArt { .. }
        | R::Like { .. }
        | R::Unlike { .. }
        | R::SyncOfflinePlays { .. } => Clear::Items,
        R::PinPlaylist { .. } | R::UnpinPlaylist { .. } | R::DismissPinNotes => Clear::Pins,
        // How Home's "Recently played" row shows each kind.
        R::SetServerRow { .. } | R::SetRecentlyPlayedPreferences { .. } => Clear::Home,
        R::PairServer(_) | R::ShareLibraries(_) | R::LeaveServer | R::Logout => Clear::Everything,
        _ => return None,
    })
}

/// Whose entries: one user signed in on one server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Scope {
    pub(crate) server: String,
    pub(crate) user: String,
}

type Key = (Scope, CatalogKey);

struct Entry {
    /// Shared, so a read clones the `Arc` under the lock, not the value.
    value: Arc<Value>,
    fetched: Instant,
    last_read: u64,
    /// A re-read of it is in flight.
    revalidating: bool,
}

/// The most cold reads coordinated at once; past it, a read fetches on
/// its own.
const FLIGHTS: usize = 256;

/// A cold read's fetch, as every caller of its key awaits it.
type Fetching = BoxFuture<'static, Result<Arc<Value>, SdkError>>;

/// A cold read in flight that later callers of its key join
/// (single-flight). Held weakly: once every caller has gone, the fetch
/// is dropped, and with it the request.
struct Flight {
    stamp: Stamp,
    id: u64,
    flying: WeakShared<Fetching>,
}

/// Goes with a flight's fetch, ended or dropped: the flight is no longer
/// joined.
struct Landing {
    cache: Weak<CatalogCache>,
    key: Key,
    id: u64,
}

impl Drop for Landing {
    fn drop(&mut self) {
        // Never dropped under the state's lock: the fetch it goes with is
        // dropped by a caller of `read`, or ends while one polls it,
        // neither under the lock.
        if let Some(cache) = self.cache.upgrade() {
            let mut state = cache.state.lock();
            if state
                .flights
                .get(&self.key)
                .is_some_and(|f| f.id == self.id)
            {
                state.flights.remove(&self.key);
            }
        }
    }
}

/// How a read is answered, as found under the lock.
enum Lookup {
    Kept {
        value: Arc<Value>,
        revalidate: bool,
    },
    /// A flight to await: `role` is `leader` or `joined`, as the span
    /// names it.
    Flying {
        flying: Shared<Fetching>,
        role: &'static str,
    },
    Bypass,
}

/// What had been cleared when a read began: it is kept only when
/// nothing that covers it was cleared since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    scope: u64,
    server: u64,
    all: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    /// Each entry by its `last_read`, oldest first: what is evicted.
    by_read: BTreeMap<u64, Key>,
    tick: u64,
    /// One more for each clear: a read begun before it is not kept.
    generations: HashMap<Scope, u64>,
    /// One more for each clear of a whole server. A server-wide clear
    /// bumps only the scopes it knows; this covers a read by a user who
    /// had nothing kept yet when it began.
    epochs: HashMap<String, u64>,
    /// One more for each [`CatalogCache::clear_all`].
    all: u64,
    /// Cold reads in flight, joined by later callers of the same key
    /// begun since the same clears.
    flights: HashMap<Key, Flight>,
    last_flight: u64,
}

impl State {
    fn stamp(&self, scope: &Scope) -> Stamp {
        Stamp {
            scope: self.generations.get(scope).copied().unwrap_or(0),
            server: self.epochs.get(&scope.server).copied().unwrap_or(0),
            all: self.all,
        }
    }

    /// Every read of `server` begun before now is not kept.
    fn bump_server(&mut self, server: &str) {
        *self.epochs.entry(server.to_owned()).or_default() += 1;
    }

    fn scopes_of(&self, server: &str) -> Vec<Scope> {
        self.entries
            .keys()
            .map(|(s, _)| s)
            .chain(self.generations.keys())
            .filter(|s| s.server == server)
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    fn clear(&mut self, scope: &Scope, clear: &Clear) {
        let by_read = &mut self.by_read;
        self.entries.retain(|(s, key), entry| {
            let keep = s != scope || !clear.clears(key);
            if !keep {
                by_read.remove(&entry.last_read);
            }
            keep
        });
        // Only weak handles go: no fetch is dropped under the lock.
        self.flights
            .retain(|(s, key), _| s != scope || !clear.clears(key));
        *self.generations.entry(scope.clone()).or_default() += 1;
    }

    /// `key` was read now.
    fn touch(&mut self, key: &Key) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(key) {
            self.by_read.remove(&entry.last_read);
            entry.last_read = tick;
            self.by_read.insert(tick, key.clone());
        }
    }

    /// Keep `entry` as `key`, read now; past `capacity`, the entry read
    /// longest ago goes.
    fn insert(&mut self, key: Key, mut entry: Entry, capacity: usize) {
        self.tick += 1;
        entry.last_read = self.tick;
        self.by_read.insert(self.tick, key.clone());
        if let Some(old) = self.entries.insert(key, entry) {
            self.by_read.remove(&old.last_read);
        }
        if self.entries.len() > capacity
            && let Some((_, oldest)) = self.by_read.pop_first()
        {
            self.entries.remove(&oldest);
        }
    }
}

/// The kept reads of every session.
pub(crate) struct CatalogCache {
    state: Mutex<State>,
    changes: broadcast::Sender<(Scope, CatalogKey)>,
    runtime: tokio::runtime::Handle,
    capacity: usize,
}

impl CatalogCache {
    pub(crate) fn new(runtime: tokio::runtime::Handle, config: CacheConfig) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            changes: broadcast::channel(64).0,
            runtime,
            capacity: config.capacity,
        })
    }

    fn changes(&self) -> broadcast::Receiver<(Scope, CatalogKey)> {
        self.changes.subscribe()
    }

    /// Forget what `clear` covers of `scope`'s reads; reads in flight are
    /// not kept.
    pub(crate) fn clear(&self, scope: &Scope, clear: &Clear) {
        self.state.lock().clear(scope, clear);
    }

    /// [`Self::clear`] for every user of `server`.
    pub(crate) fn clear_server(&self, server: &str, clear: &Clear) {
        let mut state = self.state.lock();
        state.bump_server(server);
        // A user with nothing kept has no scope here, but may have reads
        // in flight.
        state
            .flights
            .retain(|(s, key), _| s.server != server || !clear.clears(key));
        for scope in state.scopes_of(server) {
            state.clear(&scope, clear);
        }
    }

    /// The watch state of `items` changed on `server`: those, the shows
    /// and seasons of kept episodes and seasons among them, and Home go.
    pub(crate) fn watch_changed(&self, server: &str, items: &[MediaId]) {
        let mut state = self.state.lock();
        state.bump_server(server);
        for scope in state.scopes_of(server) {
            let mut ids: HashSet<MediaId> = items.iter().cloned().collect();
            for id in items {
                let key = (scope.clone(), CatalogKey::Item(id.clone()));
                if let Some(Value::Item(detail)) = state.entries.get(&key).map(|e| &*e.value) {
                    match &detail.item {
                        Item::Episode(e) => {
                            ids.insert(e.show_id.clone());
                            ids.insert(e.season_id.clone());
                        }
                        Item::Season(s) => {
                            ids.insert(s.show_id.clone());
                        }
                        _ => {}
                    }
                }
            }
            state.clear(&scope, &Clear::Watched(ids));
        }
    }

    /// Forget everything.
    pub(crate) fn clear_all(&self) {
        let mut state = self.state.lock();
        state.entries.clear();
        state.by_read.clear();
        state.flights.clear();
        state.all += 1;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    #[cfg(test)]
    fn flights(&self) -> usize {
        self.state.lock().flights.len()
    }

    /// Start `fetching` as the flight of `key`, which later callers join;
    /// it keeps its value itself, whichever caller polls it to the end.
    fn fly<Fut>(
        self: &Arc<Self>,
        state: &mut State,
        key: &Key,
        stamp: Stamp,
        fetching: Fut,
    ) -> Shared<Fetching>
    where
        Fut: Future<Output = Result<Value, SdkError>> + Send + 'static,
    {
        state.last_flight += 1;
        let id = state.last_flight;
        let landing = Landing {
            cache: Arc::downgrade(self),
            key: key.clone(),
            id,
        };
        let flying = async move {
            let fetched = fetching.await.map(Arc::new);
            if let (Ok(value), Some(cache)) = (&fetched, landing.cache.upgrade()) {
                cache.keep(landing.key.clone(), stamp, value.clone());
            }
            drop(landing);
            fetched
        }
        .boxed()
        .shared();
        if let Some(weak) = flying.downgrade() {
            state.flights.insert(
                key.clone(),
                Flight {
                    stamp,
                    id,
                    flying: weak,
                },
            );
        }
        flying
    }

    /// The kept value of `read` at once, a re-read started behind it when
    /// it is old; else `fetch`ed now, and kept. Cold reads of one key are
    /// one fetch (single-flight): a caller joins a fetch in flight begun
    /// since the same clears. `fetch` only makes its future: it may be
    /// called under the cache's lock.
    ///
    /// A caller whose scope was cleared while its fetch was in flight,
    /// whether it began that fetch or joined it, is not answered with it:
    /// it reads again, once. That second answer is returned even if
    /// another clear came during it (bounded: a stream of clears cannot
    /// keep a read waiting), but it is not kept then.
    pub(crate) async fn read<F, Fut>(
        self: &Arc<Self>,
        scope: &Scope,
        read: CatalogKey,
        fetch: F,
    ) -> Result<Value, SdkError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Value, SdkError>> + Send + 'static,
    {
        let key = (scope.clone(), read);
        let span = tracing::Span::current();
        let mut may_read_again = true;
        loop {
            let now = Instant::now();
            let (lookup, stamp) = {
                let mut state = self.state.lock();
                state.touch(&key);
                let stamp = state.stamp(scope);
                let lookup = match state.entries.get_mut(&key) {
                    Some(entry) => {
                        let stale = now.duration_since(entry.fetched) >= entry.value.freshness();
                        let revalidate = stale && !entry.revalidating;
                        entry.revalidating |= revalidate;
                        Lookup::Kept {
                            value: entry.value.clone(),
                            revalidate,
                        }
                    }
                    None => {
                        let joined = state
                            .flights
                            .get(&key)
                            .filter(|f| f.stamp == stamp)
                            .and_then(|f| f.flying.upgrade());
                        match joined {
                            Some(flying) => Lookup::Flying {
                                flying,
                                role: "joined",
                            },
                            None if state.flights.len() >= FLIGHTS => Lookup::Bypass,
                            None => Lookup::Flying {
                                flying: self.fly(&mut state, &key, stamp, fetch()),
                                role: "leader",
                            },
                        }
                    }
                };
                (lookup, stamp)
            };
            let fetched = match lookup {
                Lookup::Kept { value, revalidate } => {
                    span.record("cache", if revalidate { "stale" } else { "fresh" });
                    if revalidate {
                        self.revalidate(key, stamp, fetch(), &span);
                    }
                    return Ok(Value::clone(&value));
                }
                Lookup::Flying { flying, role } => {
                    span.record("cache", "miss");
                    span.record("flight", role);
                    flying.await
                }
                Lookup::Bypass => {
                    span.record("cache", "miss");
                    span.record("flight", "bypass");
                    let fetched = fetch().await.map(Arc::new);
                    if let Ok(value) = &fetched {
                        self.keep(key.clone(), stamp, value.clone());
                    }
                    fetched
                }
            };
            let cleared = self.state.lock().stamp(scope) != stamp;
            if cleared && may_read_again {
                may_read_again = false;
                continue;
            }
            return fetched.map(|value| Value::clone(&value));
        }
    }

    /// Read `key` again behind its kept value, with `fetching`.
    fn revalidate<Fut>(
        self: &Arc<Self>,
        key: Key,
        stamp: Stamp,
        fetching: Fut,
        read: &tracing::Span,
    ) where
        Fut: Future<Output = Result<Value, SdkError>> + Send + 'static,
    {
        let cache = self.clone();
        // A root of its own, linked to the read: as its child it would
        // hold the read's span, and the app's above it, open until the
        // re-read ends, long after the answer.
        let revalidating = tracing::trace_span!(
            target: "spoolframe_perf",
            parent: None,
            "sdk.revalidate",
            changed = tracing::field::Empty,
        );
        revalidating.follows_from(read);
        self.runtime.spawn(
            async move {
                let fetched = fetching.await;
                cache.revalidated(key, stamp, fetched);
            }
            .instrument(revalidating),
        );
    }

    /// Keep a value read now, unless its scope was cleared since the read
    /// began.
    fn keep(&self, key: Key, stamp: Stamp, value: Arc<Value>) {
        let mut state = self.state.lock();
        if state.stamp(&key.0) != stamp {
            return;
        }
        let entry = Entry {
            value,
            fetched: Instant::now(),
            last_read: 0,
            revalidating: false,
        };
        state.insert(key, entry, self.capacity);
    }

    /// A re-read is in: kept, and said when it differs.
    fn revalidated(&self, key: Key, stamp: Stamp, fetched: Result<Value, SdkError>) {
        let changed = {
            let mut state = self.state.lock();
            let current = state.stamp(&key.0) == stamp;
            let Some(entry) = state.entries.get_mut(&key) else {
                return;
            };
            // Done either way: an entry a clear left kept must be read
            // again when next stale, not served stale until evicted.
            entry.revalidating = false;
            if !current {
                // Read before a clear: neither kept nor said.
                return;
            }
            match fetched {
                Ok(value) => {
                    let changed = *entry.value != value;
                    entry.value = Arc::new(value);
                    entry.fetched = Instant::now();
                    changed
                }
                Err(error) => {
                    // The kept value stays; the next read tries again.
                    tracing::debug!(%error, read = ?key.1, "a catalog re-read failed");
                    false
                }
            }
        };
        tracing::Span::current().record("changed", changed);
        if changed {
            let (scope, read) = key;
            // Nobody listening is fine: nothing shows it.
            let _ = self.changes.send((scope, read));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_types::{LibraryKind, Namespace};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn scope(user: &str) -> Scope {
        Scope {
            server: "srv".into(),
            user: user.into(),
        }
    }

    fn libraries(title: &str) -> Value {
        Value::Libraries(vec![Library {
            id: LibraryId::new(Namespace::Plex, "1").unwrap(),
            title: title.into(),
            kind: LibraryKind::Movies,
            server: None,
            sources: Vec::new(),
        }])
    }

    fn home() -> Value {
        Value::Home(Box::new(HomeScreen {
            continue_watching: Vec::new(),
            next_up: Vec::new(),
            recently_added: Vec::new(),
            unavailable: Vec::new(),
            servers: Vec::new(),
        }))
    }

    /// A server whose answer the test sets, counting the reads.
    #[derive(Default)]
    struct Server {
        reads: AtomicUsize,
        title: Mutex<String>,
    }

    impl Server {
        fn fetch(
            self: &Arc<Self>,
        ) -> impl Future<Output = Result<Value, SdkError>> + Send + 'static {
            let server = self.clone();
            async move {
                server.reads.fetch_add(1, SeqCst);
                Ok(libraries(&server.title.lock()))
            }
        }
    }

    async fn read(cache: &Arc<CatalogCache>, server: &Arc<Server>, who: &str) -> Value {
        cache
            .read(&scope(who), CatalogKey::Libraries, || server.fetch())
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_fresh_read_is_answered_from_what_was_kept() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Server::default());
        read(&cache, &server, "alice").await;
        read(&cache, &server, "alice").await;
        assert_eq!(server.reads.load(SeqCst), 1);
        // Another profile's is its own.
        read(&cache, &server, "bob").await;
        assert_eq!(server.reads.load(SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_read_is_shown_and_read_again_once_behind_it() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut changes = cache.changes();
        let server = Arc::new(Server::default());
        *server.title.lock() = "Films".into();
        read(&cache, &server, "alice").await;
        tokio::time::advance(Duration::from_secs(600)).await;
        *server.title.lock() = "Movies".into();
        assert_eq!(read(&cache, &server, "alice").await, libraries("Films"));
        assert_eq!(read(&cache, &server, "alice").await, libraries("Films"));
        let change = changes.recv().await.unwrap();
        assert_eq!(change.1, CatalogKey::Libraries);
        assert_eq!(
            server.reads.load(SeqCst),
            2,
            "one re-read for two stale reads"
        );
        assert_eq!(read(&cache, &server, "alice").await, libraries("Movies"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_re_read_that_finds_nothing_new_says_nothing() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut changes = cache.changes();
        let server = Arc::new(Server::default());
        read(&cache, &server, "alice").await;
        tokio::time::advance(Duration::from_secs(600)).await;
        read(&cache, &server, "alice").await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(server.reads.load(SeqCst), 2);
        assert!(changes.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_change_clears_home_but_keeps_the_libraries() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Server::default());
        read(&cache, &server, "alice").await;
        cache
            .read(&scope("alice"), CatalogKey::Home, || async { Ok(home()) })
            .await
            .unwrap();
        cache.clear(&scope("alice"), &Clear::Watch);
        assert_eq!(cache.len(), 1);
        cache.clear_server("srv", &Clear::Everything);
        assert_eq!(cache.len(), 0);
    }

    /// What is kept of `key` for `who`.
    fn kept_value(cache: &CatalogCache, who: &str, key: &CatalogKey) -> Option<Value> {
        cache
            .state
            .lock()
            .entries
            .get(&(scope(who), key.clone()))
            .map(|e| Value::clone(&e.value))
    }

    /// Alice's read of the libraries, held while `clear` runs: its
    /// answer, what is kept then, and the fetches made.
    async fn read_across(clear: impl FnOnce(&CatalogCache)) -> (Value, Option<Value>, usize) {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut reading = Box::pin(gated_read(&cache, &server, CatalogKey::Libraries));
        assert!(reading.as_mut().now_or_never().is_none());
        clear(&cache);
        server.open();
        let answer = reading.await.unwrap();
        let kept = kept_value(&cache, "alice", &CatalogKey::Libraries);
        (answer, kept, server.reads.load(SeqCst))
    }

    /// A read begun before a clear is not answered with, nor keeps, what
    /// it fetched: it reads again.
    #[tokio::test(start_paused = true)]
    async fn a_read_begun_before_a_clear_reads_again() {
        let read_again = Some(libraries("read 2"));
        let (answer, kept, reads) =
            read_across(|cache| cache.clear(&scope("alice"), &Clear::Everything)).await;
        assert_eq!(
            (Some(answer), kept, reads),
            (read_again.clone(), read_again, 2)
        );
    }

    /// A server-wide clear covers a user who had nothing kept when it
    /// came: their read begun before it reads again too.
    #[tokio::test(start_paused = true)]
    async fn a_read_begun_before_a_server_wide_clear_reads_again_for_a_new_user() {
        let read_again = Some(libraries("read 2"));
        let (answer, kept, reads) =
            read_across(|cache| cache.clear_server("srv", &Clear::Everything)).await;
        assert_eq!(
            (Some(answer), kept, reads),
            (read_again.clone(), read_again, 2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_begun_before_everything_was_forgotten_reads_again() {
        let read_again = Some(libraries("read 2"));
        let (answer, kept, reads) = read_across(CatalogCache::clear_all).await;
        assert_eq!(
            (Some(answer), kept, reads),
            (read_again.clone(), read_again, 2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn another_servers_clear_keeps_a_read_in_flight() {
        let first = Some(libraries("read 1"));
        let (answer, kept, reads) =
            read_across(|cache| cache.clear_server("other", &Clear::Everything)).await;
        assert_eq!((Some(answer), kept, reads), (first.clone(), first, 1));
    }

    /// Cleared during its first fetch and again during its second, a read
    /// is answered by the second, which is not kept: it reads again once
    /// only.
    #[tokio::test(start_paused = true)]
    async fn a_read_cleared_twice_reads_again_once_only() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut reading = Box::pin(gated_read(&cache, &server, CatalogKey::Libraries));
        assert!(reading.as_mut().now_or_never().is_none());
        cache.clear(&scope("alice"), &Clear::Everything);
        server.let_one();
        assert!(reading.as_mut().now_or_never().is_none(), "reading again");
        assert_eq!(server.reads.load(SeqCst), 2);
        cache.clear(&scope("alice"), &Clear::Everything);
        server.let_one();
        // Polled once, not awaited: a third read would wait forever.
        assert_eq!(
            reading.as_mut().now_or_never(),
            Some(Ok(libraries("read 2")))
        );
        assert_eq!(server.reads.load(SeqCst), 2);
        assert_eq!(cache.len(), 0);
    }

    /// A screen's query keyed by [`CatalogKey::items`], its filter's lists
    /// in its own order, is the key a change of the kept page names.
    #[tokio::test(start_paused = true)]
    async fn a_change_names_the_key_a_screen_builds_for_its_query() {
        use spoolframe_types::{ItemFilter, LibraryId, Resolution, WatchedState};
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut changes = cache.changes();
        let movies: LibraryId = "meta:movies".parse().unwrap();
        let filter = |genres: [&str; 2], resolutions: [Resolution; 2]| ItemFilter {
            watched: vec![WatchedState::Unwatched],
            genres: genres.iter().map(|g| (*g).to_owned()).collect(),
            resolutions: resolutions.to_vec(),
            ..ItemFilter::default()
        };
        let read = filter(["Drama", "Comedy"], [Resolution::Uhd, Resolution::Sd]);
        let shown = filter(["Comedy", "Drama"], [Resolution::Sd, Resolution::Uhd]);
        let other = filter(["Drama", "Horror"], [Resolution::Uhd, Resolution::Sd]);
        let kept = CatalogKey::items(&movies, 0, 50, None, Some(&read)).unwrap();
        let title = Arc::new(Mutex::new(String::from("Films")));
        let alice = scope("alice");
        let read = || {
            let title = title.clone();
            cache.read(&alice, kept.clone(), move || {
                let title = title.clone();
                async move { Ok(libraries(&title.lock())) }
            })
        };
        read().await.unwrap();
        tokio::time::advance(Duration::from_secs(600)).await;
        *title.lock() = "Movies".into();
        read().await.unwrap();
        let (_, changed) = changes.recv().await.unwrap();
        assert_eq!(
            Some(changed.clone()),
            CatalogKey::items(&movies, 0, 50, None, Some(&shown))
        );
        assert_ne!(
            Some(changed),
            CatalogKey::items(&movies, 0, 50, None, Some(&other))
        );
    }

    #[test]
    fn an_empty_filter_is_the_plain_listings_key() {
        let movies = "plex:1".parse().unwrap();
        let empty = spoolframe_types::ItemFilter::default();
        assert_eq!(
            CatalogKey::items(&movies, 0, 50, None, Some(&empty)),
            Some(CatalogKey::Items {
                library: movies.clone(),
                offset: 0,
                limit: 50,
                order: String::new(),
            })
        );
    }

    fn filter_values(genre: &str) -> Value {
        Value::FilterValues(Box::new(ItemFilterValues {
            genres: vec![spoolframe_types::Counted {
                value: genre.into(),
                count: Some(1),
            }],
            ..Default::default()
        }))
    }

    fn values_of(library: &str, scope: Option<MetaScope>) -> CatalogKey {
        CatalogKey::FilterValues {
            library: library.parse().unwrap(),
            scope,
        }
    }

    /// Each scope of a meta library is its own read, `None` and Home too,
    /// and so is each library.
    #[tokio::test(start_paused = true)]
    async fn filter_values_are_kept_per_library_and_scope() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let reads = Arc::new(AtomicUsize::new(0));
        let keys = [
            values_of("meta:movies", None),
            values_of("meta:movies", Some(MetaScope::Home)),
            values_of("meta:movies", Some(MetaScope::Federated)),
            values_of("meta:movies", Some(MetaScope::All)),
            values_of("plex:1", None),
        ];
        for _ in 0..2 {
            for key in &keys {
                let reads = reads.clone();
                cache
                    .read(&scope("alice"), key.clone(), move || {
                        reads.fetch_add(1, SeqCst);
                        async { Ok(filter_values("Drama")) }
                    })
                    .await
                    .unwrap();
            }
        }
        assert_eq!(reads.load(SeqCst), keys.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_of_filter_values_is_not_kept() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let key = values_of("plex:1", None);
        let failed = cache
            .read(&scope("alice"), key.clone(), || async {
                Err(SdkError::Protocol("down".into()))
            })
            .await;
        assert!(failed.is_err());
        assert!(!kept(&cache, "alice", &key));
    }

    /// Stale filter values are shown and read again behind; a change is
    /// said only when the values differ.
    #[tokio::test(start_paused = true)]
    async fn stale_filter_values_say_a_change_only_when_they_differ() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut changes = cache.changes();
        let key = values_of("plex:1", None);
        let genre = Arc::new(Mutex::new(String::from("Drama")));
        let alice = scope("alice");
        let read = || {
            let genre = genre.clone();
            cache.read(&alice, key.clone(), move || {
                let values = filter_values(&genre.lock());
                async move { Ok(values) }
            })
        };
        read().await.unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        assert_eq!(read().await.unwrap(), filter_values("Drama"));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(changes.try_recv().is_err(), "the same values say nothing");
        tokio::time::advance(Duration::from_secs(31)).await;
        *genre.lock() = "Comedy".into();
        assert_eq!(read().await.unwrap(), filter_values("Drama"));
        let (_, changed) = changes.recv().await.unwrap();
        assert_eq!(changed, key);
        assert_eq!(read().await.unwrap(), filter_values("Comedy"));
    }

    #[test]
    fn a_filters_lists_in_another_order_or_repeated_are_the_same_key() {
        use spoolframe_types::{Resolution, WatchedState};
        let filter = ItemFilter {
            watched: vec![WatchedState::Watched, WatchedState::Unwatched],
            genres: vec!["Drama".into(), "Comedy".into()],
            resolutions: vec![Resolution::Sd, Resolution::Uhd],
            sources: vec!["plex:2".parse().unwrap(), "plex:1".parse().unwrap()],
            ..ItemFilter::default()
        };
        let reordered = ItemFilter {
            watched: vec![WatchedState::Unwatched, WatchedState::Watched],
            genres: vec!["Comedy".into(), "Drama".into(), "Comedy".into()],
            resolutions: vec![Resolution::Uhd, Resolution::Sd],
            sources: vec!["plex:1".parse().unwrap(), "plex:2".parse().unwrap()],
            ..ItemFilter::default()
        };
        assert_eq!(
            order_key(None, Some(&filter)),
            order_key(None, Some(&reordered))
        );
    }

    #[test]
    fn a_filter_of_other_genres_is_another_key() {
        let drama = ItemFilter {
            genres: vec!["Drama".into()],
            ..ItemFilter::default()
        };
        let comedy = ItemFilter {
            genres: vec!["Comedy".into()],
            ..ItemFilter::default()
        };
        assert_ne!(
            order_key(None, Some(&drama)),
            order_key(None, Some(&comedy))
        );
        assert_eq!(order_key(None, None), Some(String::new()));
    }

    #[test]
    fn filter_values_go_with_the_items_and_everything_but_not_watch_state() {
        let key = values_of("plex:1", None);
        assert!(Clear::Everything.clears(&key));
        assert!(Clear::Items.clears(&key));
        assert!(!Clear::Watch.clears(&key));
        assert!(!Clear::Home.clears(&key));
        assert!(!Clear::Pins.clears(&key));
        assert!(!Clear::Watched(HashSet::new()).clears(&key));
    }

    /// A server that holds every fetch until it is opened, counting the
    /// fetches begun, and those dropped before they ended.
    struct Gated {
        reads: AtomicUsize,
        dropped: Arc<AtomicUsize>,
        fail: std::sync::atomic::AtomicBool,
        /// No permits: a fetch waits until it is closed.
        gate: tokio::sync::Semaphore,
    }

    impl Default for Gated {
        fn default() -> Self {
            Self {
                reads: AtomicUsize::new(0),
                dropped: Arc::default(),
                fail: Default::default(),
                gate: tokio::sync::Semaphore::new(0),
            }
        }
    }

    /// Counts its fetch as dropped unless it ended.
    struct Unfinished(Option<Arc<AtomicUsize>>);

    impl Drop for Unfinished {
        fn drop(&mut self) {
            if let Some(dropped) = self.0.take() {
                dropped.fetch_add(1, SeqCst);
            }
        }
    }

    impl Gated {
        /// Every fetch held now and later goes on.
        fn open(&self) {
            self.gate.close();
        }

        /// One fetch held, the first, goes on.
        fn let_one(&self) {
            self.gate.add_permits(1);
        }

        /// The `n`th fetch answers `read n`.
        fn fetch(
            self: &Arc<Self>,
        ) -> impl Future<Output = Result<Value, SdkError>> + Send + 'static {
            let server = self.clone();
            async move {
                let n = server.reads.fetch_add(1, SeqCst) + 1;
                let mut unfinished = Unfinished(Some(server.dropped.clone()));
                if let Ok(permit) = server.gate.acquire().await {
                    permit.forget();
                }
                unfinished.0 = None;
                if server.fail.load(SeqCst) {
                    return Err(SdkError::Protocol("down".into()));
                }
                Ok(libraries(&format!("read {n}")))
            }
        }
    }

    fn gated_read(
        cache: &Arc<CatalogCache>,
        server: &Arc<Gated>,
        key: CatalogKey,
    ) -> impl Future<Output = Result<Value, SdkError>> + use<> {
        let (cache, server) = (cache.clone(), server.clone());
        async move { cache.read(&scope("alice"), key, || server.fetch()).await }
    }

    /// A re-read that lands after a clear which left its entry kept (a
    /// watch change keeps the libraries) is not kept, but the entry is
    /// read again when next stale rather than served stale for good.
    #[tokio::test(start_paused = true)]
    async fn a_re_read_across_a_clear_that_kept_its_entry_lets_the_next_re_read_start() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        server.let_one();
        gated_read(&cache, &server, CatalogKey::Libraries)
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(600)).await;
        // Stale: answered, and a re-read starts behind, held.
        gated_read(&cache, &server, CatalogKey::Libraries)
            .await
            .unwrap();
        until(|| server.reads.load(SeqCst) == 2).await;
        cache.watch_changed("srv", &[]);
        assert_eq!(cache.len(), 1, "the libraries stay kept");
        server.let_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let answer = gated_read(&cache, &server, CatalogKey::Libraries)
            .await
            .unwrap();
        assert_eq!(answer, libraries("read 1"), "the re-read was not kept");
        until(|| server.reads.load(SeqCst) == 3).await;
    }

    /// Yield until `done`; a failure, not a hang, when it never is.
    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..10_000 {
            if done() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("never came");
    }

    /// The callers awaiting `key`'s flight.
    fn callers(cache: &CatalogCache, key: &CatalogKey) -> usize {
        let flying = cache
            .state
            .lock()
            .flights
            .get(&(scope("alice"), key.clone()))
            .and_then(|f| f.flying.upgrade());
        // Counted, and dropped, with the lock let go.
        flying.and_then(|f| f.strong_count()).map_or(0, |n| n - 1)
    }

    fn page() -> CatalogKey {
        CatalogKey::Items {
            library: "plex:1".parse().unwrap(),
            offset: 0,
            limit: 50,
            order: String::new(),
        }
    }

    /// `n` callers of `key` at once: one fetch, which every caller is
    /// answered with, and which is kept.
    async fn callers_of_one_key_are_one_fetch(n: usize, key: CatalogKey) {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let reads = futures_util::future::join_all(
            (0..n).map(|_| gated_read(&cache, &server, key.clone())),
        );
        let (answers, ()) = futures_util::future::join(reads, async {
            until(|| callers(&cache, &key) == n).await;
            server.open();
        })
        .await;
        assert_eq!(server.reads.load(SeqCst), 1);
        assert!(answers.iter().all(|a| a == &Ok(libraries("read 1"))));
        assert_eq!(cache.flights(), 0);
        assert!(kept(&cache, "alice", &key));
    }

    #[tokio::test(start_paused = true)]
    async fn ten_callers_of_one_page_are_one_fetch() {
        callers_of_one_key_are_one_fetch(10, page()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_hundred_callers_of_one_libraries_filter_values_are_one_fetch() {
        callers_of_one_key_are_one_fetch(100, values_of("meta:movies", None)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn callers_of_other_keys_fetch_each_their_own() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let keys = [page(), values_of("plex:1", None)];
        let reads = futures_util::future::join_all(
            keys.iter()
                .flat_map(|key| [key.clone(), key.clone()])
                .map(|key| gated_read(&cache, &server, key)),
        );
        let (answers, ()) = futures_util::future::join(reads, async {
            until(|| keys.iter().all(|key| callers(&cache, key) == 2)).await;
            server.open();
        })
        .await;
        assert!(answers.iter().all(Result::is_ok));
        assert_eq!(server.reads.load(SeqCst), 2);
    }

    /// The fetch fails: every caller is told so, nothing is kept, and the
    /// next read fetches again.
    #[tokio::test(start_paused = true)]
    async fn a_failed_fetch_fails_every_caller_and_the_next_read_fetches_again() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        server.fail.store(true, SeqCst);
        let reads =
            futures_util::future::join_all((0..3).map(|_| gated_read(&cache, &server, page())));
        let (answers, ()) = futures_util::future::join(reads, async {
            until(|| callers(&cache, &page()) == 3).await;
            server.open();
        })
        .await;
        let down = Err(SdkError::Protocol("down".into()));
        assert!(answers.iter().all(|a| a == &down), "{answers:?}");
        assert_eq!(server.reads.load(SeqCst), 1);
        assert_eq!((cache.flights(), cache.len()), (0, 0));
        server.fail.store(false, SeqCst);
        let again = gated_read(&cache, &server, page()).await;
        assert_eq!(again, Ok(libraries("read 2")));
    }

    /// The caller that began the fetch gives up: the one that joined it
    /// is still answered by it.
    #[tokio::test(start_paused = true)]
    async fn a_caller_giving_up_leaves_the_others_their_answer() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut leader = Box::pin(gated_read(&cache, &server, page()));
        let mut joined = Box::pin(gated_read(&cache, &server, page()));
        assert!(leader.as_mut().now_or_never().is_none());
        assert!(joined.as_mut().now_or_never().is_none());
        drop(leader);
        server.open();
        assert_eq!(joined.await, Ok(libraries("read 1")));
        assert_eq!(server.reads.load(SeqCst), 1);
        assert_eq!(server.dropped.load(SeqCst), 0);
    }

    /// Every caller gives up: the fetch is dropped, so its request is,
    /// and the flight goes with it.
    #[tokio::test(start_paused = true)]
    async fn every_caller_giving_up_drops_the_fetch() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut leader = Box::pin(gated_read(&cache, &server, page()));
        let mut joined = Box::pin(gated_read(&cache, &server, page()));
        assert!(leader.as_mut().now_or_never().is_none());
        assert!(joined.as_mut().now_or_never().is_none());
        assert_eq!(cache.flights(), 1);
        drop((leader, joined));
        assert_eq!(server.dropped.load(SeqCst), 1);
        assert_eq!(cache.flights(), 0);
        server.open();
        assert_eq!(
            gated_read(&cache, &server, page()).await,
            Ok(libraries("read 2"))
        );
    }

    /// A clear while the fetch is in flight: its answer is not kept, and
    /// both the caller that began it and the one that joined it read
    /// again.
    #[tokio::test(start_paused = true)]
    async fn a_clear_during_the_fetch_keeps_nothing_and_every_caller_reads_again() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut leader = Box::pin(gated_read(&cache, &server, page()));
        let mut joined = Box::pin(gated_read(&cache, &server, page()));
        assert!(leader.as_mut().now_or_never().is_none());
        assert!(joined.as_mut().now_or_never().is_none());
        cache.clear(&scope("alice"), &Clear::Everything);
        assert_eq!(cache.flights(), 0);
        server.open();
        assert_eq!(leader.await, Ok(libraries("read 2")));
        assert_eq!(
            kept_value(&cache, "alice", &page()),
            Some(libraries("read 2")),
            "only the read after the clear"
        );
        assert_eq!(joined.await, Ok(libraries("read 2")));
        assert_eq!(server.reads.load(SeqCst), 2);
    }

    /// A read begun after a clear does not join the fetch begun before it.
    #[tokio::test(start_paused = true)]
    async fn a_read_after_a_clear_does_not_join_the_fetch_before_it() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let mut before = Box::pin(gated_read(&cache, &server, page()));
        assert!(before.as_mut().now_or_never().is_none());
        cache.clear_server("srv", &Clear::Everything);
        let mut after = Box::pin(gated_read(&cache, &server, page()));
        assert!(after.as_mut().now_or_never().is_none());
        assert_eq!(server.reads.load(SeqCst), 2);
        server.open();
        // Begun before the clear, it reads again, joining the one after.
        assert_eq!(before.await, Ok(libraries("read 2")));
        assert_eq!(after.await, Ok(libraries("read 2")));
        assert_eq!(server.reads.load(SeqCst), 2);
    }

    /// Past the most reads in flight, a read fetches on its own.
    #[tokio::test(start_paused = true)]
    async fn past_the_most_flights_a_read_fetches_on_its_own() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Gated::default());
        let many = futures_util::future::join_all((0..FLIGHTS).map(|i| {
            let key = CatalogKey::Playlist {
                id: i.to_string(),
                offset: 0,
                limit: 50,
            };
            gated_read(&cache, &server, key)
        }));
        let more = futures_util::future::join_all(
            (0..2).map(|_| gated_read(&cache, &server, CatalogKey::Home)),
        );
        let (_, more, ()) = futures_util::future::join3(many, more, async {
            until(|| server.reads.load(SeqCst) == FLIGHTS + 2).await;
            assert_eq!(cache.flights(), FLIGHTS);
            server.open();
        })
        .await;
        assert!(more.iter().all(Result::is_ok));
        assert_eq!(server.reads.load(SeqCst), FLIGHTS + 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_least_recently_read_goes_first_past_capacity() {
        let cache = CatalogCache::new(
            tokio::runtime::Handle::current(),
            CacheConfig { capacity: 2 },
        );
        let server = Arc::new(Server::default());
        read(&cache, &server, "a").await;
        read(&cache, &server, "b").await;
        read(&cache, &server, "a").await;
        read(&cache, &server, "c").await;
        assert_eq!(cache.len(), 2);
        // b went; a is still kept.
        read(&cache, &server, "a").await;
        assert_eq!(server.reads.load(SeqCst), 3);
    }

    fn detail(item: Item) -> Value {
        Value::Item(Box::new(ItemDetail {
            item,
            children: Vec::new(),
            markers: Vec::new(),
            playlists: Vec::new(),
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: None,
        }))
    }

    fn id(kind: spoolframe_types::MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    fn episode() -> Item {
        use spoolframe_types::{Episode, MediaKind, PlaybackState};
        Item::Episode(Episode {
            merge: Default::default(),
            id: id(MediaKind::Episode, "e1"),
            show_id: id(MediaKind::Show, "s"),
            show_title: None,
            season_id: id(MediaKind::Season, "s1"),
            season: 1,
            episode: 1,
            title: "Pilot".into(),
            summary: None,
            content_rating: None,
            year: None,
            air_date: None,
            duration: None,
            cast: Vec::new(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    async fn keep(cache: &Arc<CatalogCache>, who: &str, key: CatalogKey, value: Value) {
        cache
            .read(&scope(who), key, move || {
                let value = value.clone();
                async move { Ok(value) }
            })
            .await
            .unwrap();
    }

    fn kept(cache: &CatalogCache, who: &str, key: &CatalogKey) -> bool {
        cache
            .state
            .lock()
            .entries
            .contains_key(&(scope(who), key.clone()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_change_elsewhere_clears_the_items_their_show_and_home() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let episode_key = CatalogKey::Item(id(MediaKind::Episode, "e1"));
        let show = CatalogKey::Item(id(MediaKind::Show, "s"));
        let other = CatalogKey::Item(id(MediaKind::Show, "other"));
        for who in ["alice", "bob"] {
            keep(&cache, who, episode_key.clone(), detail(episode())).await;
            keep(&cache, who, show.clone(), libraries("not looked at")).await;
            keep(&cache, who, other.clone(), libraries("not looked at")).await;
            keep(&cache, who, CatalogKey::Home, home()).await;
            keep(&cache, who, CatalogKey::Libraries, libraries("Films")).await;
        }
        cache.watch_changed("srv", &[id(MediaKind::Episode, "e1")]);
        for who in ["alice", "bob"] {
            assert!(!kept(&cache, who, &episode_key));
            assert!(!kept(&cache, who, &show), "its show goes too");
            assert!(!kept(&cache, who, &CatalogKey::Home));
            assert!(kept(&cache, who, &other));
            assert!(kept(&cache, who, &CatalogKey::Libraries));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_playlist_event_clears_that_playlist_and_the_list_only() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let page = |id: &str| CatalogKey::Playlist {
            id: id.into(),
            offset: 0,
            limit: 50,
        };
        keep(&cache, "alice", page("a"), libraries("a")).await;
        keep(&cache, "alice", page("b"), libraries("b")).await;
        keep(&cache, "alice", CatalogKey::Playlists, libraries("list")).await;
        cache.clear_server("srv", &Clear::Playlist("a".into()));
        assert!(!kept(&cache, "alice", &page("a")));
        assert!(!kept(&cache, "alice", &CatalogKey::Playlists));
        assert!(kept(&cache, "alice", &page("b")));
    }

    #[tokio::test(start_paused = true)]
    async fn an_episode_stays_fresh_five_minutes_playlists_half_a_minute() {
        assert_eq!(detail(episode()).freshness(), Duration::from_secs(300));
        assert_eq!(
            Value::Playlists(Box::new(PlaylistList {
                playlists: Vec::new(),
                pin_notes: Vec::new(),
            }))
            .freshness(),
            Duration::from_secs(30)
        );
        assert_eq!(home().freshness(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sessions_changes_are_its_own() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut alices = CatalogChanges::of(scope("alice"), Some(&cache));
        let _ = cache.changes.send((scope("bob"), CatalogKey::Home));
        let _ = cache.changes.send((scope("alice"), CatalogKey::Libraries));
        assert_eq!(
            alices.recv().await,
            Some(CatalogChanged {
                key: CatalogKey::Libraries
            })
        );
        let mut off = CatalogChanges::of(scope("alice"), None);
        assert_eq!(off.recv().await, None);
    }

    #[test]
    fn each_change_clears_what_it_touches() {
        let id: MediaId = "plex:movie:1".parse().unwrap();
        assert_eq!(
            clears(&Request::MarkWatched { id: id.clone() }),
            Some(Clear::Watch)
        );
        // A paired server's item reported here: only it, and Home.
        assert_eq!(
            clears(&Request::UpdateWatchProgress {
                id: id.clone(),
                position_ms: 0
            }),
            Some(Clear::Watched(HashSet::from([id.clone()])))
        );
        assert_eq!(clears(&Request::Item { id }), None);
        assert_eq!(clears(&Request::DismissPinNotes), Some(Clear::Pins));
        let hidden = spoolframe_protocol::recently_played::RecentlyPlayedPreferences {
            music: spoolframe_protocol::recently_played::RecentMusicMode::Hidden,
            ..Default::default()
        };
        assert_eq!(
            clears(&Request::SetRecentlyPlayedPreferences {
                preferences: hidden
            }),
            Some(Clear::Home)
        );
        assert!(Clear::Items.clears(&CatalogKey::Home));
        assert!(!Clear::Items.clears(&CatalogKey::Libraries));
        assert!(!Clear::Home.clears(&CatalogKey::Libraries));
    }
}
