//! Libraries from several Plex servers as one catalog (P3-11), and the
//! cache of what paired servers share (P8-02) as one more backend.
//!
//! An id in the `fed:` namespace goes to the cache, every other to the
//! Plex server it names. The cache's libraries are not listed here, and it
//! is not searched nor asked for recently added items: what of it a client
//! sees is the client protocol's to add, and only for an app that names
//! the experimental `federation` feature, so nothing here hands out a
//! `fed:` id it was not asked about.
//!
//! Each call goes to the Plex server its ID names ([`super::ids`]); the
//! library listing is the configured one, and search and recently added
//! ask every server and merge; a search in one library asks only its
//! server. A server that is down fails only the calls
//! that need it: its libraries stay listed, and opening one says it is
//! unavailable, while search and Home go on with the others.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use spoolframe_catalog::{
    Browse, Browsing, Catalog, CatalogError, Facts, Found, FoundGroup, Image, Inspect, Inspected,
    ItemFile, ItemPage, ItemQuery, ItemWithChildren, LibraryCheck, Listed, MissingFile, Page,
    PreviewFrames, Reach, Row, RowPage, SearchQuery, Walk,
};
use spoolframe_plex::{Dated, PlexCatalog, Stamp};
use spoolframe_types::{
    ArtworkId, FilterPart, Item, ItemFilterValues, Library, LibraryId, LibraryKind, MediaId,
    MediaKind, Namespace, PersonId,
};

use spoolframe_admin_api::SyncDirection;

use tracing::Instrument as _;

use super::lookups::{self, WalkCache};
use super::{ids, meta};
use crate::catalog::FIRST_PLEX_SERVER;
use crate::meter::stage::PERF;

/// One Plex server the catalog reads from.
#[derive(Debug, Clone)]
pub struct PlexSource {
    /// [`FIRST_PLEX_SERVER`], or its id in `plex.servers`.
    pub id: String,
    /// What Spoolframe calls it: as configured, else its address's host.
    pub name: String,
    /// Whether `name` is the config's own, rather than the host: a server
    /// it does not name is called what it calls itself
    /// ([`Composite::server_name`]).
    pub named: bool,
    /// Serving only its sections that are libraries here.
    pub catalog: Arc<PlexCatalog>,
}

/// A library as configured: what clients see, and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// Its id names its server and section; its title is Spoolframe's.
    pub library: Library,
    pub server: String,
    pub section: String,
    /// Which way its watch state syncs with linked Plex accounts (P3-12).
    pub sync: SyncDirection,
}

/// Which of a Plex server's sections sync with linked Plex accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Synced {
    /// These: each section's key, its direction and its library's name.
    Sections(Vec<(String, SyncDirection, String)>),
    /// Every movie and show section, this way: libraries not chosen yet.
    Every(SyncDirection),
}

/// Every configured Plex server and library, as one [`Catalog`], and the
/// paired servers' cache.
#[derive(Clone)]
pub struct Composite {
    /// The first server first, then the others in order. Never empty.
    servers: Vec<PlexSource>,
    /// `None`: every library of the first server, under Plex's names, as a
    /// server configured before libraries were chosen serves.
    libraries: Option<Vec<Served>>,
    /// Which way those libraries sync while they are not chosen.
    default_sync: SyncDirection,
    /// What paired servers share, cached here (P8-02): the backend of
    /// every `fed:` id. `None` with federation off.
    peers: Option<Arc<dyn Catalog>>,
    /// Meta libraries' merged walks, kept a minute (review of P9-12):
    /// shared by every view of this catalog, keyed by the sources each
    /// view sees.
    walks: Arc<meta::Walks>,
    /// What each Plex server the config does not name calls itself,
    /// shared by every view of this catalog ([`Self::server_name`]).
    own_names: Arc<OwnNames>,
}

/// How long a server is given to say what it calls itself.
const OWN_NAME_WAIT: Duration = Duration::from_secs(3);

/// How long a server that did not say is called by its host before it is
/// asked again.
const OWN_NAME_RETRY: Duration = Duration::from_secs(60);

/// What each server called itself, by its id: kept for the catalog's
/// life once said; a server that did not say, a minute.
#[derive(Default)]
struct OwnNames(parking_lot::Mutex<HashMap<String, (Instant, Option<String>)>>);

impl OwnNames {
    /// What `server` said, if it was asked lately: `Some(None)` when it
    /// did not say.
    fn known(&self, server: &str) -> Option<Option<String>> {
        let kept = self.0.lock();
        let (at, name) = kept.get(server)?;
        (name.is_some() || at.elapsed() < OWN_NAME_RETRY).then(|| name.clone())
    }

    fn keep(&self, server: &str, name: Option<String>) {
        self.0
            .lock()
            .insert(server.to_owned(), (Instant::now(), name));
    }
}

impl std::fmt::Debug for Composite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Composite")
            .field("servers", &self.servers)
            .field("libraries", &self.libraries)
            .field("default_sync", &self.default_sync)
            .field("peers", &self.peers.is_some())
            .finish()
    }
}

impl Composite {
    /// `servers` start with the first one; each catalog already serves
    /// only its sections in `libraries`.
    pub fn new(servers: Vec<PlexSource>, libraries: Option<Vec<Served>>) -> Self {
        assert!(
            servers.first().is_some_and(|s| s.id == FIRST_PLEX_SERVER),
            "the first Plex server comes first"
        );
        let changes = servers[0].catalog.changes().clone();
        Self {
            servers,
            libraries,
            default_sync: SyncDirection::Off,
            peers: None,
            walks: Arc::new(meta::Walks::following(changes)),
            own_names: Arc::default(),
        }
    }

    /// What server `source` is called wherever a person sees it
    /// (Libraries, Watch sync, a meta library's sources; review of PR
    /// #80): as configured; else what it calls itself, asked once and
    /// kept for this catalog (one that does not answer in three seconds
    /// is asked again a minute later); else its address's host.
    pub async fn server_name(&self, source: &PlexSource) -> String {
        if source.named {
            return source.name.clone();
        }
        let own = match self.own_names.known(&source.id) {
            Some(known) => known,
            None => {
                let asked = tokio::time::timeout(OWN_NAME_WAIT, source.catalog.server_name())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten();
                self.own_names.keep(&source.id, asked.clone());
                asked
            }
        };
        own.unwrap_or_else(|| source.name.clone())
    }

    /// Each server's id and [`Self::server_name`], in order, asked at once.
    pub async fn server_names(&self) -> Vec<(String, String)> {
        let named = self
            .servers
            .iter()
            .map(|source| async move { (source.id.clone(), self.server_name(source).await) });
        futures_util::future::join_all(named).await
    }

    /// Serve `fed:` ids from `peers`, the paired servers' cache (P8-02).
    pub fn with_peers(mut self, peers: Arc<dyn Catalog>) -> Self {
        self.peers = Some(peers);
        self
    }

    /// Whether `fed:` ids are served from a cache.
    pub fn has_peers(&self) -> bool {
        self.peers.is_some()
    }

