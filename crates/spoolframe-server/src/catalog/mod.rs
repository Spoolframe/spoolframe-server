//! The catalog the server serves from, as it is now (P3-10): none until
//! the server is set up, and replaced whole when its Plex servers or
//! libraries change (P3-11), without a restart. Everything that reads the
//! catalog holds this, so a change reaches the client protocol, the
//! artwork cache, watch state and the admin API at once.

pub mod composite;
pub mod ids;
pub mod lookups;
pub mod meta;
pub mod replies;
pub mod scope;

use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use spoolframe_catalog::{
    Browsing, Catalog, CatalogError, Facts, Found, Image, ItemFile, ItemPage, ItemQuery,
    ItemWithChildren, Page, PreviewFrames, Reach, SearchQuery,
};
use spoolframe_plex::{KeptItems, PlexCatalog};
use spoolframe_types::{
    ArtworkId, Item, ItemFilterValues, Library, LibraryId, MediaId, MediaKind, Namespace, PersonId,
};

pub use composite::{Composite, PlexSource, Served, Synced};
pub use replies::{Invalidated, Replies};

use futures_util::StreamExt as _;
use replies::{Call, Reply};
use spoolframe_catalog::ITEMS_KEPT_AT_ONCE;
use tracing::Instrument as _;

/// The libraries now, if there are any. Every call without them is
/// [`CatalogError::NotSetUp`].
///
/// A view of it may be narrowed to the sources a person may see (P9-12,
/// [`LiveCatalog::scoped`]): it serves a composite without the others,
/// made once per set of hidden sources and kept until the catalog is
/// replaced, and its replies are kept apart from every other scope's.
/// Every view shares the one catalog now: a replace reaches them all.
pub struct LiveCatalog {
    shared: Arc<Shared>,
    /// The sources this view does not serve; `None` serves every one, on
    /// the path every catalog took before scopes. Never empty.
    hidden: Option<Arc<BTreeSet<LibraryId>>>,
}

struct Shared {
    now: RwLock<Option<Arc<Composite>>>,
    /// The paired servers' cache (P8-02), given to each composite served.
    peers: OnceLock<Arc<dyn Catalog>>,
    /// Bumped at each [`LiveCatalog::replace`]: libraries may have gone
    /// (B-10).
    replaced: tokio::sync::watch::Sender<u64>,
    /// Shown each composite before it is served.
    hook: OnceLock<Hook>,
    /// Replies kept for a short while; forgotten at each replace.
    replies: Replies,
    /// The limit of each Plex server's items read lately
    /// ([`spoolframe_plex::KeptItems`]): set on each composite served.
    items_limit: AtomicU64,
    /// The composite now without each set of hidden sources asked for so
    /// far; cleared as `now` changes. Locked before `now` wherever both
    /// are, so a scope is never made of a composite already replaced.
    scoped: Mutex<HashMap<Arc<BTreeSet<LibraryId>>, Arc<Composite>>>,
}

type Hook = Box<dyn Fn(&Composite) + Send + Sync>;

impl std::fmt::Debug for LiveCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveCatalog")
            .field("now", &self.shared.now)
            .field("hidden", &self.hidden)
            .field("replies", &self.shared.replies)
            .finish_non_exhaustive()
    }
}

impl Default for LiveCatalog {
    fn default() -> Self {
        Self::new(None)
    }
}

impl LiveCatalog {
    pub fn new(now: Option<Arc<Composite>>) -> Self {
        let items_limit = crate::config::CatalogConfig::DEFAULT_ITEMS_MEMORY_MB << 20;
        if let Some(now) = &now {
            items_of(now, |items| items.set_limit(items_limit));
        }
        Self {
            shared: Arc::new(Shared {
                now: RwLock::new(now),
                peers: OnceLock::new(),
                replaced: tokio::sync::watch::Sender::new(0),
                hook: OnceLock::new(),
                replies: Replies::new(crate::config::CatalogConfig::DEFAULT_MEMORY_MB << 20),
                items_limit: AtomicU64::new(items_limit),
                scoped: Mutex::default(),
            }),
            hidden: None,
        }
    }

    /// Change the limit of each Plex server's items read lately, now and
    /// for each composite that replaces this one.
    pub fn set_items_limit(&self, bytes: u64) {
        self.shared.items_limit.store(bytes, Ordering::Relaxed);
        if let Some(now) = self.composite() {
            items_of(&now, |items| items.set_limit(bytes));
        }
    }

    /// A view of this catalog without the sources in `hidden` (P9-12):
    /// what a person who may not see them is served. With none hidden, the
    /// whole catalog, as it is served to everyone else.
    pub fn scoped(&self, hidden: BTreeSet<LibraryId>) -> Self {
        Self {
            shared: self.shared.clone(),
            hidden: (!hidden.is_empty()).then(|| Arc::new(hidden)),
        }
    }

