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
//!
//! What changed in Plex (`ContentChanged`, `spoolframe:catalog-changes`)
//! clears nothing: the entries it names ([`Named`]) are marked stale, so
//! the next read shows them and reads them again behind. Those a screen
//! is watching (a session with a [`CatalogChanges`] open, that read the
//! entry in the last [`SHOWN_FOR`]) are read again at once, and a
//! [`CatalogChanged`] comes for each whose answer differs. A link to such
//! a server that comes back marks all of the server's entries stale: what
//! it said while the device was away went unheard.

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
        id: spoolframe_protocol::PlaylistId,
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

/// A session's [`CatalogChanged`]s, as they come. While one is open,
/// its session is watched: what a server says changed of it is read
/// again at once.
pub struct CatalogChanges {
    scope: Scope,
    changes: Option<broadcast::Receiver<(Scope, CatalogKey)>>,
    _watching: Option<Watching>,
}

/// A scope watched, given back when its [`CatalogChanges`] goes.
struct Watching {
    cache: Weak<CatalogCache>,
    scope: Scope,
}

impl Drop for Watching {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            let mut state = cache.state.lock();
            if let Some(n) = state.watchers.get_mut(&self.scope) {
                *n -= 1;
                if *n == 0 {
                    state.watchers.remove(&self.scope);
                }
            }
        }
    }
}

impl CatalogChanges {
    pub(crate) fn of(scope: Scope, catalog: Option<&Arc<CatalogCache>>) -> Self {
        let watching = catalog.map(|cache| {
            *cache
                .state
                .lock()
                .watchers
                .entry(scope.clone())
                .or_default() += 1;
            Watching {
                cache: Arc::downgrade(cache),
                scope: scope.clone(),
            }
        });
        Self {
            scope,
            changes: catalog.map(|cache| cache.changes()),
            _watching: watching,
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
    Playlist(spoolframe_protocol::PlaylistId),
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

/// What a server said changed in Plex (`ContentChanged`): the entries
/// of its sessions it covers go stale.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) libraries: HashSet<LibraryId>,
    pub(crate) items: HashSet<MediaId>,
    pub(crate) every_item: bool,
}

impl Named {
    /// Whether `key`'s answer may have changed: a named library's pages
    /// and filter values, a meta library's when any library is named (it
    /// merges them), every library's when every item changed and no
    /// library is named (a whole server whose libraries the server has
    /// not chosen, which it cannot name), a named item's details or
    /// every item's, and Home
    /// when a library or every item changed, or recently added or people
    /// alone (an event naming nothing): an edit of items alone leaves
    /// Home's rows as they were.
    fn covers(&self, key: &CatalogKey) -> bool {
        use CatalogKey as K;
        match key {
            K::Home => !self.libraries.is_empty() || self.every_item || self.items.is_empty(),
            K::Items { library, .. } | K::FilterValues { library, .. } => {
                self.libraries.contains(library)
                    || (library.meta_kind().is_some() && !self.libraries.is_empty())
                    || (self.every_item && self.libraries.is_empty())
            }
            K::Item(id) => self.every_item || self.items.contains(id),
            K::Libraries | K::Playlists | K::Playlist { .. } => false,
        }
    }
}

/// How lately an entry was read for a screen to be taken as showing it:
/// one read before is read again only when next read.
pub(crate) const SHOWN_FOR: Duration = Duration::from_secs(5 * 60);

/// How long after a failed re-read of an entry a screen still shows it
/// is read once more: a link that dropped a moment is likely back.
pub(crate) const REREAD_RETRY_AFTER: Duration = Duration::from_secs(5);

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
        | R::SyncOfflineWatch { .. }
        // A playback's stop, with no playback.
        | R::SavePosition { .. } => Clear::Watch,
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
        // How Home's "Recently played" row shows each kind, and a show
        // taken off Next up or put back: nothing else lists it.
        R::SetServerRow { .. }
        | R::SetRecentlyPlayedPreferences { .. }
        | R::HideShowFromNextUp { .. }
        | R::UnhideShowFromNextUp { .. }
        | R::BlockShowFromNextUp { .. }
        | R::UnblockShowFromNextUp { .. } => Clear::Home,
        R::PairServer(_) | R::ShareLibraries(_) | R::LeaveServer | R::Logout => Clear::Everything,
        _ => return None,
    })
}

/// Whose entries: one session of one user signed in on one server. A
/// new session of the user (a sign-in again, a resume) starts with
/// nothing kept: what an older one read is never its answer, as the new
/// one may be locked, or see otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Scope {
    pub(crate) server: String,
    pub(crate) user: String,
    /// Which of the user's sessions: a digest of its token, not the
    /// token.
    pub(crate) session: u64,
}

type Key = (Scope, CatalogKey);