    /// The paired servers' cache, for an id in `namespace` that is
    /// federated; `None` for any other. A federated id with no cache is in
    /// no library served.
    fn federated(
        &self,
        namespace: Namespace,
        id: &impl ToString,
    ) -> Option<Result<&Arc<dyn Catalog>, CatalogError>> {
        (namespace == Namespace::Federated).then(|| {
            self.peers
                .as_ref()
                .ok_or_else(|| CatalogError::NotServed(id.to_string()))
        })
    }

    /// Libraries not chosen yet sync `sync` (P3-12).
    pub fn with_default_sync(mut self, sync: SyncDirection) -> Self {
        self.default_sync = sync;
        self
    }

    /// Which of `server`'s sections sync, and how (P3-12): the chosen
    /// libraries' that are not off, or, while none are chosen, every one
    /// of the first server's.
    pub fn synced(&self, server: &str) -> Synced {
        match &self.libraries {
            Some(libraries) => Synced::Sections(
                libraries
                    .iter()
                    .filter(|l| l.server == server && l.sync != SyncDirection::Off)
                    .map(|l| (l.section.clone(), l.sync, l.library.title.clone()))
                    .collect(),
            ),
            None if server == FIRST_PLEX_SERVER && self.default_sync != SyncDirection::Off => {
                Synced::Every(self.default_sync)
            }
            None => Synced::Sections(Vec::new()),
        }
    }

    /// One Plex server and all its libraries: a server as it was before
    /// libraries were chosen.
    pub fn single(name: impl Into<String>, plex: PlexCatalog) -> Self {
        Self::new(
            vec![PlexSource {
                id: FIRST_PLEX_SERVER.to_owned(),
                name: name.into(),
                catalog: Arc::new(plex),
                named: true,
            }],
            None,
        )
    }

    /// The same servers and libraries, less the sources in `hidden`: what
    /// a person who may not see them is served (P9-12). Each server serves
    /// only its sections still listed, so an item, an image, a search hit
    /// or a recently added item of a hidden source is not served either.
    /// While libraries are not chosen (`configured` is `None`) the first
    /// server serves every section but the hidden ones.
    pub fn without(&self, hidden: &BTreeSet<LibraryId>) -> Self {
        let Some(libraries) = &self.libraries else {
            return self.first_without(hidden);
        };
        let kept: Vec<Served> = libraries
            .iter()
            .filter(|l| !hidden.contains(&l.library.id))
            .cloned()
            .collect();
        let servers = self
            .servers
            .iter()
            .map(|source| PlexSource {
                catalog: Arc::new(
                    source.catalog.serving_only(
                        kept.iter()
                            .filter(|l| l.server == source.id)
                            .map(|l| l.section.clone())
                            .collect(),
                    ),
                ),
                ..source.clone()
            })
            .collect();
        Self {
            servers,
            libraries: Some(kept),
            ..self.clone()
        }
    }

    /// [`Self::without`] while libraries are not chosen: the first
    /// server's sections in `hidden` are not served. The other servers
    /// serve none then.
    fn first_without(&self, hidden: &BTreeSet<LibraryId>) -> Self {
        let sections: std::collections::HashSet<String> = hidden
            .iter()
            .filter(|id| id.namespace() == Namespace::Plex)
            .filter_map(|id| match ids::library_local(id) {
                (FIRST_PLEX_SERVER, local) => Some(local.key().to_owned()),
                _ => None,
            })
            .collect();
        if sections.is_empty() {
            return self.clone();
        }
        let servers = self
            .servers
            .iter()
            .map(|source| match source.id.as_str() {
                FIRST_PLEX_SERVER => PlexSource {
                    catalog: Arc::new(source.catalog.serving_except(sections.clone())),
                    ..source.clone()
                },
                _ => source.clone(),
            })
            .collect();
        Self {
            servers,
            ..self.clone()
        }
    }

    /// The sources of the meta library of `kind` `sel` takes in: this
    /// server's own the view sees, in their order; or those named, of
    /// them and of the paired servers' libraries. A paired server's
    /// library is named only by the client handler, which takes it from
    /// the paired servers' libraries of that kind the person's scope
    /// takes in ([`meta::resolve_sources`]); so it is not listed again
    /// here, only served by its id from the cache (follow-up to P9-12).
    async fn meta_sources(
        &self,
        kind: LibraryKind,
        sel: &meta::SourceSel,
    ) -> Result<Vec<Library>, CatalogError> {
        let own = meta::sources(&self.libraries().await?, kind);
        let meta::SourceSel::Only(named) = sel else {
            return Ok(own);
        };
        Ok(named
            .iter()
            .filter_map(|id| {
                if let Some(source) = own.iter().find(|s| s.id == *id) {
                    return Some(source.clone());
                }
                (id.namespace() == Namespace::Federated && self.peers.is_some()).then(|| Library {
                    id: id.clone(),
                    title: String::new(),
                    kind,
                    server: None,
                    sources: Vec::new(),
                })
            })
            .collect())
    }