    /// The sources this view does not serve; empty for the whole catalog.
    pub fn hidden(&self) -> &BTreeSet<LibraryId> {
        static NONE: BTreeSet<LibraryId> = BTreeSet::new();
        self.hidden.as_deref().unwrap_or(&NONE)
    }

    /// How many narrowed views are kept now: one per set of hidden sources
    /// asked for since the catalog was last replaced.
    pub fn scopes(&self) -> usize {
        self.shared.scoped.lock().len()
    }

    /// The replies kept: their memory, their limit, their counts.
    pub fn replies(&self) -> &Replies {
        &self.shared.replies
    }

    /// Show `hook` the composite now, and each one that replaces it before
    /// it is served: how the metrics see every Plex request as it ends.
    /// Only the first hook is kept.
    pub fn on_replace(&self, hook: impl Fn(&Composite) + Send + Sync + 'static) {
        if self.shared.hook.set(Box::new(hook)).is_err() {
            return;
        }
        // After the hook is in place: a composite replacing this one now
        // is shown it by `replace`, and at worst twice.
        if let (Some(now), Some(hook)) = (self.composite(), self.shared.hook.get()) {
            hook(&now);
        }
    }

    /// Changes each time the catalog is replaced: a library or Plex
    /// server was added, removed or changed, so an open playback's item
    /// may no longer be served.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.shared.replaced.subscribe()
    }

    /// The Plex servers and libraries now, every one of them, whichever
    /// view this is: for the admin, the watch sync and the metrics. A call
    /// in progress keeps the ones it began with.
    pub fn composite(&self) -> Option<Arc<Composite>> {
        self.shared.now.read().clone()
    }

    /// The first Plex server's catalog now: the one PX-04's watch sync and
    /// the wizard's Plex step are about.
    pub fn plex(&self) -> Option<Arc<PlexCatalog>> {
        self.composite().map(|c| c.first().catalog.clone())
    }

    /// Serve `fed:` ids from `peers`, the paired servers' cache (P8-02),
    /// in the composite now and each one that replaces it. Only the first
    /// is kept.
    pub fn set_peers(&self, peers: Arc<dyn Catalog>) {
        if self.shared.peers.set(peers).is_err() {
            return;
        }
        let now = self.composite();
        let mut scoped = self.shared.scoped.lock();
        let mut held = self.shared.now.write();
        // Unless it was replaced meanwhile, by one that has them already.
        if let Some(now) = now
            && held.as_ref().is_some_and(|h| Arc::ptr_eq(h, &now))
        {
            *held = Some(self.with_peers(now));
            scoped.clear();
        }
    }

    /// `composite` with the paired servers' cache, if there is one.
    fn with_peers(&self, composite: Arc<Composite>) -> Arc<Composite> {
        match self.shared.peers.get() {
            Some(peers) if !composite.has_peers() => {
                Arc::new(Arc::unwrap_or_clone(composite).with_peers(peers.clone()))
            }
            _ => composite,
        }
    }

    /// Serve from `now` from now on; `None` is not set up.
    pub fn replace(&self, now: Option<Arc<Composite>>) {
        let now = now.map(|c| self.with_peers(c));
        if let (Some(now), Some(hook)) = (&now, self.shared.hook.get()) {
            hook(now);
        }
        if let Some(now) = &now {
            let limit = self.shared.items_limit.load(Ordering::Relaxed);
            items_of(now, |items| items.set_limit(limit));
        }
        let was = {
            let mut scoped = self.shared.scoped.lock();
            let was = std::mem::replace(&mut *self.shared.now.write(), now.clone());
            scoped.clear();
            was
        };
        self.shared.replies.forget();
        // The items read lately go with the replies: a Plex server's,
        // whether the new catalog has a new one of it or the same.
        for composite in was.iter().chain(&now) {
            items_of(composite, KeptItems::forget);
        }
        self.shared.replaced.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The sources this view hides: its own, else those of the request
    /// it serves ([`scope`]).
    /// Work that lost whose it is ([`scope::carry`]) hides every
    /// configured source, so a reply kept for it is never the whole
    /// catalog's, and is served none ([`Self::current`]).
    fn view(&self) -> Option<Arc<BTreeSet<LibraryId>>> {
        if self.hidden.is_none() && scope::serves_nothing() {
            let every = self
                .composite()
                .and_then(|c| {
                    c.configured()
                        .map(|l| l.iter().map(|s| s.library.id.clone()).collect())
                })
                .unwrap_or_default();
            return Some(Arc::new(every));
        }
        self.hidden.clone().or_else(scope::hidden_now)
    }

    /// The composite this view serves now: the whole one, or the one
    /// without its hidden sources, made once per catalog. Nothing, to
    /// work that lost whose it is.
    fn current(&self) -> Result<Arc<Composite>, CatalogError> {
        if self.hidden.is_none() && scope::serves_nothing() {
            return Err(CatalogError::NotSetUp);
        }
        let Some(hidden) = &self.view() else {
            return self.composite().ok_or(CatalogError::NotSetUp);
        };
        let mut scoped = self.shared.scoped.lock();
        if let Some(made) = scoped.get(hidden) {
            return Ok(made.clone());
        }
        let now = self.composite().ok_or(CatalogError::NotSetUp)?;
        let made = Arc::new(now.without(hidden));
        scoped.insert(hidden.clone(), made.clone());
        Ok(made)
    }
}