struct Entry {
    /// Shared, so a read clones the `Arc` under the lock, not the value.
    value: Arc<Value>,
    fetched: Instant,
    last_read: u64,
    /// When it was last read, for whether a screen shows it.
    read_at: Instant,
    /// A re-read of it is in flight.
    revalidating: bool,
    /// How many times the server said it changed since it was kept.
    marks: u64,
    /// Of those, how many came before its value was read: while fewer,
    /// it is stale, whatever its age. A re-read in flight when another
    /// comes lands older than the change, and leaves it stale.
    read_marks: u64,
    /// How it is read again.
    refetch: Refetch,
    /// A re-read of it failed, and was tried once more: not again until
    /// one succeeds.
    retried: bool,
}

impl Entry {
    /// The server said it changed since its value was read.
    fn marked(&self) -> bool {
        self.marks != self.read_marks
    }
}

/// Whether a screen is taken as showing `entry` of `scope` now: a
/// [`CatalogChanges`] of the scope is open and it was read within
/// [`SHOWN_FOR`].
fn shown(watchers: &HashMap<Scope, usize>, scope: &Scope, entry: &Entry, now: Instant) -> bool {
    watchers.contains_key(scope) && now.saturating_duration_since(entry.read_at) < SHOWN_FOR
}

/// The most entries one change reads again at once: those a screen most
/// likely shows, the ones read last. A reconnect or `every_item` marks
/// every entry, and reading each again at once would ask the server for
/// thousands; the rest stay marked, and are read again when next read.
const REREAD_AT_ONCE: usize = 20;

/// The most of those re-reads running at the same time.
const REREADS_RUNNING: usize = 4;

/// A read's fetch, made again for each re-read.
type Refetch = Arc<dyn Fn() -> Fetching + Send + Sync>;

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
        /// Its marks when looked up: what a re-read begun now covers.
        marks: u64,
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

/// When a read began: what had been cleared, and how many times its
/// server had said something changed.
#[derive(Debug, Clone, Copy)]
struct Begun {
    stamp: Stamp,
    marked: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    /// Each entry by its `last_read`, oldest first: what is evicted.
    by_read: BTreeMap<u64, Key>,
    tick: u64,
    /// One more for each clear, by server and then user: a read begun
    /// before it is not kept. Per user, not per [`Scope`]: every clear
    /// outside tests covers all of a user's sessions, and one count per
    /// session would grow with every sign-in for as long as the client
    /// runs.
    generations: HashMap<String, HashMap<String, u64>>,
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
    /// The [`CatalogChanges`] open for each scope.
    watchers: HashMap<Scope, usize>,
    /// One more for each time a server said something changed: a cold
    /// read begun before it is kept, but stale.
    marked: HashMap<String, u64>,
}

impl State {
    fn stamp(&self, scope: &Scope) -> Stamp {
        Stamp {
            scope: self
                .generations
                .get(&scope.server)
                .and_then(|users| users.get(&scope.user))
                .copied()
                .unwrap_or(0),
            server: self.epochs.get(&scope.server).copied().unwrap_or(0),
            all: self.all,
        }
    }

    /// How many times `server` said something changed.
    fn marked(&self, server: &str) -> u64 {
        self.marked.get(server).copied().unwrap_or(0)
    }

    /// Every read of `server` begun before now is not kept.
    fn bump_server(&mut self, server: &str) {
        *self.epochs.entry(server.to_owned()).or_default() += 1;
    }

    fn scopes_of(&self, server: &str) -> Vec<Scope> {
        self.entries
            .keys()
            .map(|(s, _)| s)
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
        self.bump_user(&scope.server, &scope.user);
    }

    /// Every read of `user` on `server` begun before now, in any of their
    /// sessions, is not kept.
    fn bump_user(&mut self, server: &str, user: &str) {
        *self
            .generations
            .entry(server.to_owned())
            .or_default()
            .entry(user.to_owned())
            .or_default() += 1;
    }