    /// Each source of the meta library of `kind` (P9-12) `sel` takes in
    /// ([`Self::meta_sources`]) asked `call` at once; the answers in
    /// source order, one that failed left out.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "meta.each_source",
        skip_all,
        fields(what, sources = tracing::field::Empty)
    )]
    async fn each_source<T, F, Fut>(
        &self,
        kind: LibraryKind,
        sel: &meta::SourceSel,
        what: &str,
        call: F,
    ) -> Result<Vec<T>, CatalogError>
    where
        F: Fn(Library) -> Fut,
        Fut: Future<Output = Result<T, CatalogError>>,
    {
        let sources = self.meta_sources(kind, sel).await?;
        tracing::Span::current().record("sources", sources.len());
        let asked = sources.into_iter().map(|source| {
            let id = source.id.clone();
            let span = tracing::info_span!(
                target: PERF,
                "meta.source",
                source.kind = source_kind(&id),
                outcome = tracing::field::Empty,
            );
            let answer = call(source);
            async move {
                let answer = answer.await;
                tracing::Span::current().record("outcome", outcome(&answer));
                (id, answer)
            }
            .instrument(span)
        });
        meta::answered(what, futures_util::future::join_all(asked).await)
    }

    /// A page of meta library `library` as `query` asks (review of
    /// P9-12): cut from its sources' walks merged, then those items asked
    /// for by id. Each source's walk is in its catalog's own order (Plex's
    /// `titleSort` collation), and the merge keeps it, so pages neither
    /// repeat nor skip an item and agree with the walk a watch-state sort
    /// pages through.
    ///
    /// A query of one source that the source sorts and filters itself is
    /// asked of it page by page instead (`path=fast`): a merge of one walk
    /// is that walk, so the page is the same, without walking the whole
    /// source and then asking for the page's items by id. Which way a
    /// page goes depends only on the query and its sources, so every page
    /// of one query goes the same way.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "meta.page",
        skip_all,
        fields(
            offset = page.offset,
            limit = page.limit,
            path = tracing::field::Empty,
            total = tracing::field::Empty,
            returned = tracing::field::Empty,
        )
    )]
    async fn meta_page(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        let sources = self.walked_sources(library, query).await?;
        let span = tracing::Span::current();
        if let Some(source) = self.answers_alone(&sources, query).await? {
            span.record("path", "fast");
            let answer = self
                .query_items(&source.id, &meta::of_source(query), page)
                .await?;
            span.record("total", answer.total);
            span.record("returned", answer.items.len());
            return Ok(answer);
        }
        span.record("path", "walk");
        self.walk_page(library, sources, query, page).await
    }

    /// A page of meta library `library` cut from its `sources`' merged
    /// walk ([`Self::walk_of`]), then those items asked for by id.
    async fn walk_page(
        &self,
        library: &LibraryId,
        sources: Vec<Library>,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        let span = tracing::Span::current();
        let walked = self.walk_of(library, sources, query).await?;
        let total = u32::try_from(walked.items.len()).unwrap_or(u32::MAX);
        span.record("total", total);
        let ids: Vec<MediaId> = walked
            .items
            .iter()
            .skip(usize::try_from(page.offset).unwrap_or(usize::MAX))
            .take(usize::try_from(page.limit).unwrap_or(usize::MAX))
            .map(|listed| listed.id.clone())
            .collect();
        let items = if ids.is_empty() {
            Vec::new()
        } else {
            self.items_by_id(&ids).await?
        };
        span.record("returned", items.len());
        Ok(ItemPage {
            items,
            total,
            left_out: walked.left_out.clone(),
        })
    }

    /// The sources meta library `library` takes in for `query`: those its
    /// Source part names, else all this view sees.
    async fn walked_sources(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<Vec<Library>, CatalogError> {
        let Some(kind) = library.meta_kind() else {
            return Err(CatalogError::NotFound(library.to_string()));
        };
        self.meta_sources(kind, &meta::SourceSel::of(&query.filter.sources))
            .await
    }

    /// The one source of `sources`, when it sorts and filters `query`
    /// itself ([`meta::answers_alone`]): asked by its [`Catalog::browsing`],
    /// never by what kind of catalog it is.
    async fn answers_alone<'a>(
        &self,
        sources: &'a [Library],
        query: &ItemQuery,
    ) -> Result<Option<&'a Library>, CatalogError> {
        let [source] = sources else {
            return Ok(None);
        };
        let browsing = self.browsing(source).await?;
        Ok(meta::answers_alone(&browsing, query).then_some(source))
    }

    /// Meta library `library`'s sources walked as `query` asks and
    /// merged ([`Self::walk_of`]).
    async fn meta_walk(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<Arc<Walk>, CatalogError> {
        let sources = self.walked_sources(library, query).await?;
        self.walk_of(library, sources, query).await
    }

    /// Meta library `library`'s `sources` walked as `query` asks and
    /// merged: kept a minute for the sources this view sees, a partial
    /// walk (a source left out) only [`spoolframe_catalog::PARTIAL_KEPT_FOR`].
    /// Requests that miss together wait for one walk
    /// ([`meta::Walks::flights`]); its span's `flight` says which made it.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "meta.walk",
        skip_all,
        fields(
            sources = tracing::field::Empty,
            cache = tracing::field::Empty,
            flight = tracing::field::Empty,
            entries = tracing::field::Empty,
            left_out = tracing::field::Empty,
        )
    )]
    async fn walk_of(
        &self,
        library: &LibraryId,
        sources: Vec<Library>,
        query: &ItemQuery,
    ) -> Result<Arc<Walk>, CatalogError> {
        let key = meta::WalkKey {
            library: library.to_string(),
            sources: sources.iter().map(|s| s.id.to_string()).collect(),
            query: query.clone(),
        };
        let span = tracing::Span::current();
        span.record("sources", key.sources.len());
        let found = self.walks.find(&key);
        let kept = match &found {
            lookups::Lookup::Hit(walk) => Some((walk.clone(), false)),
            lookups::Lookup::Stale(walk) => Some((walk.clone(), true)),
            _ => None,
        };
        if let Some((walk, stale)) = kept {
            let counted = lookups::counted(WalkCache::Meta, found);
            span.record("cache", counted.outcome());
            span.record("entries", walk.items.len());
            if stale {
                self.walk_again(key, sources, query.clone());
            }
            return Ok(walk);
        }
        let (answer, role) = self.walk_shared(&key, sources, query.clone()).await;
        let counted = lookups::counted(WalkCache::Meta, lookups::after_flight(found, role));
        span.record("cache", counted.outcome());
        span.record("flight", role.as_str());
        let walk = answer.map_err(CatalogError::from_shared)?;
        span.record("entries", walk.items.len());
        span.record("left_out", walk.left_out.len());
        Ok(walk)
    }

    /// `sources` walked and merged as `query` asks under `key`, begun now:
    /// joined to a walk of it under way that nothing it reads changed
    /// since, else a walk of its own ([`meta::Walks::flights`]).
    async fn walk_shared(
        &self,
        key: &meta::WalkKey,
        sources: Vec<Library>,
        query: ItemQuery,
    ) -> (
        spoolframe_catalog::flight::Answer<Walk, CatalogError>,
        spoolframe_catalog::flight::Role,
    ) {
        let began = self.walks.stamp();
        let fill = self.filling(key.clone(), sources, query, began);
        // No generation: what a merged walk reads changes with the
        // sources, which are in its key.
        let joins = |stamp: &Stamp| self.walks.unchanged_since(*stamp, key);
        self.walks
            .flights
            .run_from(key.clone(), 0, began, joins, fill)
            .await
    }

    /// `sources` walked and merged as `query` asks, and kept under `key`:
    /// a walk's fill, which [`meta::Walks::flights`] shares. It owns what
    /// it walks with (this view, which is a few Arcs), as the requests
    /// that share it may each stop waiting.
    fn filling(
        &self,
        key: meta::WalkKey,
        sources: Vec<Library>,
        query: ItemQuery,
        began: Stamp,
    ) -> impl Future<Output = Result<Arc<Walk>, CatalogError>> + Send + 'static {
        let this = self.clone();
        async move {
            let at = Instant::now();
            let merged = this.merged_walk(sources, &query).await?;
            this.walks.keep_at(key, merged.clone(), at, began);
            Ok(merged)
        }
        .in_current_span()
    }

    /// The walk kept under `key`, answered stale, walked again on a task
    /// of its own, so no request waits for it. One walk a key: a task
    /// that finds a walk for it under way joins it
    /// ([`meta::Walks::flights`]), and one that finds it walked again
    /// already does nothing. A walk that fails keeps the stale one, to be
    /// answered with until [`meta::WALK_STALE_FOR`]; one that leaves out a
    /// source is kept as it would be by any request. The task needs no
    /// person's scope: this view is already theirs, and the key holds the
    /// sources it sees.
    fn walk_again(&self, key: meta::WalkKey, sources: Vec<Library>, query: ItemQuery) {
        let this = self.clone();
        let span = tracing::info_span!(
            target: PERF,
            parent: None,
            "meta.walk_again",
            flight = tracing::field::Empty,
            outcome = tracing::field::Empty,
        );
        span.follows_from(tracing::Span::current());
        tokio::spawn(
            async move {
                let span = tracing::Span::current();
                if this.walks.find(&key).hit().is_some() {
                    span.record("outcome", "fresh");
                    return;
                }
                let (answer, role) = this.walk_shared(&key, sources, query).await;
                span.record("flight", role.as_str());
                let answer = answer.map_err(CatalogError::from_shared);
                span.record("outcome", outcome(&answer));
                if let Err(e) = answer {
                    tracing::warn!(error = %e, "a meta library's walk was not made again: the stale one stays");
                }
            }
            .instrument(span),
        );
    }

    /// `sources` each walked as `query` asks, at once, and merged.
    async fn merged_walk(
        &self,
        sources: Vec<Library>,
        query: &ItemQuery,
    ) -> Result<Arc<Walk>, CatalogError> {
        let each = &meta::of_source(query);
        let asked = sources.into_iter().map(|source| {
            let span = tracing::info_span!(
                target: PERF,
                "meta.source_walk",
                source.kind = source_kind(&source.id),
                entries = tracing::field::Empty,
                outcome = tracing::field::Empty,
            );
            async move {
                let walk = self.walk_items(&source.id, each).await;
                let current = tracing::Span::current();
                current.record("outcome", outcome(&walk));
                if let Ok(walk) = &walk {
                    current.record("entries", walk.items.len());
                }
                (source.id, walk)
            }
            .instrument(span)
        });
        let (walks, left_out) = meta::walked(futures_util::future::join_all(asked).await)?;
        // The merge is CPU: a span of its own, to tell it from the waits.
        let items = tracing::info_span!(
            target: PERF,
            "meta.merge",
            walks = walks.len(),
            entries = walks.iter().map(Vec::len).sum::<usize>(),
        )
        .in_scope(|| meta::merge_walks(walks, query.sort));
        Ok(Arc::new(Walk { items, left_out }))
    }

    pub fn servers(&self) -> &[PlexSource] {
        &self.servers
    }

    /// What changed in Plex (RFC-007): the table its catalogs follow,
    /// which every one of them is made with.
    pub fn changes(&self) -> &Arc<spoolframe_plex::Changes> {
        self.first().catalog.changes()
    }

    pub fn server(&self, id: &str) -> Option<&PlexSource> {
        self.servers.iter().find(|s| s.id == id)
    }

    /// The library Plex item `id` is in, as Plex said when a read since
    /// this catalog was made last met it: no request. `None` for an item
    /// not met, of another namespace, or in no library served.
    pub fn known_library_of(&self, id: &MediaId) -> Option<LibraryId> {
        if id.namespace() != spoolframe_types::Namespace::Plex {
            return None;
        }
        let (server, local) = ids::media_local(id);
        let section = self.server(server)?.catalog.known_section_of(&local)?;
        self.library_of_section(server, section)
    }

    /// Section `section` of Plex server `server`, as the library it is
    /// here: none for a section that is not one.
    fn library_of_section(&self, server: &str, section: String) -> Option<LibraryId> {
        if self.libraries.is_none() {
            return (server == FIRST_PLEX_SERVER)
                .then(|| LibraryId::new(spoolframe_types::Namespace::Plex, section).ok())
                .flatten();
        }
        self.served_library(server, &section)
            .map(|s| s.library.id.clone())
    }

    /// The first Plex server: the one PX-04's watch sync is with.
    pub fn first(&self) -> &PlexSource {
        &self.servers[0]
    }

    /// The configured libraries, or `None` when every library of the
    /// first server is served.
    pub fn configured(&self) -> Option<&[Served]> {
        self.libraries.as_deref()
    }

    /// The server `id` names. A server no longer configured serves
    /// nothing: its items are not served, not gone, so their watch state
    /// stays where it is.
    fn source(&self, server: &str, id: &impl ToString) -> Result<&PlexSource, CatalogError> {
        self.server(server)
            .ok_or_else(|| CatalogError::NotServed(id.to_string()))
    }

    /// Ask every server at once; each one's answer, in server order.
    async fn each<T, F, Fut>(&self, call: F) -> Vec<(&PlexSource, Result<T, CatalogError>)>
    where
        T: Send + 'static,
        F: Fn(Arc<PlexCatalog>) -> Fut,
        Fut: Future<Output = Result<T, CatalogError>> + Send + 'static,
    {
        let mut tasks = tokio::task::JoinSet::new();
        let mut which = std::collections::HashMap::new();
        for (i, source) in self.servers.iter().enumerate() {
            let asked = call(source.catalog.clone());
            let task = tasks.spawn(async move { (i, asked.await) });
            which.insert(task.id(), i);
        }
        let mut answers: Vec<Option<Result<T, CatalogError>>> =
            self.servers.iter().map(|_| None).collect();
        while let Some(done) = tasks.join_next().await {
            match done {
                Ok((i, answer)) => answers[i] = Some(answer),
                // A server's call that panicked, or was cancelled (the
                // runtime stopping), is that server's error, left out like
                // any other, not the whole merged call's (review 2026-10-11
                // L26). `into_panic` itself panics on a cancellation.
                Err(e) => {
                    let i = which[&e.id()];
                    let source = &self.servers[i];
                    tracing::error!(server = source.name, error = %e, "a Plex server's call did not finish");
                    answers[i] = Some(Err(CatalogError::Backend {
                        url: source.name.clone(),
                        call: "the call".into(),
                        item: None,
                        message: e.to_string(),
                    }));
                }
            }
        }
        self.servers
            .iter()
            .zip(answers)
            .map(|(s, a)| (s, a.expect("every task answered")))
            .collect()
    }

    /// The answers that came, a down server's left out and logged; the
    /// first error if every server failed.
    fn reachable<'a, T>(
        what: &str,
        answers: Vec<(&'a PlexSource, Result<T, CatalogError>)>,
    ) -> Result<Vec<(&'a PlexSource, T)>, CatalogError> {
        let mut ok = Vec::new();
        let mut first_error = None;
        for (source, answer) in answers {
            match answer {
                Ok(value) => ok.push((source, value)),
                Err(e) => {
                    tracing::warn!(server = source.name, error = %e, "{what}: left out");
                    first_error.get_or_insert(e);
                }
            }
        }
        match first_error {
            Some(e) if ok.is_empty() => Err(e),
            _ => Ok(ok),
        }
    }
}