/// Replies are kept for Plex's answers only ([`Replies::read`] declines a
/// paired server's `fed:` call).
#[async_trait]
impl Catalog for LiveCatalog {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::Libraries,
                |r| match r {
                    Reply::Libraries(l) => Some(l),
                    _ => None,
                },
                Reply::Libraries,
                || {
                    let current = self.current();
                    async move { current?.libraries().await }
                },
            )
            .await
    }

    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::Items(library.to_string(), page.offset, page.limit),
                |r| match r {
                    Reply::Page(p) => Some(p),
                    _ => None,
                },
                Reply::Page,
                || {
                    let (current, library) = (self.current(), library.clone());
                    async move { current?.items(&library, page).await }
                },
            )
            .await
    }

    /// Sorted and filtered listings are not kept: a walk by watch state
    /// keeps its own, and each is as live as Plex.
    /// Not kept: a paired server's sync walks a library at its own pace.
    async fn items_with_facts(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(ItemPage, Vec<Facts>), CatalogError> {
        self.current()?.items_with_facts(library, page).await
    }

    async fn details(&self, id: &MediaId) -> Result<(Vec<String>, Facts), CatalogError> {
        self.current()?.details(id).await
    }

    async fn browsing(&self, library: &Library) -> Result<Browsing, CatalogError> {
        self.current()?.browsing(library).await
    }

    async fn filter_values(&self, library: &Library) -> Result<ItemFilterValues, CatalogError> {
        self.current()?.filter_values(library).await
    }

    async fn query_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        self.current()?.query_items(library, query, page).await
    }

    async fn walk_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<spoolframe_catalog::Walk, CatalogError> {
        self.current()?.walk_items(library, query).await
    }

    async fn items_by_id(&self, ids: &[MediaId]) -> Result<Vec<Item>, CatalogError> {
        self.current()?.items_by_id(ids).await
    }

    /// A `catalog.item` span says how the kept replies answered (`cache`).
    /// The read is not in it: the request's span says `cache.hit`.
    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        let span = tracing::info_span!(
            target: "spoolframe_perf",
            "catalog.item",
            cache = tracing::field::Empty
        );
        let call = Call::Item(id.to_string());
        let fetch = || {
            let (current, id) = (self.current(), id.clone());
            async move { current?.item(&id).await }.instrument(span.clone())
        };
        let (found, cache) = self
            .shared
            .replies
            .read_noted(
                self.view().as_ref(),
                call,
                |r| match r {
                    Reply::Item(i) => Some(i.as_ref()),
                    _ => None,
                },
                |i| Reply::Item(Box::new(i)),
                fetch,
            )
            .await;
        span.record("cache", cache);
        found
    }

    async fn episodes(&self, show: &MediaId) -> Result<Vec<Item>, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::Episodes(show.to_string()),
                list,
                Reply::List,
                || {
                    let (current, show) = (self.current(), show.clone());
                    async move { current?.episodes(&show).await }
                },
            )
            .await
    }

    /// Not kept: asked only as a show's page opens.
    async fn numbered_episodes(
        &self,
        show: &MediaId,
    ) -> Result<(Vec<Item>, HashMap<MediaId, u32>), CatalogError> {
        self.current()?.numbered_episodes(show).await
    }

    /// Not kept here: All (PX-43) keeps its own list a while, as one
    /// sorted list rather than each library's reply.
    async fn tracks(&self, library: &LibraryId) -> Result<Vec<Item>, CatalogError> {
        self.current()?.tracks(library).await
    }

    async fn external_ids(&self, id: &MediaId) -> Result<Vec<String>, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::ExternalIds(id.to_string()),
                |r| match r {
                    Reply::Ids(i) => Some(i),
                    _ => None,
                },
                Reply::Ids,
                || {
                    let (current, id) = (self.current(), id.clone());
                    async move { current?.external_ids(&id).await }
                },
            )
            .await
    }

    async fn find_external(
        &self,
        kind: MediaKind,
        external_ids: &[String],
    ) -> Result<Option<MediaId>, CatalogError> {
        self.current()?.find_external(kind, external_ids).await
    }

    async fn library_of(&self, id: &MediaId) -> Result<Option<LibraryId>, CatalogError> {
        self.current()?.library_of(id).await
    }

    async fn item_kept(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        // The composite says where a paired server's item is reached.
        if id.namespace() == Namespace::Federated {
            return self.current()?.item_kept(id).await;
        }
        Ok((self.item(id).await?, Reach::Here))
    }

    /// A Plex server's films and episodes at one go, a request per 100
    /// and those read lately not at all (the Plex catalog keeps them):
    /// Continue watching asked for each one alone, 8 at a time. Without
    /// their cast, which only an item's own read lists. Anything else,
    /// a paired server's included, as [`Catalog::item_kept`] gives it. A
    /// Plex server that cannot be read fails only its own items.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "catalog.items_kept",
        skip_all,
        fields(wanted = ids.len(), batched = tracing::field::Empty)
    )]
    async fn items_kept(&self, ids: &[MediaId]) -> Vec<Result<(Item, Reach), CatalogError>> {
        fn batched(id: &MediaId) -> bool {
            id.namespace() != Namespace::Federated
                && matches!(id.kind(), MediaKind::Movie | MediaKind::Episode)
        }
        let mut by_server: Vec<(&str, Vec<MediaId>)> = Vec::new();
        let mut alone = Vec::new();
        for id in ids {
            if !batched(id) {
                // Made here, outside the stream: a closure making them in
                // it is not `Send` enough for `async_trait`.
                alone.push(self.item_kept(id));
                continue;
            }
            let (server, _) = ids::media_local(id);
            match by_server.iter_mut().find(|(s, _)| *s == server) {
                Some((_, wanted)) => wanted.push(id.clone()),
                None => by_server.push((server, vec![id.clone()])),
            }
        }
        tracing::Span::current().record(
            "batched",
            by_server.iter().map(|(_, w)| w.len()).sum::<usize>(),
        );
        let current = self.current();
        let read = async {
            match &current {
                Ok(composite) => {
                    let read = by_server
                        .iter()
                        .map(|(_, wanted)| composite.items_by_id(wanted));
                    futures_util::future::join_all(read).await
                }
                Err(e) => by_server.iter().map(|_| Err(e.copied())).collect(),
            }
        };
        let (read, alone) = futures_util::future::join(
            read,
            futures_util::stream::iter(alone)
                .buffered(ITEMS_KEPT_AT_ONCE)
                .collect::<Vec<_>>(),
        )
        .await;
        let mut found: HashMap<MediaId, Item> = HashMap::new();
        let mut failed: HashMap<&str, CatalogError> = HashMap::new();
        for ((server, _), read) in by_server.iter().zip(read) {
            match read {
                Ok(items) => found.extend(items.into_iter().map(|i| (i.id().clone(), i))),
                Err(e) => {
                    failed.insert(server, e);
                }
            }
        }
        let mut alone = alone.into_iter();
        ids.iter()
            .map(|id| {
                if !batched(id) {
                    return alone.next().map_or_else(
                        || Err(CatalogError::NotFound(id.to_string())),
                        |read| read.map(|(found, reach)| (found.item, reach)),
                    );
                }
                if let Some(e) = failed.get(ids::media_local(id).0) {
                    return Err(e.copied());
                }
                // Left out of the batch: gone, or not served.
                found
                    .get(id)
                    .map(|item| (item.clone(), Reach::Here))
                    .ok_or_else(|| CatalogError::NotFound(id.to_string()))
            })
            .collect()
    }

    async fn search(&self, query: &SearchQuery) -> Result<Found, CatalogError> {
        self.current()?.search(query).await
    }

    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::PersonItems(id.to_string()),
                list,
                Reply::List,
                || {
                    let (current, id) = (self.current(), id.clone());
                    async move { current?.person_items(&id).await }
                },
            )
            .await
    }

    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        self.current()?.media_path(id).await
    }

    /// Not kept, as a file's path is not: a read of it checks the file.
    async fn items_with_files(&self, ids: &[MediaId]) -> HashMap<MediaId, ItemFile> {
        match self.current() {
            Ok(catalog) => catalog.items_with_files(ids).await,
            Err(_) => HashMap::new(),
        }
    }

    async fn recently_added(&self, limit: u32) -> Result<Vec<Item>, CatalogError> {
        self.shared
            .replies
            .read(
                self.view().as_ref(),
                Call::RecentlyAdded(limit),
                list,
                Reply::List,
                || {
                    let current = self.current();
                    async move { current?.recently_added(limit).await }
                },
            )
            .await
    }

    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        self.current()?.artwork(id).await
    }

    async fn authorize_artwork(&self, id: &ArtworkId) -> Result<(), CatalogError> {
        self.current()?.authorize_artwork(id).await
    }

    async fn preview_frames(&self, id: &MediaId) -> Result<Option<PreviewFrames>, CatalogError> {
        self.current()?.preview_frames(id).await
    }
}