    /// `key` was read now.
    fn touch(&mut self, key: &Key) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self.entries.get_mut(key) {
            self.by_read.remove(&entry.last_read);
            entry.last_read = tick;
            entry.read_at = Instant::now();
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
    /// A permit for each re-read a change starts ([`REREADS_RUNNING`]).
    rereads: Arc<tokio::sync::Semaphore>,
}

impl CatalogCache {
    pub(crate) fn new(runtime: tokio::runtime::Handle, config: CacheConfig) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            changes: broadcast::channel(64).0,
            runtime,
            capacity: config.capacity,
            rereads: Arc::new(tokio::sync::Semaphore::new(REREADS_RUNNING)),
        })
    }

    fn changes(&self) -> broadcast::Receiver<(Scope, CatalogKey)> {
        self.changes.subscribe()
    }

    /// Forget what `clear` covers of `scope`'s reads; reads in flight are
    /// not kept. A session clears its user's every scope
    /// ([`Self::clear_user`]).
    #[cfg(test)]
    pub(crate) fn clear(&self, scope: &Scope, clear: &Clear) {
        self.state.lock().clear(scope, clear);
    }

    /// [`Self::clear`] for every session of `user` on `server`: a change
    /// one session made is the user's, whichever session reads next.
    pub(crate) fn clear_user(&self, server: &str, user: &str, clear: &Clear) {
        let mut guard = self.state.lock();
        let state = &mut *guard;
        let ours =
            |s: &Scope, key: &CatalogKey| s.server == server && s.user == user && clear.clears(key);
        let by_read = &mut state.by_read;
        state.entries.retain(|(s, key), entry| {
            let keep = !ours(s, key);
            if !keep {
                by_read.remove(&entry.last_read);
            }
            keep
        });
        // Only weak handles go: no fetch is dropped under the lock.
        state.flights.retain(|(s, key), _| !ours(s, key));
        // Those with only a read in flight too: theirs is not kept.
        state.bump_user(server, user);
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

    /// What `named` covers of `server`'s reads changed in Plex: marked
    /// stale, so the next read of each is read again behind it, and
    /// those a screen is watching ([`SHOWN_FOR`]) read again now, said
    /// when their answer differs: the [`REREAD_AT_ONCE`] read last, at
    /// most [`REREADS_RUNNING`] at a time. Each entry is marked on its own: a
    /// re-read in flight is still kept, and read again once it lands if
    /// marked meanwhile.
    pub(crate) fn content_changed(self: &Arc<Self>, server: &str, named: &Named) {
        self.mark(server, |key| named.covers(key));
    }

    /// The link to `server` came back, from a server that says what
    /// changes: whatever it said while away went unheard, so all of its
    /// reads are marked stale, as by a change of everything.
    /// A first connection, with nothing kept of the server, marks
    /// nothing.
    pub(crate) fn reconnected(self: &Arc<Self>, server: &str) {
        let kept = self
            .state
            .lock()
            .entries
            .keys()
            .any(|(s, _)| s.server == server);
        if kept {
            self.mark(server, |_| true);
        }
    }

    fn mark(self: &Arc<Self>, server: &str, covers: impl Fn(&CatalogKey) -> bool) {
        let now = Instant::now();
        let rereads = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            *state.marked.entry(server.to_owned()).or_default() += 1;
            let ours = |key: &Key| key.0.server == server && covers(&key.1);
            for (_, entry) in state.entries.iter_mut().filter(|(key, _)| ours(key)) {
                entry.marks += 1;
            }
            let shown_last: Vec<Key> = state
                .by_read
                .values()
                .rev()
                .filter(|key| ours(key))
                .filter(|key| {
                    state.entries.get(*key).is_some_and(|entry| {
                        !entry.revalidating && shown(&state.watchers, &key.0, entry, now)
                    })
                })
                .take(REREAD_AT_ONCE)
                .cloned()
                .collect();
            let mut due = Vec::new();
            for key in shown_last {
                if let Some(entry) = state.entries.get_mut(&key) {
                    entry.revalidating = true;
                    due.push((key, entry.marks, entry.refetch.clone()));
                }
            }
            due.into_iter()
                .map(|(key, marks, refetch)| {
                    let stamp = state.stamp(&key.0);
                    (key, stamp, marks, refetch)
                })
                .collect::<Vec<_>>()
        };
        let span = tracing::Span::current();
        for (key, stamp, marks, refetch) in rereads {
            self.reread(key, stamp, marks, &refetch, &span);
        }
    }

    /// [`Self::revalidate`] as a change asks for it: one of at most
    /// [`REREADS_RUNNING`] at a time, a read again after another change
    /// included.
    fn reread(
        self: &Arc<Self>,
        key: Key,
        stamp: Stamp,
        marks: u64,
        refetch: &Refetch,
        span: &tracing::Span,
    ) {
        let (permits, fetching) = (self.rereads.clone(), refetch());
        let fetching = async move {
            // Never closed: a permit always comes.
            let _running = permits.acquire_owned().await;
            fetching.await
        }
        .boxed();
        self.revalidate(key, stamp, marks, fetching, span);
    }

    #[cfg(test)]
    fn marked(&self, scope: &Scope, key: &CatalogKey) -> bool {
        self.state
            .lock()
            .entries
            .get(&(scope.clone(), key.clone()))
            .is_some_and(Entry::marked)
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
    pub(crate) fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    #[cfg(test)]
    fn flights(&self) -> usize {
        self.state.lock().flights.len()
    }

    /// Start `fetching` as the flight of `key`, which later callers join;
    /// it keeps its value itself, whichever caller polls it to the end.
    fn fly(
        self: &Arc<Self>,
        state: &mut State,
        key: &Key,
        begun: Begun,
        fetching: Fetching,
        refetch: Refetch,
    ) -> Shared<Fetching> {
        state.last_flight += 1;
        let id = state.last_flight;
        let landing = Landing {
            cache: Arc::downgrade(self),
            key: key.clone(),
            id,
        };
        let flying = async move {
            let fetched = fetching.await;
            if let (Ok(value), Some(cache)) = (&fetched, landing.cache.upgrade()) {
                cache.keep(landing.key.clone(), begun, value.clone(), refetch);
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
                    stamp: begun.stamp,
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
    ///
    /// One fetch for both: what a session reads goes through
    /// [`Self::read_as`], with its own token for its miss.
    #[cfg(test)]
    pub(crate) async fn read<F, Fut>(
        self: &Arc<Self>,
        scope: &Scope,
        read: CatalogKey,
        fetch: F,
    ) -> Result<Value, SdkError>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, SdkError>> + Send + 'static,
    {
        let fetch = Arc::new(fetch);
        let again = fetch.clone();
        self.read_as(scope, read, move || fetch(), move || again())
            .await
    }

    /// [`Self::read`], fetching with `now` what this caller reads now (a
    /// miss, its own or begun by it), and with `again` what is read
    /// again behind a kept value, with no caller: a fetch with the
    /// caller's own authority, and one with whatever is kept's.
    pub(crate) async fn read_as<N, NFut, A, AFut>(
        self: &Arc<Self>,
        scope: &Scope,
        read: CatalogKey,
        now: N,
        again: A,
    ) -> Result<Value, SdkError>
    where
        N: Fn() -> NFut + Send + Sync + 'static,
        NFut: Future<Output = Result<Value, SdkError>> + Send + 'static,
        A: Fn() -> AFut + Send + Sync + 'static,
        AFut: Future<Output = Result<Value, SdkError>> + Send + 'static,
    {
        let fetch_now = move || now().map(|f| f.map(Arc::new)).boxed();
        // Kept with the entry, so a server's word that it changed can
        // read it again with no caller.
        let refetch: Refetch = Arc::new(move || again().map(|f| f.map(Arc::new)).boxed());
        let key = (scope.clone(), read);
        let span = tracing::Span::current();
        let mut may_read_again = true;
        loop {
            let now = Instant::now();
            let (lookup, begun) = {
                let mut state = self.state.lock();
                state.touch(&key);
                let stamp = state.stamp(scope);
                let begun = Begun {
                    stamp,
                    marked: state.marked(&scope.server),
                };
                let lookup = match state.entries.get_mut(&key) {
                    Some(entry) => {
                        let stale = entry.marked()
                            || now.duration_since(entry.fetched) >= entry.value.freshness();
                        let revalidate = stale && !entry.revalidating;
                        entry.revalidating |= revalidate;
                        Lookup::Kept {
                            value: entry.value.clone(),
                            revalidate,
                            marks: entry.marks,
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
                                flying: self.fly(
                                    &mut state,
                                    &key,
                                    begun,
                                    fetch_now(),
                                    refetch.clone(),
                                ),
                                role: "leader",
                            },
                        }
                    }
                };
                (lookup, begun)
            };
            let stamp = begun.stamp;
            let fetched = match lookup {
                Lookup::Kept {
                    value,
                    revalidate,
                    marks,
                } => {
                    span.record("cache", if revalidate { "stale" } else { "fresh" });
                    if revalidate {
                        self.revalidate(key, stamp, marks, refetch(), &span);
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
                    let fetched = fetch_now().await;
                    if let Ok(value) = &fetched {
                        self.keep(key.clone(), begun, value.clone(), refetch.clone());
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

    /// Read `key` again behind its kept value, with `fetching`; begun
    /// when the entry had `marks`.
    fn revalidate(
        self: &Arc<Self>,
        key: Key,
        stamp: Stamp,
        marks: u64,
        fetching: Fetching,
        read: &tracing::Span,
    ) {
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
                cache.revalidated(key, stamp, marks, fetched);
            }
            .instrument(revalidating),
        );
    }

    /// Keep a value read now, unless its scope was cleared since the read
    /// began; stale, if its server said something changed since. A
    /// screen watching its scope then reads it again at once, as a change
    /// after it was kept would: the caller may hold the answer from
    /// before the change, and no other word of it comes.
    fn keep(self: &Arc<Self>, key: Key, begun: Begun, value: Arc<Value>, refetch: Refetch) {
        let mut state = self.state.lock();
        if state.stamp(&key.0) != begun.stamp {
            return;
        }
        // Whether the change covers it is not known here: stale all the
        // same, so the next read reads it again.
        let marks = u64::from(state.marked(&key.0.server) != begun.marked);
        let watched = state.watchers.contains_key(&key.0);
        let now = Instant::now();
        let entry = Entry {
            value,
            fetched: now,
            last_read: 0,
            read_at: now,
            revalidating: false,
            marks,
            read_marks: 0,
            refetch,
            retried: false,
        };
        state.insert(key.clone(), entry, self.capacity);
        if marks == 0 || !watched {
            return;
        }
        let Some(entry) = state.entries.get_mut(&key) else {
            return;
        };
        entry.revalidating = true;
        let refetch = entry.refetch.clone();
        let stamp = state.stamp(&key.0);
        drop(state);
        self.reread(key, stamp, marks, &refetch, &tracing::Span::current());
    }

    /// A re-read begun at `marks` is in: kept, and said when it differs.
    /// Marked again meanwhile, it may be older than the change: a screen
    /// still showing it reads it again.
    fn revalidated(
        self: &Arc<Self>,
        key: Key,
        stamp: Stamp,
        marks: u64,
        fetched: Result<Arc<Value>, SdkError>,
    ) {
        let now = Instant::now();
        let (changed, again, retry) = {
            let mut guard = self.state.lock();
            let state = &mut *guard;
            let current = state.stamp(&key.0) == stamp;
            let Some(entry) = state.entries.get_mut(&key) else {
                return;
            };
            // Done either way: an entry a clear left kept must be read
            // again when next stale, not served stale until evicted.
            entry.revalidating = false;
            if !current {
                // Read before a clear: neither kept nor said. A screen
                // still showing the entry, marked, would hear of the
                // change no other way: it is read again, under a stamp
                // of now.
                let again = entry.marked() && shown(&state.watchers, &key.0, entry, now);
                entry.revalidating = again;
                if !again {
                    return;
                }
                let refetch = entry.refetch.clone();
                let marks = entry.marks;
                let stamp = state.stamp(&key.0);
                drop(guard);
                self.reread(key, stamp, marks, &refetch, &tracing::Span::current());
                return;
            }
            match fetched {
                Ok(value) => {
                    let changed = *entry.value != *value;
                    entry.value = value;
                    entry.fetched = now;
                    entry.read_marks = marks;
                    let again = entry.marked() && shown(&state.watchers, &key.0, entry, now);
                    entry.revalidating = again;
                    entry.retried = false;
                    (
                        changed,
                        again.then(|| (entry.marks, entry.refetch.clone())),
                        None,
                    )
                }
                // Gone, or no longer theirs: the server's word, not a
                // failure to ask it. Kept no more, and a screen showing
                // it told, so that it reads it again and is told so.
                Err(SdkError::NotFound(_)) => {
                    let last_read = entry.last_read;
                    state.entries.remove(&key);
                    state.by_read.remove(&last_read);
                    (true, None, None)
                }
                Err(error) => {
                    // The kept value stays; the next read tries again. A
                    // screen still showing it has it read once more, a
                    // while later: no other word of the change comes.
                    tracing::debug!(%error, read = ?key.1, "a catalog re-read failed");
                    let retry = !entry.retried
                        && entry.marked()
                        && shown(&state.watchers, &key.0, entry, now);
                    entry.retried = retry;
                    entry.revalidating = retry;
                    (
                        false,
                        None,
                        retry.then(|| (entry.marks, entry.refetch.clone())),
                    )
                }
            }
        };
        tracing::Span::current().record("changed", changed);
        if changed {
            // Nobody listening is fine: nothing shows it.
            let _ = self.changes.send(key.clone());
        }
        // At most one of them: a re-read that failed is not read again.
        if let Some((marks, refetch)) = again {
            self.reread(key, stamp, marks, &refetch, &tracing::Span::current());
        } else if let Some((marks, refetch)) = retry {
            self.retry(key, stamp, marks, refetch);
        }
    }

    /// Read `key` again after [`REREAD_RETRY_AFTER`], under the same
    /// permits as any re-read, if a screen still shows it then.
    fn retry(self: &Arc<Self>, key: Key, stamp: Stamp, marks: u64, refetch: Refetch) {
        let cache = Arc::downgrade(self);
        let span = tracing::Span::current();
        self.runtime.spawn(async move {
            tokio::time::sleep(REREAD_RETRY_AFTER).await;
            let Some(cache) = cache.upgrade() else {
                return;
            };
            let shown_now = {
                let mut state = cache.state.lock();
                let state = &mut *state;
                let Some(entry) = state.entries.get_mut(&key) else {
                    return;
                };
                let shown_now = shown(&state.watchers, &key.0, entry, Instant::now());
                entry.revalidating = shown_now;
                shown_now
            };
            if shown_now {
                cache.reread(key, stamp, marks, &refetch, &span);
            }
        });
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
            session: 0,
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
        /// How long each answer takes to arrive, read when asked.
        delay: Mutex<Duration>,
        /// Answers that what was asked for is not found.
        gone: std::sync::atomic::AtomicBool,
        /// How many reads from now on fail as unreachable.
        failing: AtomicUsize,
    }

    impl Server {
        fn fetch(self: &Arc<Self>) -> impl Future<Output = Result<Value, SdkError>> + Send + use<> {
            let server = self.clone();
            async move {
                server.reads.fetch_add(1, SeqCst);
                if server.gone.load(SeqCst) {
                    return Err(SdkError::NotFound("item".into()));
                }
                if server
                    .failing
                    .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return Err(SdkError::Unreachable("srv".into()));
                }
                let answer = libraries(&server.title.lock());
                let delay = *server.delay.lock();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                Ok(answer)
            }
        }
    }

    async fn read(cache: &Arc<CatalogCache>, server: &Arc<Server>, who: &str) -> Value {
        cache
            .read(&scope(who), CatalogKey::Libraries, {
                let server = server.clone();
                move || server.fetch()
            })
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

    /// The final review of 0.21.2: a user signed in again and again, each
    /// session a scope of its own that read and was then cleared, leaves
    /// one count of clears for the user, not one for every session made.
    #[tokio::test(start_paused = true)]
    async fn a_user_s_sessions_one_after_another_keep_one_count_of_clears() {
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Server::default());
        for session in 0..5 {
            let scope = Scope {
                session,
                ..scope("alice")
            };
            cache
                .read(&scope, CatalogKey::Libraries, {
                    let server = server.clone();
                    move || server.fetch()
                })
                .await
                .unwrap();
            cache.clear_user("srv", "alice", &Clear::Everything);
        }
        let counts: usize = cache
            .state
            .lock()
            .generations
            .values()
            .map(HashMap::len)
            .sum();
        assert_eq!(counts, 1);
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
        fn fetch(self: &Arc<Self>) -> impl Future<Output = Result<Value, SdkError>> + Send + use<> {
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
        async move {
            let fetching = server.clone();
            cache
                .read(&scope("alice"), key, move || fetching.fetch())
                .await
        }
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

    /// A watched entry's re-read lands after a clear that left the entry
    /// kept (a watch change keeps an item it does not name): not kept,
    /// but read again at once, so its screen still hears of the change.
    #[tokio::test(start_paused = true)]
    async fn a_watched_re_read_across_a_clear_that_kept_its_entry_is_read_again() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        read_of(&cache, &server, "alice", key.clone()).await;
        *server.delay.lock() = Duration::from_secs(2);
        *server.title.lock() = "new".into();
        cache.content_changed("srv", &named(&[], &[a]));
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.watch_changed("srv", &[]);
        assert_eq!(cache.len(), 1, "the item stays kept");
        let changed = tokio::time::timeout(Duration::from_secs(10), watching.recv()).await;
        assert_eq!(changed.unwrap(), Some(CatalogChanged { key: key.clone() }));
        assert!(!cache.marked(&scope("alice"), &key));
        assert_eq!(kept_value(&cache, "alice", &key), Some(libraries("new")));
        assert_eq!(server.reads.load(SeqCst), 3);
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
                id: spoolframe_protocol::PlaylistId::from(i.to_string()),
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

    /// `key` read for `who` from `server`, whose answer the test sets.
    async fn read_of(
        cache: &Arc<CatalogCache>,
        server: &Arc<Server>,
        who: &str,
        key: CatalogKey,
    ) -> Value {
        let server = server.clone();
        cache
            .read(&scope(who), key, move || server.fetch())
            .await
            .unwrap()
    }

    fn named(libraries: &[&str], items: &[MediaId]) -> Named {
        Named {
            libraries: libraries.iter().map(|l| l.parse().unwrap()).collect(),
            items: items.iter().cloned().collect(),
            every_item: false,
        }
    }

    fn page_of(library: &str) -> CatalogKey {
        CatalogKey::Items {
            library: library.parse().unwrap(),
            offset: 0,
            limit: 50,
            order: String::new(),
        }
    }

    /// RFC-007: a change in Plex marks only what it names stale (and
    /// Home, and the meta libraries that take a named one in); nothing
    /// is forgotten.
    #[tokio::test(start_paused = true)]
    async fn a_content_change_marks_only_the_named_entries_stale() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let (a, b) = (id(MediaKind::Movie, "a"), id(MediaKind::Movie, "b"));
        let keys = [
            CatalogKey::Item(a.clone()),
            CatalogKey::Item(b),
            page_of("plex:1"),
            page_of("plex:3"),
            page_of("meta:movies"),
            CatalogKey::Libraries,
            CatalogKey::Home,
        ];
        for key in &keys {
            keep(&cache, "alice", key.clone(), libraries("kept")).await;
        }
        cache.content_changed("srv", &named(&["plex:1"], &[a]));
        let marked: Vec<bool> = keys
            .iter()
            .map(|key| cache.marked(&scope("alice"), key))
            .collect();
        assert_eq!(marked, [true, false, true, false, true, false, true]);
        assert_eq!(cache.len(), keys.len(), "nothing is forgotten");
        cache.content_changed("other", &named(&["plex:3"], &[]));
        assert!(
            !cache.marked(&scope("alice"), &page_of("plex:3")),
            "another server's"
        );
    }

    /// What a watched session read lately is read again at once, and
    /// said changed only when its answer differs.
    #[tokio::test(start_paused = true)]
    async fn a_watched_entry_is_read_again_and_said_only_when_it_differs() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        read_of(&cache, &server, "alice", key.clone()).await;
        read_of(&cache, &server, "alice", page_of("plex:3")).await;
        cache.content_changed("srv", &named(&[], std::slice::from_ref(&a)));
        until(|| server.reads.load(SeqCst) == 3).await;
        let quiet = tokio::time::timeout(Duration::from_secs(1), watching.recv()).await;
        assert!(quiet.is_err(), "the same answer is no change: {quiet:?}");
        *server.title.lock() = "new".into();
        cache.content_changed("srv", &named(&[], &[a]));
        assert_eq!(
            watching.recv().await,
            Some(CatalogChanged { key: key.clone() })
        );
        assert_eq!(server.reads.load(SeqCst), 4, "the page was not named");
        assert_eq!(
            read_of(&cache, &server, "alice", key).await,
            libraries("new")
        );
        assert_eq!(server.reads.load(SeqCst), 4, "fresh again");
    }

    /// A watched entry's re-read that fails is tried once more a while
    /// later, while a screen still shows it; a second failure is left to
    /// the next read.
    #[tokio::test(start_paused = true)]
    async fn a_failed_re_read_of_a_watched_entry_is_tried_once_more() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        read_of(&cache, &server, "alice", key.clone()).await;
        *server.title.lock() = "new".into();
        server.failing.store(1, SeqCst);
        cache.content_changed("srv", &named(&[], std::slice::from_ref(&a)));
        until(|| server.reads.load(SeqCst) == 2).await;
        let changed = tokio::time::timeout(REREAD_RETRY_AFTER * 2, watching.recv()).await;
        assert_eq!(changed.unwrap(), Some(CatalogChanged { key }));
        assert_eq!(server.reads.load(SeqCst), 3);
        server.failing.store(2, SeqCst);
        *server.title.lock() = "newer".into();
        cache.content_changed("srv", &named(&[], &[a]));
        let quiet = tokio::time::timeout(REREAD_RETRY_AFTER * 4, watching.recv()).await;
        assert!(quiet.is_err(), "{quiet:?}");
        assert_eq!(server.reads.load(SeqCst), 5, "tried once more, not again");
    }

    /// Two changes a second apart, the first's re-read still in flight
    /// when the second comes: that re-read is kept and said, and read
    /// again, being older than the second change; the entry the second
    /// names is read and said too. Both end fresh, at the last answer.
    #[tokio::test(start_paused = true)]
    async fn a_change_during_a_re_read_leaves_both_entries_fresh_and_said() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        let (a, b) = (id(MediaKind::Movie, "a"), id(MediaKind::Movie, "b"));
        let (key_a, key_b) = (CatalogKey::Item(a.clone()), CatalogKey::Item(b.clone()));
        read_of(&cache, &server, "alice", key_a.clone()).await;
        read_of(&cache, &server, "alice", key_b.clone()).await;
        *server.delay.lock() = Duration::from_secs(2);
        *server.title.lock() = "first".into();
        cache.content_changed("srv", &named(&[], std::slice::from_ref(&a)));
        tokio::time::sleep(Duration::from_secs(1)).await;
        *server.title.lock() = "second".into();
        cache.content_changed("srv", &named(&[], &[a, b]));
        let mut said = HashSet::new();
        while said.len() < 2 {
            let change = tokio::time::timeout(Duration::from_secs(10), watching.recv())
                .await
                .unwrap_or_else(|_| panic!("only {said:?} said"));
            said.insert(change.unwrap().key);
        }
        assert_eq!(said, HashSet::from([key_a.clone(), key_b.clone()]));
        // A's second re-read, two seconds long.
        tokio::time::sleep(Duration::from_secs(5)).await;
        for key in [&key_a, &key_b] {
            assert!(!cache.marked(&scope("alice"), key), "{key:?} is stale");
            assert_eq!(
                kept_value(&cache, "alice", key),
                Some(libraries("second")),
                "{key:?}"
            );
        }
    }

    /// A watched entry the server says is gone on its re-read is kept no
    /// more, and its screen told: it reads it again, and is refused.
    #[tokio::test(start_paused = true)]
    async fn a_re_read_that_finds_the_entry_gone_forgets_it_and_says_so() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        read_of(&cache, &server, "alice", key.clone()).await;
        server.gone.store(true, SeqCst);
        cache.content_changed("srv", &named(&[], &[a]));
        let said = tokio::time::timeout(Duration::from_secs(5), watching.recv()).await;
        assert_eq!(
            said.ok().flatten(),
            Some(CatalogChanged { key: key.clone() })
        );
        assert_eq!(kept_value(&cache, "alice", &key), None);
    }

    /// A screen's first read of an entry, in flight when a change named
    /// it: the answer it gets may be from before the change, so it is
    /// read again at once and the screen told of the new answer.
    #[tokio::test(start_paused = true)]
    async fn a_watched_first_read_that_lands_after_a_change_is_read_again() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let mut watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Server::default());
        *server.delay.lock() = Duration::from_secs(2);
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        let reading = tokio::spawn({
            let (cache, server, key) = (cache.clone(), server.clone(), key.clone());
            async move { read_of(&cache, &server, "alice", key).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        *server.title.lock() = "new".into();
        cache.content_changed("srv", &named(&[], &[a]));
        assert_eq!(
            reading.await.unwrap(),
            libraries(""),
            "read before the change"
        );
        let said = tokio::time::timeout(Duration::from_secs(10), watching.recv()).await;
        assert_eq!(
            said.ok().flatten(),
            Some(CatalogChanged { key: key.clone() })
        );
        assert_eq!(kept_value(&cache, "alice", &key), Some(libraries("new")));
    }

    /// A second change while the first one's re-reads are running and
    /// queued: an entry read again after it waits its turn, so no more
    /// than four run at once.
    #[tokio::test(start_paused = true)]
    async fn a_read_again_after_a_second_change_waits_its_turn() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let _watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Gated::default());
        let films: Vec<MediaId> = (0..8)
            .map(|n| id(MediaKind::Movie, &n.to_string()))
            .collect();
        server.gate.add_permits(films.len());
        for film in &films {
            gated_read(&cache, &server, CatalogKey::Item(film.clone()))
                .await
                .unwrap();
        }
        let reads = || server.reads.load(SeqCst);
        cache.content_changed("srv", &named(&[], &films));
        until(|| reads() == 8 + REREADS_RUNNING).await;
        cache.content_changed("srv", &named(&[], &films));
        server.let_one();
        // The one let go is read again after the second change; a queued
        // one takes its turn first.
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(reads(), 8 + REREADS_RUNNING + 1, "more than four at once");
    }

    /// After a reconnect, of a hundred entries a screen watches only the
    /// twenty read last are read again at once, four at a time; the rest
    /// are read again when next read.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_reads_again_only_the_entries_read_last_a_few_at_a_time() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let _watching = CatalogChanges::of(scope("alice"), Some(&cache));
        let server = Arc::new(Gated::default());
        let key = |n: usize| CatalogKey::Item(id(MediaKind::Movie, &n.to_string()));
        server.gate.add_permits(100);
        for n in 0..100 {
            gated_read(&cache, &server, key(n)).await.unwrap();
        }
        let reads = || server.reads.load(SeqCst);
        cache.reconnected("srv");
        until(|| reads() == 100 + REREADS_RUNNING).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(reads(), 100 + REREADS_RUNNING, "four at a time");
        server.open();
        until(|| reads() == 100 + REREAD_AT_ONCE).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(reads(), 100 + REREAD_AT_ONCE, "only the twenty read last");
        assert!(!cache.marked(&scope("alice"), &key(99)), "read again");
        assert!(
            cache.marked(&scope("alice"), &key(0)),
            "left for its next read"
        );
        gated_read(&cache, &server, key(0)).await.unwrap();
        until(|| !cache.marked(&scope("alice"), &key(0))).await;
        assert_eq!(reads(), 100 + REREAD_AT_ONCE + 1);
    }

    /// A whole server's change naming no library (its libraries not
    /// chosen) covers every library's pages and filter values; one that
    /// names some covers those.
    #[test]
    fn a_whole_server_change_naming_no_library_covers_every_library_s_pages() {
        let every = Named {
            every_item: true,
            ..Named::default()
        };
        assert!(every.covers(&page_of("plex:1")));
        assert!(every.covers(&values_of("plex:1", None)));
        let some = Named {
            every_item: true,
            ..named(&["plex:2"], &[])
        };
        assert!(!some.covers(&page_of("plex:1")), "plex:2 alone was named");
    }

    /// Home shows no single item's details: a change naming items alone
    /// leaves it, and one naming a library, every item, or nothing (only
    /// recently added or people) covers it.
    #[test]
    fn home_is_covered_by_libraries_every_item_or_lists_not_by_items_alone() {
        let film: MediaId = "plex:movie:1".parse().unwrap();
        let home = CatalogKey::Home;
        assert!(!named(&[], std::slice::from_ref(&film)).covers(&home));
        assert!(named(&["plex:1"], &[film]).covers(&home));
        let every_item = Named {
            every_item: true,
            ..Named::default()
        };
        assert!(every_item.covers(&home));
        assert!(Named::default().covers(&home), "recently added alone");
    }

    /// With no screen watching, a named entry is read again only when it
    /// is next read: shown stale, read behind.
    #[tokio::test(start_paused = true)]
    async fn an_unwatched_entry_is_read_again_only_when_next_read() {
        use spoolframe_types::MediaKind;
        let cache = CatalogCache::new(tokio::runtime::Handle::current(), CacheConfig::default());
        let server = Arc::new(Server::default());
        let a = id(MediaKind::Movie, "a");
        let key = CatalogKey::Item(a.clone());
        read_of(&cache, &server, "alice", key.clone()).await;
        let watching = CatalogChanges::of(scope("alice"), Some(&cache));
        drop(watching);
        *server.title.lock() = "new".into();
        cache.content_changed("srv", &named(&[], &[a]));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(server.reads.load(SeqCst), 1);
        assert_eq!(
            read_of(&cache, &server, "alice", key.clone()).await,
            libraries("")
        );
        until(|| server.reads.load(SeqCst) == 2).await;
        until(|| !cache.marked(&scope("alice"), &key)).await;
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
        // A show taken off Next up, or put back: Home alone.
        let show: MediaId = "plex:show:3".parse().unwrap();
        for request in [
            Request::HideShowFromNextUp { show: show.clone() },
            Request::UnhideShowFromNextUp { show: show.clone() },
            Request::BlockShowFromNextUp { show: show.clone() },
            Request::UnblockShowFromNextUp { show },
        ] {
            assert_eq!(clears(&request), Some(Clear::Home), "{request:?}");
        }
        assert_eq!(clears(&Request::ShowsBlockedFromNextUp), None);
        assert!(Clear::Items.clears(&CatalogKey::Home));
        assert!(!Clear::Items.clears(&CatalogKey::Libraries));
        assert!(!Clear::Home.clears(&CatalogKey::Libraries));
    }
}