/// `e` about `local`, as about `ours`: errors name the ID the caller used.
fn named(e: CatalogError, local: &impl ToString, ours: &impl ToString) -> CatalogError {
    let rename = |what: String| {
        if what == local.to_string() {
            ours.to_string()
        } else {
            what
        }
    };
    match e {
        CatalogError::NotFound(what) => CatalogError::NotFound(rename(what)),
        CatalogError::NotServed(what) => CatalogError::NotServed(rename(what)),
        other => other,
    }
}

/// Each kind `query` asked for, from every server's answer: taken from
/// each server in turn, best first, and their totals summed.
fn merge(query: &SearchQuery, mut answers: Vec<Found>) -> Found {
    let titles = answers
        .iter_mut()
        .flat_map(|found| std::mem::take(&mut found.titles))
        .collect();
    let groups = query
        .kinds
        .iter()
        .map(|&kind| {
            let of_kind = answers
                .iter_mut()
                .filter_map(|found| {
                    let at = found.groups.iter().position(|g| g.kind == kind)?;
                    Some(found.groups.swap_remove(at))
                })
                .collect();
            FoundGroup::merge(kind, of_kind, query.limit)
        })
        .collect();
    Found { groups, titles }
}

/// Newest first across servers; an item without a date after the dated
/// ones, in its server's order.
fn newest_first(lists: Vec<Vec<Dated>>, limit: usize) -> Vec<Item> {
    let mut all: Vec<Dated> = lists.into_iter().flatten().collect();
    // Stable: equal dates keep the servers' order.
    all.sort_by_key(|(at, _)| std::cmp::Reverse(at.unwrap_or(i64::MIN)));
    all.into_iter().take(limit).map(|(_, item)| item).collect()
}