/// An album's tracks in the order it plays: by disc, then by track
/// number. Plex lists an album's children in an order of its own, and a
/// paired server's come as that server sent them, so neither is relied
/// on: [`Composite`] gives every caller (a client's queue, Shortcuts, the
/// Mac and TV apps, the admin's catalog) disc order. A track with no disc
/// counts as disc 1, as Plex's own `parentIndex` default does; one with
/// no number comes after the numbered ones on its disc. Ties keep the
/// catalog's order. Anything but an album is left as it is.
pub(crate) fn in_album_order(found: &mut ItemWithChildren) {
    if matches!(found.item, Item::Album(_)) {
        found.children.sort_by_key(album_order);
    }
}

/// An album's child rows, as the admin's catalog lists them, in
/// [`in_album_order`]'s order.
pub(crate) fn sort_rows(rows: &mut [spoolframe_catalog::inspect::Row]) {
    rows.sort_by_key(|row| album_order(&row.item));
}

/// Where `item` goes in an album's order: tracks before anything else,
/// then disc (none is disc 1), then numbered before unnumbered, then the
/// number. The flags are apart from the numbers, so no number a tag can
/// hold stands for "none".
pub(crate) fn album_order(item: &Item) -> (bool, u32, bool, Option<u32>) {
    match item {
        Item::Track(t) => (false, t.disc.unwrap_or(1), t.track.is_none(), t.track),
        _ => (true, 0, true, None),
    }
}