#[async_trait]
impl Catalog for Composite {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        match &self.libraries {
            // As configured: a library is listed whether or not its server
            // answers now.
            Some(served) => Ok(served.iter().map(|s| s.library.clone()).collect()),
            None => self.first().catalog.libraries().await,
        }
    }

    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        if library.meta_kind().is_some() {
            return self.meta_page(library, &ItemQuery::plain(), page).await;
        }
        if let Some(peers) = self.federated(library.namespace(), library) {
            return peers?.items(library, page).await;
        }
        let (server, local) = ids::library_local(library);
        let source = self.source(server, library)?;
        let page = source
            .catalog
            .items(&local, page)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(ItemPage {
            items: page
                .items
                .into_iter()
                .map(|i| ids::item(server, i))
                .collect(),
            total: page.total,
            left_out: Vec::new(),
        })
    }

    async fn items_with_facts(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(ItemPage, Vec<Facts>), CatalogError> {
        if let Some(peers) = self.federated(library.namespace(), library) {
            return peers?.items_with_facts(library, page).await;
        }
        let (server, local) = ids::library_local(library);
        let (page, facts) = self
            .source(server, library)?
            .catalog
            .items_with_facts(&local, page)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok((
            ItemPage {
                items: page
                    .items
                    .into_iter()
                    .map(|i| ids::item(server, i))
                    .collect(),
                total: page.total,
                left_out: Vec::new(),
            },
            facts,
        ))
    }

    async fn details(
        &self,
        id: &MediaId,
    ) -> Result<(Vec<spoolframe_types::ExternalId>, Facts), CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.details(id).await;
        }
        let (server, local) = ids::media_local(id);
        self.source(server, id)?
            .catalog
            .details(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }

    async fn browsing(&self, library: &Library) -> Result<Browsing, CatalogError> {
        if let Some(kind) = library.id.meta_kind() {
            let all = self
                .each_source(kind, &listed(library), "browsing", |source| async move {
                    self.browsing(&source).await
                })
                .await?;
            let mut common = meta::common_browsing(all);
            common.filters.push(FilterPart::Sources);
            return Ok(common);
        }
        if let Some(peers) = self.federated(library.id.namespace(), &library.id) {
            return peers?.browsing(library).await;
        }
        let (server, local) = ids::library_local(&library.id);
        let local = Library {
            id: local,
            ..library.clone()
        };
        self.source(server, &library.id)?
            .catalog
            .browsing(&local)
            .await
            .map_err(|e| named(e, &local.id, &library.id))
    }

    async fn filter_values(&self, library: &Library) -> Result<ItemFilterValues, CatalogError> {
        if let Some(kind) = library.id.meta_kind() {
            let all = self
                .each_source(
                    kind,
                    &listed(library),
                    "filter values",
                    |source| async move { self.filter_values(&source).await },
                )
                .await?;
            let mut values = meta::union_values(all);
            values.filters.push(FilterPart::Sources);
            return Ok(values);
        }
        if let Some(peers) = self.federated(library.id.namespace(), &library.id) {
            return peers?.filter_values(library).await;
        }
        let (server, local) = ids::library_local(&library.id);
        let local = Library {
            id: local,
            ..library.clone()
        };
        self.source(server, &library.id)?
            .catalog
            .filter_values(&local)
            .await
            .map_err(|e| named(e, &local.id, &library.id))
    }

    async fn query_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        if library.meta_kind().is_some() {
            return self.meta_page(library, query, page).await;
        }
        if let Some(peers) = self.federated(library.namespace(), library) {
            return peers?.query_items(library, query, page).await;
        }
        let (server, local) = ids::library_local(library);
        let page = self
            .source(server, library)?
            .catalog
            .query_items(&local, query, page)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(ItemPage {
            items: page
                .items
                .into_iter()
                .map(|i| ids::item(server, i))
                .collect(),
            total: page.total,
            left_out: Vec::new(),
        })
    }

    async fn walk_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<Walk, CatalogError> {
        if library.meta_kind().is_some() {
            return Ok(self.meta_walk(library, query).await?.as_ref().clone());
        }
        if let Some(peers) = self.federated(library.namespace(), library) {
            return peers?.walk_items(library, query).await;
        }
        let (server, local) = ids::library_local(library);
        let walked = self
            .source(server, library)?
            .catalog
            .walk_items(&local, query)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(Walk::whole(
            walked
                .items
                .into_iter()
                .map(|l| Listed {
                    id: ids::media(server, l.id),
                    ..l
                })
                .collect(),
        ))
    }

    /// Each server's asked at once for its own; in the order asked.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "catalog.items_by_id",
        skip_all,
        fields(
            wanted = wanted.len(),
            servers = tracing::field::Empty,
            federated = tracing::field::Empty,
            found = tracing::field::Empty,
        )
    )]
    async fn items_by_id(&self, wanted: &[MediaId]) -> Result<Vec<Item>, CatalogError> {
        let mut by_server: Vec<(&str, Vec<MediaId>)> = Vec::new();
        let mut federated = Vec::new();
        for id in wanted {
            if id.namespace() == Namespace::Federated {
                federated.push(id.clone());
                continue;
            }
            let (server, local) = ids::media_local(id);
            match by_server.iter_mut().find(|(s, _)| *s == server) {
                Some((_, local_ids)) => local_ids.push(local),
                None => by_server.push((server, vec![local])),
            }
        }
        let span = tracing::Span::current();
        span.record("servers", by_server.len());
        span.record("federated", federated.len());
        let mut found: std::collections::HashMap<MediaId, Item> = std::collections::HashMap::new();
        if !federated.is_empty()
            && let Some(peers) = self.federated(Namespace::Federated, &"a paired server's item")
        {
            for item in peers?.items_by_id(&federated).await? {
                found.insert(item.id().clone(), item);
            }
        }
        let asked = by_server.into_iter().map(|(server, local_ids)| async move {
            let source = self.source(server, &server)?;
            let items = source.catalog.items_by_id(&local_ids).await?;
            Ok::<_, CatalogError>(
                items
                    .into_iter()
                    .map(|i| ids::item(server, i))
                    .collect::<Vec<_>>(),
            )
        });
        for items in futures_util::future::try_join_all(asked).await? {
            for item in items {
                found.insert(item.id().clone(), item);
            }
        }
        let items: Vec<Item> = wanted.iter().filter_map(|id| found.remove(id)).collect();
        span.record("found", items.len());
        Ok(items)
    }

    /// An album's tracks come in disc order (`in_album_order`), from Plex
    /// and from a paired server alike.
    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        let mut found = if let Some(peers) = self.federated(id.namespace(), id) {
            peers?.item(id).await?
        } else {
            let (server, local) = ids::media_local(id);
            let found = self
                .source(server, id)?
                .catalog
                .item(&local)
                .await
                .map_err(|e| named(e, &local, id))?;
            ids::item_with_children(server, found)
        };
        super::in_album_order(&mut found);
        Ok(found)
    }

    async fn numbered_episodes(
        &self,
        show: &MediaId,
    ) -> Result<(Vec<Item>, HashMap<MediaId, u32>), CatalogError> {
        if let Some(peers) = self.federated(show.namespace(), show) {
            return peers?.numbered_episodes(show).await;
        }
        let (server, local) = ids::media_local(show);
        let (episodes, numbers) = self
            .source(server, show)?
            .catalog
            .numbered_episodes(&local)
            .await
            .map_err(|e| named(e, &local, show))?;
        Ok((
            episodes.into_iter().map(|i| ids::item(server, i)).collect(),
            numbers
                .into_iter()
                .map(|(id, n)| (ids::media(server, id), n))
                .collect(),
        ))
    }

    async fn episodes(&self, show: &MediaId) -> Result<Vec<Item>, CatalogError> {
        if let Some(peers) = self.federated(show.namespace(), show) {
            return peers?.episodes(show).await;
        }
        let (server, local) = ids::media_local(show);
        let episodes = self
            .source(server, show)?
            .catalog
            .episodes(&local)
            .await
            .map_err(|e| named(e, &local, show))?;
        Ok(episodes.into_iter().map(|i| ids::item(server, i)).collect())
    }

    async fn tracks(&self, library: &LibraryId) -> Result<Vec<Item>, CatalogError> {
        if let Some(kind) = library.meta_kind() {
            let all = self
                .each_source(kind, &meta::SourceSel::All, "tracks", |source| async move {
                    self.tracks(&source.id).await
                })
                .await?;
            return Ok(all.into_iter().flatten().collect());
        }
        if let Some(peers) = self.federated(library.namespace(), library) {
            return peers?.tracks(library).await;
        }
        let (server, local) = ids::library_local(library);
        let tracks = self
            .source(server, library)?
            .catalog
            .tracks(&local)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(tracks.into_iter().map(|i| ids::item(server, i)).collect())
    }

    async fn external_ids(
        &self,
        id: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.external_ids(id).await;
        }
        let (server, local) = ids::media_local(id);
        self.source(server, id)?
            .catalog
            .external_ids(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }

    /// The first server that has it; a server that cannot say makes the
    /// whole answer "cannot say", unless another has it.
    async fn find_external(
        &self,
        kind: MediaKind,
        external_ids: &[spoolframe_types::ExternalId],
    ) -> Result<Option<MediaId>, CatalogError> {
        let ids = external_ids.to_vec();
        let answers = self
            .each(|plex| {
                let ids = ids.clone();
                async move { plex.find_guid(kind, &ids).await }
            })
            .await;
        let mut failed = None;
        for (source, answer) in answers {
            match answer {
                Ok(Some(id)) => return Ok(Some(ids::media(&source.id, id))),
                Ok(None) => {}
                Err(e) => failed = Some(e),
            }
        }
        failed.map_or(Ok(None), Err)
    }

    /// A paired server's item as the cache keeps it, with its reach; any
    /// other is here when Plex finds it.
    async fn item_kept(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            let (mut found, reach) = peers?.item_kept(id).await?;
            super::in_album_order(&mut found);
            return Ok((found, reach));
        }
        Ok((self.item(id).await?, Reach::Here))
    }

    /// A paired server's item as its cache gives it to a play; any other
    /// as [`Catalog::item_kept`] gives it.
    async fn item_to_play(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            let (mut found, reach) = peers?.item_to_play(id).await?;
            super::in_album_order(&mut found);
            return Ok((found, reach));
        }
        self.item_kept(id).await
    }

    /// The section Plex says the item is in, as the library it is here:
    /// none for a section that is not one.
    async fn library_of(&self, id: &MediaId) -> Result<Option<LibraryId>, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.library_of(id).await;
        }
        let (server, local) = ids::media_local(id);
        let Some(section) = self
            .source(server, id)?
            .catalog
            .section_of(&local)
            .await
            .map_err(|e| named(e, &local, id))?
        else {
            return Ok(None);
        };
        Ok(self.library_of_section(server, section))
    }

    async fn search(&self, query: &SearchQuery) -> Result<Found, CatalogError> {
        if let Some(library) = &query.library {
            if let Some(kind) = library.meta_kind() {
                let answers = self
                    .each_source(kind, &meta::SourceSel::All, "search", |source| async move {
                        let asked = SearchQuery {
                            library: Some(source.id),
                            ..query.clone()
                        };
                        self.search(&asked).await
                    })
                    .await?;
                return Ok(merge(query, answers));
            }
            if let Some(peers) = self.federated(library.namespace(), library) {
                return peers?.search(query).await;
            }
            let (server, local) = ids::library_local(library);
            let source = self.source(server, library)?;
            let asked = SearchQuery {
                library: Some(local.clone()),
                ..query.clone()
            };
            let found = source
                .catalog
                .find(&asked)
                .await
                .map_err(|e| named(e, &local, library))?;
            return Ok(ids::found(server, found));
        }
        let answers = self
            .each(|plex| {
                let query = query.clone();
                async move { plex.find(&query).await }
            })
            .await;
        let answers = Self::reachable("search", answers)?
            .into_iter()
            .map(|(source, found)| ids::found(&source.id, found))
            .collect();
        Ok(merge(query, answers))
    }

    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.person_items(id).await;
        }
        let (server, local) = ids::person_local(id);
        let items = self
            .source(server, id)?
            .catalog
            .person_items(&local)
            .await
            .map_err(|e| named(e, &local, id))?;
        Ok(items.into_iter().map(|i| ids::item(server, i)).collect())
    }

    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.media_path(id).await;
        }
        let (server, local) = ids::media_local(id);
        self.source(server, id)?
            .catalog
            .media_path(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }

    /// Each server's asked of its own; a paired server's items are not
    /// answered for here.
    async fn items_with_files(&self, ids: &[MediaId]) -> HashMap<MediaId, ItemFile> {
        let mut by_server: HashMap<&str, Vec<MediaId>> = HashMap::new();
        for id in ids {
            if self.federated(id.namespace(), id).is_none() {
                let (server, local) = ids::media_local(id);
                by_server.entry(server).or_default().push(local);
            }
        }
        let asking = by_server.into_iter().filter_map(|(server, local)| {
            let source = self.server(server)?;
            Some(async move {
                let found = source.catalog.items_with_files(&local).await;
                found.into_values().map(|file| {
                    let item = ids::item(server, file.item);
                    let readable = file.readable;
                    (item.id().clone(), ItemFile { item, readable })
                })
            })
        });
        futures_util::future::join_all(asking)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn preview_frames(&self, id: &MediaId) -> Result<Option<PreviewFrames>, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.preview_frames(id).await;
        }
        let (server, local) = ids::media_local(id);
        self.source(server, id)?
            .catalog
            .preview_frames(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }

    async fn recently_added(&self, limit: u32) -> Result<Vec<Item>, CatalogError> {
        let answers = self
            .each(|plex| async move { plex.recently_added_dated(limit).await })
            .await;
        let lists = Self::reachable("recently added", answers)?
            .into_iter()
            .map(|(source, items)| {
                items
                    .into_iter()
                    .map(|(at, i)| (at, ids::item(&source.id, i)))
                    .collect()
            })
            .collect();
        Ok(newest_first(
            lists,
            usize::try_from(limit).unwrap_or(usize::MAX),
        ))
    }

    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.artwork(id).await;
        }
        let (server, local) = ids::artwork_local(id);
        self.source(server, id)?
            .catalog
            .artwork(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }

    async fn authorize_artwork(&self, id: &ArtworkId) -> Result<(), CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            return peers?.authorize_artwork(id).await;
        }
        let (server, local) = ids::artwork_local(id);
        self.source(server, id)?
            .catalog
            .authorize_artwork(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }
}

/// The sources meta library `library` lists, as the client handler
/// scoped it: what its browsing and filter values are made of. None is
/// no source, so no values (Federated with no paired library of its
/// kind), never Home's.
fn listed(library: &Library) -> meta::SourceSel {
    meta::SourceSel::Only(library.sources.iter().map(|s| s.id.clone()).collect())
}

/// `row` from `server`, every ID in it naming that server.
fn row(server: &str, row: Row) -> Row {
    Row {
        item: ids::item(server, row.item),
        ..row
    }
}

fn rows(server: &str, rows: Vec<Row>) -> Vec<Row> {
    rows.into_iter().map(|r| row(server, r)).collect()
}

impl Composite {
    /// The library a Plex server's section is here: its configured one,
    /// or while none are chosen, the first server's under Plex's name.
    pub fn served_library(&self, server: &str, section: &str) -> Option<&Served> {
        self.libraries
            .as_deref()?
            .iter()
            .find(|l| l.server == server && l.section == section)
    }
}

/// An admin's look into each library, at the Plex server its ID names
/// (P3-16).
#[async_trait]
impl Inspect for Composite {
    async fn browse(&self, library: &LibraryId, query: &Browse) -> Result<RowPage, CatalogError> {
        let (server, local) = ids::library_local(library);
        let page = self
            .source(server, library)?
            .catalog
            .browse(&local, query)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(RowPage {
            rows: rows(server, page.rows),
            total: page.total,
        })
    }