/// `apply` each Plex server's items read lately, in `composite`.
fn items_of(composite: &Composite, apply: impl Fn(&KeptItems)) {
    for source in composite.servers() {
        apply(source.catalog.kept_items());
    }
}

/// A list of items in `reply`, if it is one.
fn list(reply: &Reply) -> Option<&Vec<Item>> {
    match reply {
        Reply::List(items) => Some(items),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_plex_every_call_is_not_set_up() {
        let live = LiveCatalog::default();
        assert!(matches!(
            live.libraries().await,
            Err(CatalogError::NotSetUp)
        ));
        let id: MediaId = "plex:movie:1".parse().unwrap();
        assert!(matches!(
            live.media_path(&id).await,
            Err(CatalogError::NotSetUp)
        ));
    }

    #[test]
    fn the_hook_is_shown_the_composite_now_and_each_replacing_it() {
        let single = || {
            let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
            Some(Arc::new(Composite::single("Tower", plex)))
        };
        let live = LiveCatalog::new(single());
        let shown = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = shown.clone();
        live.on_replace(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        live.replace(None);
        live.replace(single());
        assert_eq!(shown.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    /// P8-02: the paired servers' cache serves `fed:` ids in the
    /// composite now and in each one that replaces it; every other id
    /// still goes to Plex.
    #[tokio::test]
    async fn fed_ids_go_to_the_cache_through_every_composite() {
        let single = || {
            let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
            Some(Arc::new(Composite::single("Tower", plex)))
        };
        let live = LiveCatalog::new(single());
        let fed: MediaId = "fed:movie:mzxw6ytbojtg633c:plex:1".parse().unwrap();
        assert!(matches!(
            live.item(&fed).await,
            Err(CatalogError::NotServed(_))
        ));
        let cache = crate::test_support::FakeCatalog::new("/nowhere/movie.mkv".into());
        live.set_peers(Arc::new(cache));
        // The fake says it has no such key: it was asked.
        assert!(matches!(
            live.item(&fed).await,
            Err(CatalogError::NotFound(_))
        ));
        live.replace(single());
        assert!(matches!(
            live.item(&fed).await,
            Err(CatalogError::NotFound(_))
        ));
        let plex: MediaId = "plex:movie:1".parse().unwrap();
        assert!(matches!(
            live.item(&plex).await,
            Err(CatalogError::Unreachable { .. })
        ));
    }

    /// Items read by id are kept, and a replaced catalog forgets them as
    /// it forgets its replies, also when it serves the same Plex catalog.
    #[tokio::test]
    async fn a_replace_forgets_the_items_read_lately() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(path("/library/metadata/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "MediaContainer": {"librarySectionID": 1, "Metadata": [{
                    "ratingKey": "7", "type": "movie", "title": "Seven",
                }]}
            })))
            .mount(&server)
            .await;
        let plex = PlexCatalog::new(server.uri().parse().unwrap(), None).unwrap();
        let composite = Arc::new(Composite::single("Tower", plex));
        let live = LiveCatalog::new(Some(composite.clone()));
        let seven: [MediaId; 1] = ["plex:movie:7".parse().unwrap()];
        let asked = async || server.received_requests().await.unwrap().len();
        assert_eq!(live.items_by_id(&seven).await.unwrap().len(), 1);
        live.items_by_id(&seven).await.unwrap();
        assert_eq!(asked().await, 1, "read again within its time");
        live.replace(Some(composite));
        live.items_by_id(&seven).await.unwrap();
        assert_eq!(asked().await, 2, "kept past a replace");
    }

    /// A fake PMS: `/library/metadata/1,2,…` answers each key, section 1
    /// for keys under 100, section 2 above. Key 50 is a show, keys from 20
    /// episodes of it, the rest films. A show's children are none.
    async fn items_pms() -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};
        let server = MockServer::start().await;
        let answer = |request: &Request| {
            let path = request.url.path();
            let keys = path.trim_start_matches("/library/metadata/");
            if keys.ends_with("/children") {
                return ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"MediaContainer": {"Metadata": []}}));
            }
            let metadata: Vec<_> = keys
                .split(',')
                .map(|key| {
                    let n: u32 = key.parse().unwrap();
                    let section = if n < 100 { 1 } else { 2 };
                    match n {
                        50 => serde_json::json!({
                            "ratingKey": key, "type": "show", "title": "Show",
                            "librarySectionID": section,
                        }),
                        20..=49 => serde_json::json!({
                            "ratingKey": key, "type": "episode", "title": "Episode",
                            "grandparentRatingKey": "50", "parentRatingKey": "51",
                            "index": n, "parentIndex": 1, "librarySectionID": section,
                        }),
                        _ => serde_json::json!({
                            "ratingKey": key, "type": "movie", "title": "Film",
                            "librarySectionID": section,
                        }),
                    }
                })
                .collect();
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"MediaContainer": {"Metadata": metadata}}))
        };
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    /// The paths of `server`'s requests, in order.
    async fn asked(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_owned())
            .collect()
    }

    fn plex_ids(kind: MediaKind, keys: impl IntoIterator<Item = u32>) -> Vec<MediaId> {
        keys.into_iter()
            .map(|k| MediaId::new(Namespace::Plex, kind, k.to_string()).unwrap())
            .collect()
    }

    /// Continue watching's films and episodes are one request, a show its
    /// own item read, each answer in the order asked.
    #[tokio::test]
    async fn items_kept_reads_films_and_episodes_at_one_go_and_a_show_alone() {
        let server = items_pms().await;
        let plex = PlexCatalog::new(server.uri().parse().unwrap(), None).unwrap();
        let live = LiveCatalog::new(Some(Arc::new(Composite::single("Tower", plex))));
        let mut wanted = plex_ids(MediaKind::Episode, 20..=25);
        wanted.extend(plex_ids(MediaKind::Show, [50]));
        wanted.extend(plex_ids(MediaKind::Movie, [1, 2]));
        let found: Vec<MediaId> = live
            .items_kept(&wanted)
            .await
            .into_iter()
            .map(|f| f.unwrap().0.id().clone())
            .collect();
        assert_eq!(found, wanted);
        let asked = asked(&server).await;
        assert_eq!(
            asked
                .iter()
                .filter(|p| *p == "/library/metadata/20,21,22,23,24,25,1,2")
                .count(),
            1,
            "{asked:?}"
        );
        assert!(
            asked.contains(&"/library/metadata/50".to_owned()),
            "{asked:?}"
        );
        assert_eq!(
            asked.len(),
            3,
            "the batch, the show and its seasons: {asked:?}"
        );
    }

    /// An item of a library the view does not serve is not found, as it
    /// was read alone; one gone from Plex too.
    #[tokio::test]
    async fn items_kept_leaves_out_what_the_view_does_not_serve() {
        let server = items_pms().await;
        let plex = PlexCatalog::new(server.uri().parse().unwrap(), None)
            .unwrap()
            .serving(Some(["1".to_owned()].into()));
        let live = LiveCatalog::new(Some(Arc::new(Composite::single("Tower", plex))));
        let found = live.items_kept(&plex_ids(MediaKind::Movie, [1, 101])).await;
        assert!(found[0].is_ok());
        assert!(
            matches!(found[1], Err(CatalogError::NotFound(_))),
            "{found:?}"
        );
    }

    #[test]
    fn the_items_limit_reaches_every_composite_served() {
        let single = || {
            let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
            Some(Arc::new(Composite::single("Tower", plex)))
        };
        let live = LiveCatalog::new(single());
        live.set_items_limit(1 << 20);
        assert_eq!(live.plex().unwrap().kept_items().limit(), 1 << 20);
        live.replace(single());
        assert_eq!(live.plex().unwrap().kept_items().limit(), 1 << 20);
    }

    /// A composite of two libraries of one unreachable Plex server.
    fn two_libraries() -> Arc<Composite> {
        let served = |section: &str| Served {
            library: Library {
                id: format!("plex:{section}").parse().unwrap(),
                title: section.into(),
                kind: spoolframe_types::LibraryKind::Movies,
                server: None,
                sources: Vec::new(),
            },
            server: crate::config::FIRST_PLEX_SERVER.into(),
            section: section.into(),
            sync: spoolframe_admin_api::SyncDirection::Off,
        };
        let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        Arc::new(Composite::new(
            vec![PlexSource {
                id: crate::config::FIRST_PLEX_SERVER.into(),
                name: "Tower".into(),
                catalog: Arc::new(plex),
                named: true,
            }],
            Some(vec![served("1"), served("2")]),
        ))
    }

    async fn listed(catalog: &LiveCatalog) -> Vec<String> {
        catalog
            .libraries()
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.id.to_string())
            .collect()
    }

    /// P9-12: a view without a source lists the others; the whole catalog
    /// still lists both, its kept reply apart. A scope is made once per
    /// catalog, and a replace lets every one go.
    #[tokio::test]
    async fn a_scoped_view_serves_its_sources_and_is_made_once_per_catalog() {
        let live = LiveCatalog::new(Some(two_libraries()));
        let hidden: BTreeSet<LibraryId> = ["plex:2".parse().unwrap()].into();
        assert_eq!(listed(&live).await, ["plex:1", "plex:2"]);
        assert_eq!(listed(&live.scoped(hidden.clone())).await, ["plex:1"]);
        assert_eq!(listed(&live.scoped(hidden.clone())).await, ["plex:1"]);
        assert_eq!(listed(&live).await, ["plex:1", "plex:2"]);
        assert_eq!(live.scopes(), 1);
        // Nothing hidden is the whole catalog, with no scope made.
        let whole = live.scoped(BTreeSet::new());
        assert!(whole.hidden().is_empty());
        assert_eq!(listed(&whole).await, ["plex:1", "plex:2"]);
        assert_eq!(live.scopes(), 1);
        live.replace(Some(two_libraries()));
        assert_eq!(live.scopes(), 0);
        assert_eq!(listed(&live.scoped(hidden.clone())).await, ["plex:1"]);
        // A request's hidden sources narrow the catalog it calls.
        let in_request = scope::within(hidden, listed(&live)).await;
        assert_eq!(in_request, ["plex:1"]);
    }

    /// P9-12: work spawned on someone's behalf that lost whose it is is
    /// served nothing, not the whole catalog's kept replies.
    #[tokio::test]
    async fn work_that_lost_its_request_is_served_nothing() {
        let live = LiveCatalog::new(Some(two_libraries()));
        assert_eq!(listed(&live).await, ["plex:1", "plex:2"]);
        let lost = scope::carry_as(false, async { live.libraries().await }).await;
        assert!(matches!(lost, Err(CatalogError::NotSetUp)), "{lost:?}");
        let item = scope::carry_as(false, async {
            live.item(&"plex:movie:1".parse().unwrap()).await
        })
        .await;
        assert!(matches!(item, Err(CatalogError::NotSetUp)), "{item:?}");
    }

    #[tokio::test]
    async fn a_replaced_catalog_serves_the_next_call() {
        let live = LiveCatalog::default();
        let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        live.replace(Some(Arc::new(Composite::single("Tower", plex))));
        // Plex is not there, but it is asked: the call is no longer
        // refused as not set up.
        assert!(matches!(
            live.libraries().await,
            Err(CatalogError::Unreachable { .. })
        ));
        live.replace(None);
        assert!(matches!(
            live.libraries().await,
            Err(CatalogError::NotSetUp)
        ));
    }

    /// Track `key` on `disc`, number `number`, as a catalog lists it.
    fn on_disc(key: &str, disc: Option<u32>, number: Option<u32>) -> Item {
        match crate::test_support::track(key, "31", 1) {
            Item::Track(t) => Item::Track(spoolframe_types::Track {
                disc,
                track: number,
                ..t
            }),
            _ => unreachable!(),
        }
    }

    fn keys(items: &[Item]) -> Vec<String> {
        items.iter().map(|i| i.id().key().to_owned()).collect()
    }

    fn album_of(children: Vec<Item>) -> ItemWithChildren {
        ItemWithChildren {
            item: crate::test_support::album("31"),
            children,
            external_ids: Vec::new(),
            markers: Vec::new(),
        }
    }

    /// An album whose catalog lists its discs interleaved plays disc 1,
    /// then disc 2, each by track number.
    #[test]
    fn interleaved_discs_play_in_disc_order() {
        let mut found = album_of(vec![
            on_disc("a", Some(1), Some(2)),
            on_disc("b", Some(2), Some(1)),
            on_disc("c", Some(1), Some(1)),
            on_disc("d", Some(2), Some(2)),
        ]);
        in_album_order(&mut found);
        assert_eq!(keys(&found.children), ["c", "a", "b", "d"]);
    }

    /// Tracks with no disc count as disc 1, beside the tagged ones; a
    /// track with no number comes last on its disc, ties in the
    /// catalog's order.
    #[test]
    fn untagged_tracks_sort_with_disc_one() {
        let mut found = album_of(vec![
            on_disc("a", None, Some(3)),
            on_disc("b", Some(1), Some(1)),
            on_disc("c", None, None),
            on_disc("d", Some(2), Some(1)),
            on_disc("e", None, Some(2)),
            on_disc("f", Some(1), None),
        ]);
        in_album_order(&mut found);
        assert_eq!(keys(&found.children), ["b", "e", "a", "c", "f", "d"]);
    }

    /// A track tagged with the largest number a tag holds still comes
    /// before one with no number: "none" is not a number.
    #[test]
    fn the_largest_number_is_not_taken_for_none() {
        let mut found = album_of(vec![
            on_disc("none", Some(1), None),
            on_disc("max", Some(1), Some(u32::MAX)),
        ]);
        in_album_order(&mut found);
        assert_eq!(keys(&found.children), ["max", "none"]);
    }

    /// Only an album's children are reordered: a show's or a playlist's
    /// stay as the catalog lists them.
    #[test]
    fn other_items_keep_their_order() {
        let children = vec![
            on_disc("a", Some(2), Some(1)),
            on_disc("b", Some(1), Some(1)),
        ];
        let mut found = ItemWithChildren {
            item: crate::test_support::track("x", "31", 1),
            ..album_of(children)
        };
        in_album_order(&mut found);
        assert_eq!(keys(&found.children), ["a", "b"]);
    }

    /// A paired server's catalog that lists one album's tracks with its
    /// discs interleaved, as an older server, or its Plex, may.
    struct Interleaved;

    #[async_trait]
    impl Catalog for Interleaved {
        async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
            Ok(Vec::new())
        }
        async fn items(
            &self,
            _: &LibraryId,
            _: Page,
        ) -> Result<spoolframe_catalog::ItemPage, CatalogError> {
            Err(CatalogError::NotFound("items".into()))
        }
        async fn item(&self, _: &MediaId) -> Result<ItemWithChildren, CatalogError> {
            Ok(album_of(vec![
                on_disc("a", Some(1), Some(2)),
                on_disc("b", Some(2), Some(1)),
                on_disc("c", Some(1), Some(1)),
                on_disc("d", None, Some(3)),
            ]))
        }
        async fn external_ids(&self, _: &MediaId) -> Result<Vec<String>, CatalogError> {
            Ok(Vec::new())
        }
        async fn search(&self, _: &SearchQuery) -> Result<spoolframe_catalog::Found, CatalogError> {
            Err(CatalogError::NotFound("search".into()))
        }
        async fn person_items(&self, _: &PersonId) -> Result<Vec<Item>, CatalogError> {
            Ok(Vec::new())
        }
        async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
            Err(CatalogError::NotFound(id.to_string()))
        }
        async fn recently_added(&self, _: u32) -> Result<Vec<Item>, CatalogError> {
            Ok(Vec::new())
        }
        async fn authorize_artwork(&self, _: &ArtworkId) -> Result<(), CatalogError> {
            Ok(())
        }
        async fn artwork(&self, id: &ArtworkId) -> Result<spoolframe_catalog::Image, CatalogError> {
            Err(CatalogError::NotFound(id.to_string()))
        }
    }

    /// The order reaches a client: a paired server's album, fetched
    /// through the live catalog (to show, and to play), comes back in
    /// disc order whatever order that server sent.
    #[tokio::test]
    async fn the_live_catalog_serves_a_paired_server_s_album_in_disc_order() {
        let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        let live = LiveCatalog::new(Some(Arc::new(Composite::single("Tower", plex))));
        live.set_peers(Arc::new(Interleaved));
        let fed: MediaId = "fed:album:mzxw6ytbojtg633c:plex:31".parse().unwrap();
        let shown = live.item(&fed).await.unwrap();
        assert_eq!(keys(&shown.children), ["c", "a", "d", "b"]);
        let (kept, _) = live.item_kept(&fed).await.unwrap();
        assert_eq!(keys(&kept.children), ["c", "a", "d", "b"]);
    }
}