    async fn count(&self, library: &LibraryId, kind: MediaKind) -> Result<u32, CatalogError> {
        let (server, local) = ids::library_local(library);
        self.source(server, library)?
            .catalog
            .count(&local, kind)
            .await
            .map_err(|e| named(e, &local, library))
    }

    async fn rows_by_id(&self, ids: &[MediaId]) -> Result<Vec<Row>, CatalogError> {
        // Each server's asked of together, then all in the order asked.
        let mut by_server: Vec<(&str, Vec<MediaId>)> = Vec::new();
        for id in ids {
            let (server, local) = ids::media_local(id);
            match by_server.iter_mut().find(|(s, _)| *s == server) {
                Some((_, locals)) => locals.push(local),
                None => by_server.push((server, vec![local])),
            }
        }
        let mut found: std::collections::HashMap<MediaId, Row> =
            std::collections::HashMap::with_capacity(ids.len());
        for (server, locals) in by_server {
            let Some(first) = locals.first() else {
                continue;
            };
            let got = self
                .source(server, first)?
                .catalog
                .rows_by_id(&locals)
                .await?;
            for r in rows(server, got) {
                found.insert(r.item.id().clone(), r);
            }
        }
        Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
    }

    async fn child_rows(&self, id: &MediaId) -> Result<Vec<Row>, CatalogError> {
        let (server, local) = ids::media_local(id);
        let found = self
            .source(server, id)?
            .catalog
            .child_rows(&local)
            .await
            .map_err(|e| named(e, &local, id))?;
        let mut rows = rows(server, found);
        if id.kind() == MediaKind::Album {
            super::sort_rows(&mut rows);
        }
        Ok(rows)
    }

    /// A paired server's item (P8-02) as its cache has it: no files, no
    /// match, no folders, which are its origin's, and its children as
    /// rows with nothing but the item.
    async fn inspect(&self, id: &MediaId) -> Result<Inspected, CatalogError> {
        if let Some(peers) = self.federated(id.namespace(), id) {
            let peers = peers?;
            // Sorted by `item`, so the rows below agree.
            let found = self.item(id).await?;
            let children = found
                .children
                .iter()
                .map(|item| Row {
                    item: item.clone(),
                    guid: None,
                    agents: Vec::new(),
                    added_at: None,
                    updated_at: None,
                    children: None,
                    leaves: None,
                    files: Vec::new(),
                })
                .collect();
            return Ok(Inspected {
                library: peers.library_of(id).await?,
                found,
                ancestors: Vec::new(),
                guid: None,
                added_at: None,
                updated_at: None,
                folders: Vec::new(),
                versions: Vec::new(),
                children,
            });
        }
        let (server, local) = ids::media_local(id);
        let seen = self
            .source(server, id)?
            .catalog
            .inspect(&local)
            .await
            .map_err(|e| named(e, &local, id))?;
        let mut found = ids::item_with_children(server, seen.found);
        let mut children = rows(server, seen.children);
        if matches!(found.item, Item::Album(_)) {
            super::in_album_order(&mut found);
            super::sort_rows(&mut children);
        }
        Ok(Inspected {
            found,
            library: seen.library.map(|l| ids::library(server, l)),
            ancestors: seen
                .ancestors
                .into_iter()
                .map(|(id, title)| (ids::media(server, id), title))
                .collect(),
            children,
            ..seen
        })
    }

    async fn check_library(&self, library: &LibraryId) -> Result<LibraryCheck, CatalogError> {
        let (server, local) = ids::library_local(library);
        let check = self
            .source(server, library)?
            .catalog
            .check_library(&local)
            .await
            .map_err(|e| named(e, &local, library))?;
        Ok(LibraryCheck {
            ok: check.ok,
            missing: check
                .missing
                .into_iter()
                .map(|m| MissingFile {
                    row: row(server, m.row),
                    file: m.file,
                })
                .collect(),
        })
    }

    async fn backend_link(&self, id: &MediaId) -> Result<Option<String>, CatalogError> {
        let (server, local) = ids::media_local(id);
        self.source(server, id)?
            .catalog
            .backend_link(&local)
            .await
            .map_err(|e| named(e, &local, id))
    }
}

/// What kind of source a meta library's source is, as its span says
/// (`plex`, `federated`): never which one.
fn source_kind(id: &LibraryId) -> &'static str {
    match id.namespace() {
        Namespace::Federated => "federated",
        _ => "plex",
    }
}

/// How a source's call went, as its span says: `ok`, `unreachable` (left
/// out of a meta library) or `err`.
fn outcome<T>(answer: &Result<T, CatalogError>) -> &'static str {
    match answer {
        Ok(_) => "ok",
        Err(CatalogError::Unreachable { .. }) => "unreachable",
        Err(_) => "err",
    }
}

#[cfg(test)]
mod meta_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_types::{Movie, PlaybackState, SearchKind};

    fn movie(key: &str) -> Item {
        Item::Movie(Movie {
            merge: Default::default(),
            id: format!("plex:movie:{key}").parse().unwrap(),
            title: key.into(),
            year: None,
            release_date: None,
            summary: None,
            content_rating: None,
            duration: None,
            cast: Vec::new(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    fn keys(items: &[Item]) -> Vec<String> {
        items.iter().map(|i| i.id().key().to_owned()).collect()
    }

    /// A second server's items are asked of it under its own keys, and
    /// come back under Spoolframe's; a paired server's are left alone.
    #[tokio::test]
    async fn many_items_are_asked_of_the_server_each_is_on() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let track = |key: &str| {
            serde_json::json!({ "MediaContainer": { "Metadata": [{
                "ratingKey": key,
                "key": format!("/library/metadata/{key}"),
                "type": "track",
                "title": "A",
                "parentRatingKey": "20",
                "grandparentRatingKey": "10",
                "Media": [{ "Part": [{ "file": "/nowhere.flac" }] }],
            }]}})
        };
        let source = async |id: &str, key: &str| {
            let server = MockServer::start().await;
            Mock::given(path(format!("/library/metadata/{key}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(track(key)))
                .expect(1)
                .mount(&server)
                .await;
            let catalog = PlexCatalog::new(server.uri().parse().unwrap(), None).unwrap();
            let source = PlexSource {
                id: id.into(),
                name: id.into(),
                catalog: Arc::new(catalog),
                named: true,
            };
            (server, source)
        };
        let (_first, one) = source(FIRST_PLEX_SERVER, "1").await;
        let (_second, two) = source("two", "2").await;
        let composite = Composite::new(vec![one, two], None);
        let first: MediaId = "plex:track:1".parse().unwrap();
        let second = ids::media("two", "plex:track:2".parse().unwrap());
        let found = composite
            .items_with_files(&[first.clone(), second.clone()])
            .await;
        assert_eq!(found.len(), 2);
        assert_eq!(found[&first].item.id(), &first);
        assert_eq!(found[&second].item.id(), &second);
    }

    /// P9-12: a composite without a source lists the others only, and
    /// does not serve that source's items, while it serves the rest.
    #[tokio::test]
    async fn a_hidden_source_is_neither_listed_nor_served() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let server = MockServer::start().await;
        for (key, section) in [("11", "1"), ("22", "2")] {
            Mock::given(path(format!("/library/metadata/{key}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "MediaContainer": { "Metadata": [{
                        "ratingKey": key,
                        "key": format!("/library/metadata/{key}"),
                        "type": "movie",
                        "title": "A",
                        "librarySectionID": section,
                    }]}
                })))
                .mount(&server)
                .await;
        }
        let served = |section: &str| Served {
            library: Library {
                id: format!("plex:{section}").parse().unwrap(),
                title: section.into(),
                kind: spoolframe_types::LibraryKind::Movies,
                server: None,
                sources: Vec::new(),
            },
            server: FIRST_PLEX_SERVER.into(),
            section: section.into(),
            sync: SyncDirection::Off,
        };
        let catalog = PlexCatalog::new(server.uri().parse().unwrap(), None)
            .unwrap()
            .serving(Some(["1".into(), "2".into()].into()));
        let composite = Composite::new(
            vec![PlexSource {
                id: FIRST_PLEX_SERVER.into(),
                name: "Tower".into(),
                catalog: Arc::new(catalog),
                named: true,
            }],
            Some(vec![served("1"), served("2")]),
        );
        let hidden: BTreeSet<LibraryId> = ["plex:2".parse().unwrap()].into();
        let narrowed = composite.without(&hidden);
        let listed: Vec<String> = narrowed
            .libraries()
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.id.to_string())
            .collect();
        assert_eq!(listed, ["plex:1"]);
        let shown: MediaId = "plex:movie:11".parse().unwrap();
        let held: MediaId = "plex:movie:22".parse().unwrap();
        assert!(narrowed.item(&shown).await.is_ok());
        assert!(matches!(
            narrowed.item(&held).await,
            Err(CatalogError::NotServed(_))
        ));
        // The whole composite still serves both.
        assert!(composite.item(&held).await.is_ok());
    }

    #[test]
    fn search_takes_each_kind_from_each_server_in_turn_and_sums_totals() {
        let found = |items: Vec<Item>, total| {
            Found::of(vec![
                FoundGroup::empty(SearchKind::Shows),
                FoundGroup {
                    items,
                    total,
                    ..FoundGroup::empty(SearchKind::Movies)
                },
            ])
        };
        let query = SearchQuery {
            text: "a".into(),
            year: None,
            kinds: vec![SearchKind::Movies, SearchKind::Shows],
            library: None,
            limit: 3,
        };
        let a = found(vec![movie("1"), movie("2"), movie("3")], 30);
        let b = found(vec![movie("b:1")], 1);
        let merged = merge(&query, vec![a, b]);
        let kinds: Vec<_> = merged.groups.iter().map(|g| g.kind).collect();
        assert_eq!(kinds, [SearchKind::Movies, SearchKind::Shows]);
        assert_eq!(keys(&merged.groups[0].items), ["1", "b:1", "2"]);
        assert_eq!(merged.groups[0].total, 31);
    }

    #[test]
    fn recently_added_is_newest_first_across_servers() {
        let a = vec![(Some(30), movie("1")), (Some(10), movie("2"))];
        let b = vec![(Some(20), movie("b:1")), (None, movie("b:2"))];
        assert_eq!(
            keys(&newest_first(vec![a, b], 10)),
            ["1", "b:1", "2", "b:2"]
        );
        assert_eq!(
            keys(&newest_first(
                vec![vec![(Some(1), movie("1"))], vec![(Some(2), movie("b:1"))]],
                1
            )),
            ["b:1"]
        );
    }
}
