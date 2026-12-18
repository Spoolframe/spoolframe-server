//! The sharing server's side of replication (P8-02): what it answers a
//! pair's `Libraries`, `Sync` and `Artwork` with.
//!
//! There is no poller here. A sync walks the library through the catalog
//! when the pair asks, and diffs it
//! against what this server last gave that pair ([`crate::store::federation_sync`]).
//! A library not shared with the pair, or no longer served, is refused as
//! not shared, and the pair drops its cache of it.
//!
//! The walks kept between syncs are tagged with what they read (RFC-007):
//! a library's walk with its section, a show's or artist's with the item
//! and what is under it. One stamped before Plex's events say a tag
//! changed is walked again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use spoolframe_catalog::{CatalogError, Facts, Page};
use spoolframe_federation::{Chunked, Shares, SyncAnswer, Unshared};
use spoolframe_plex::{Changes, Stamped, Tag};
use spoolframe_protocol::ServerId;
use spoolframe_protocol::federation::{
    AssertUser, AssertionRefused, RemoteItem, RemoteLibraryKind, SharedLibrary,
    SubtitleDownloadAsk, SubtitleRemovalAsk, SubtitleSearchAsk, SyncLibrary, SyncMode,
    TokenGranted,
};
use spoolframe_types::{
    ArtworkId, Item, Library, LibraryId, LibraryKind, SubtitleDownloaded, SubtitleSearch,
};
use uuid::Uuid;

use super::items::remote;
use super::stats::{Answered, PeerRequest};
use super::{Federation, Limits};
use crate::auth::{Bucket, TokenBucket};
use crate::keyed_locks::KeyedLocks;
use crate::store::StoreError;
use crate::store::federation::PeerRecord;
use crate::store::federation_sync::{Kept, KeptIds, SentItem};

/// How many top-level items a walk asks the catalog for at once.
const WALK_PAGE: u32 = 200;

/// Each pair's images: a first sync fetches every poster, so a burst of
/// [`Limits::artwork_burst`], then a hundred a second.
const ARTWORK_REFILL: Duration = Duration::from_millis(10);

/// Each pair's assertions: one per play its users start, a burst of
/// [`Limits::assertion_burst`], then one a second.
const ASSERTION_REFILL: Duration = Duration::from_secs(1);

/// Each pair's subtitle searches and downloads (P8-07): each asks a
/// subtitle site with this server's key, so a burst of
/// [`Limits::subtitle_burst`], then one every ten seconds.
const SUBTITLE_REFILL: Duration = Duration::from_secs(10);

/// Each pair's dear answers (M8-02, Z8-02): a sync naming no cursor this
/// server keeps is answered with the whole library, and one naming a
/// cursor kept but older than the last it was given with everything
/// since, its state written whole again; a pair could ask for either
/// again and again. A pair's first syncs, a cache it lost, or a reply it
/// lost, take a burst of sixteen; then one every ten minutes. A sync
/// naming the cursor it was given last is not held to it.
const SNAPSHOTS: Bucket = Bucket {
    capacity: 16,
    refill_every: Duration::from_secs(600),
};

/// How long a show's or an artist's walk is reused while its listing
/// says the same: a sync walks a library every hour, and walking every
/// show's seasons and episodes and every artist's albums each time is
/// most of the Plex reads a paired server costs. An edit to one episode
/// or one track may not change its show's or artist's listing, so it
/// reaches the pairs within this age at the latest. Plex's events
/// (RFC-007) drop a show's walk as soon as it or what is under it
/// changes, so this is only a backstop for an event missed. The longest
/// any cache that follows Plex's changes may keep an entry.
const BRANCH_KEPT_FOR: Duration = spoolframe_plex::changes::LONGEST_KEPT;

/// How long a kept show's or artist's walk is reused while its Plex
/// server's event stream is down (RFC-007: today's limits): a change then
/// drops nothing, so a walk is reused no longer than the replies it was
/// built from are used as they are.
const BRANCH_KEPT_WHILE_DOWN: Duration = crate::catalog::replies::KEPT_FOR;

/// What a library's listing says of a show or an artist: walked again
/// when any of it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Listing {
    /// The hash of the item as its listing has it, as [`Federation::leaf`]
    /// keeps.
    shallow: String,
    /// When the catalog last changed it.
    updated_at: Option<i64>,
    /// How many episodes or tracks it has.
    leaves: Option<u32>,
}

/// A show or an artist walked, with all below it, as sent, and what its
/// listing said then. Kept stamped as its walk began.
#[derive(Debug, Clone)]
struct Branch {
    listing: Listing,
    items: Arc<[RemoteItem]>,
}

/// The external ids a walk knows: those kept, by item, with the hash of
/// the rest of it then; and those it read anew.
struct Ids {
    /// The library walked.
    library: LibraryId,
    kept: HashMap<String, Kept>,
    read: Vec<KeptIds>,
}

/// What a film's own record says beyond its listing, kept with its
/// external ids: every genre (a listing has the first few) and its
/// dynamic range (a listing has no streams).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Details {
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    dynamic_range: Option<spoolframe_types::DynamicRange>,
}

/// A library's items, walked: shared by the pairs it answers. Its kept
/// shows and artists are each a chunk of their own, shared with the
/// branches kept ([`Branch`]).
type Walk = Arc<Chunked>;

/// What paces the pairs' asks (H2): one walk of a library at a time, kept
/// for [`Limits::walk_reuse`]; one sync per pair and library at a time;
/// and each pair's images and assertions, by token bucket. The limits are
/// [`Federation::limits`]'s, read as each ask comes.
#[derive(Debug, Default)]
pub(crate) struct Answering {
    /// Held while a library is walked, by library.
    walking: KeyedLocks,
    /// Each library's last walk, when it was made, and when it began on
    /// the changes' counter.
    walks: parking_lot::Mutex<HashMap<LibraryId, Stamped<Walk>>>,
    /// Each library's shows and artists as last walked, by library, then
    /// by item: reused while its listing says the same, for up to
    /// [`BRANCH_KEPT_FOR`]. Kept in memory only: a restart walks each
    /// library whole once.
    branches: parking_lot::Mutex<HashMap<LibraryId, HashMap<String, Stamped<Branch>>>>,
    /// Held while a pair's sync of a library is answered, by pair and
    /// library: its kept state is read and written by one at a time.
    syncing: KeyedLocks,
    /// Each pair's buckets, by its server id: images, then assertions,
    /// with the sizes they were made at.
    asks: parking_lot::Mutex<HashMap<String, Arc<PairBuckets>>>,
    /// What changed in Plex, which the kept walks are checked against.
    changes: Arc<Changes>,
}

/// A pair's buckets, and what they were made as: a change of a burst
/// makes them again, full.
#[derive(Debug)]
struct PairBuckets {
    made: (Bucket, Bucket, Bucket),
    artwork: TokenBucket,
    assertions: TokenBucket,
    subtitles: TokenBucket,
    snapshots: TokenBucket,
}

/// The buckets `limits` make a pair's: images, assertions, then subtitle
/// asks.
fn buckets(limits: &Limits) -> (Bucket, Bucket, Bucket) {
    (
        Bucket {
            capacity: limits.artwork_burst,
            refill_every: ARTWORK_REFILL,
        },
        Bucket {
            capacity: limits.assertion_burst,
            refill_every: ASSERTION_REFILL,
        },
        Bucket {
            capacity: limits.subtitle_burst,
            refill_every: SUBTITLE_REFILL,
        },
    )
}

/// A pair's buckets as `made`, full.
fn fresh(made: (Bucket, Bucket, Bucket)) -> Arc<PairBuckets> {
    Arc::new(PairBuckets {
        made,
        artwork: TokenBucket::new(made.0),
        assertions: TokenBucket::new(made.1),
        subtitles: TokenBucket::new(made.2),
        snapshots: TokenBucket::new(SNAPSHOTS),
    })
}

/// What a pair asks that is paced by bucket.
#[derive(Debug, Clone, Copy)]
pub(super) enum Ask {
    Artwork,
    Assertion,
    /// A subtitle search or download (P8-07).
    Subtitles,
    /// A sync answered with the whole library (M8-02).
    Snapshot,
}

impl Answering {
    /// Whether pair `peer` may ask `ask` now, under `limits`. Its buckets
    /// are made again, full, when a burst changed.
    pub(super) fn allowed(&self, peer: &str, ask: Ask, limits: &Limits) -> bool {
        let made = buckets(limits);
        // Taken under the map's lock: the tick's pruning never lets a
        // bucket go between its lookup and the take, which would give the
        // pair a full one again (the fourth Codex pass on G8-05).
        let mut asks = self.asks.lock();
        let buckets = asks.entry(peer.to_owned()).or_insert_with(|| fresh(made));
        if buckets.made != made {
            *buckets = fresh(made);
        }
        Self::bucket(buckets, ask).take(Instant::now()).is_ok()
    }

    /// Give pair `peer` back the token its `ask` took in [`allowed`], for
    /// an ask that was then not answered. A pair whose buckets are gone
    /// (full again, pruned) has nothing to get back.
    ///
    /// [`allowed`]: Answering::allowed
    fn give_back(&self, peer: &str, ask: Ask) {
        if let Some(buckets) = self.asks.lock().get(peer) {
            Self::bucket(buckets, ask).give_back();
        }
    }

    fn bucket(buckets: &PairBuckets, ask: Ask) -> &TokenBucket {
        match ask {
            Ask::Artwork => &buckets.artwork,
            Ask::Assertion => &buckets.assertions,
            Ask::Subtitles => &buckets.subtitles,
            Ask::Snapshot => &buckets.snapshots,
        }
    }

    /// Its kept walks go out of date as `changes` says.
    pub(super) fn follow(&mut self, changes: Arc<Changes>) {
        self.changes = changes;
    }

    /// The walk of `library` made within `reuse`, if there is one and its
    /// section did not change since it began.
    fn reused(&self, library: &LibraryId, reuse: Duration) -> Option<Walk> {
        let tags = crate::catalog::meta::section_tags(library);
        self.walks
            .lock()
            .get(library)
            .filter(|walk| walk.usable(&self.changes, &tags, reuse))
            .map(|walk| walk.value.clone())
    }

    /// Let the walks past `reuse` go: at each replica tick, so one of a
    /// library no pair asks for again is not held.
    pub(super) fn prune_walks(&self, reuse: Duration) {
        self.walks
            .lock()
            .retain(|_, walk| walk.at.elapsed() < reuse);
    }

    /// The show or artist `item` of `library` as walked, if it is not
    /// older than [`BRANCH_KEPT_FOR`] at `now` ([`BRANCH_KEPT_WHILE_DOWN`]
    /// while its Plex server's event stream is not up), its listing still
    /// says `listing`, and neither it nor anything under it changed in
    /// Plex since it was walked.
    fn branch(
        &self,
        library: &LibraryId,
        item: &str,
        listing: &Listing,
        now: Instant,
    ) -> Option<Stamped<Branch>> {
        let tags = branch_tags(item);
        let kept_for = match tags.iter().find_map(|tag| match tag {
            Tag::Server(server) => Some(server),
            _ => None,
        }) {
            Some(server) if self.changes.following(server) => BRANCH_KEPT_FOR,
            _ => BRANCH_KEPT_WHILE_DOWN,
        };
        self.branches
            .lock()
            .get(library)?
            .get(item)
            .filter(|b| {
                b.value.listing == *listing && b.usable_at(&self.changes, &tags, now, kept_for)
            })
            .cloned()
    }

    /// Keep `walked` as `library`'s shows and artists; then, past `most`
    /// items kept across every library, let go of those walked longest
    /// ago until within it. A branch let go is walked again when asked.
    fn keep_branches(
        &self,
        library: &LibraryId,
        walked: HashMap<String, Stamped<Branch>>,
        most: usize,
    ) {
        let mut branches = self.branches.lock();
        branches.insert(library.clone(), walked);
        let size = |b: &Stamped<Branch>| b.value.items.len();
        let mut kept: usize = branches.values().flat_map(|b| b.values()).map(size).sum();
        if kept <= most {
            return;
        }
        let mut oldest: Vec<(Instant, LibraryId, String, usize)> = branches
            .iter()
            .flat_map(|(library, items)| {
                items
                    .iter()
                    .map(move |(id, b)| (b.at, library.clone(), id.clone(), size(b)))
            })
            .collect();
        oldest.sort_by_key(|(at, ..)| *at);
        for (_, library, id, items) in oldest {
            if kept <= most {
                break;
            }
            if let Some(of) = branches.get_mut(&library) {
                of.remove(&id);
            }
            kept -= items;
        }
        branches.retain(|_, items| !items.is_empty());
    }

    /// Let go the libraries whose every kept show and artist is past
    /// [`BRANCH_KEPT_FOR`] at `now`: their next walk reads them all
    /// again anyway, and a library no pair syncs any more holds none.
    pub(super) fn prune_branches(&self, now: Instant) {
        self.branches.lock().retain(|_, items| {
            items
                .values()
                .any(|b| now.saturating_duration_since(b.at) < BRANCH_KEPT_FOR)
        });
    }

    /// Let the pairs' buckets that are full again go, at the same tick: a
    /// full one is what a pair's next ask would make anew, so nothing is
    /// lost, and a pair unpaired leaves none behind (G8-05).
    pub(super) fn prune_asks(&self, now: Instant) {
        self.asks.lock().retain(|_, b| {
            ![&b.artwork, &b.assertions, &b.subtitles, &b.snapshots]
                .iter()
                .all(|bucket| bucket.full(now))
        });
    }
}

/// What a show's or artist's walk reads: the item, what is under it (an
/// episode's or an album's event names its show or artist by the items
/// kept, [`spoolframe_plex::events::Parents`]) and its server. Not its
/// section, which Plex's idle rescans would drop it with every half
/// hour: its listing ([`Listing`]) is checked first, and covers an event
/// missed too.
fn branch_tags(item: &str) -> Vec<Tag> {
    let Ok(id) = item.parse::<spoolframe_types::MediaId>() else {
        return Vec::new();
    };
    if id.namespace() != spoolframe_types::Namespace::Plex {
        return Vec::new();
    }
    let (server, local) = crate::catalog::ids::media_local(&id);
    vec![
        Tag::item(server, local.key()),
        Tag::children(server, local.key()),
        Tag::server(server),
    ]
}

fn library_kind(kind: LibraryKind) -> RemoteLibraryKind {
    match kind {
        LibraryKind::Movies => RemoteLibraryKind::Movies,
        LibraryKind::Shows => RemoteLibraryKind::Shows,
        LibraryKind::Music => RemoteLibraryKind::Music,
    }
}

fn unavailable(what: &str, e: impl std::fmt::Display) -> Unshared {
    tracing::warn!(error = %e, "cannot answer a paired server's {what}");
    Unshared::Unavailable
}

/// How a request answered with `result` went, for the metrics.
fn unshared_as<T>(result: &Result<T, Unshared>) -> Answered {
    match result {
        Ok(_) => Answered::Ok,
        Err(Unshared::NotShared | Unshared::NotFound) => Answered::Refused,
        Err(Unshared::Unavailable) => Answered::Unavailable,
    }
}

/// An assertion's answer, for the metrics.
fn asserted_as<T>(result: &Result<T, AssertionRefused>) -> Answered {
    match result {
        Ok(_) => Answered::Ok,
        Err(AssertionRefused::Unavailable) => Answered::Unavailable,
        Err(_) => Answered::Refused,
    }
}

/// A subtitle ask's answer, for the metrics: the client protocol's
/// refusals that mean "not now" are the pace's, the rest refusals.
fn protocol_as<T>(result: &Result<T, spoolframe_protocol::Error>) -> Answered {
    use spoolframe_protocol::Error;
    match result {
        Ok(_) => Answered::Ok,
        Err(Error::RateLimited { .. } | Error::Unavailable { .. } | Error::Busy) => {
            Answered::Unavailable
        }
        Err(_) => Answered::Refused,
    }
}

impl Federation {
    /// A pair's `request` answered as `answered`: counted, and the
    /// `federation answer` span's outcome.
    fn answered(&self, request: PeerRequest, answered: Answered) {
        self.stats.answered(request, answered);
        tracing::Span::current().record("outcome", answered.as_str());
    }
}

impl Federation {
    /// The live pair pinned under `server_id`, at `endpoint`: a
    /// connection's standing said so when it said hello, and it may have
    /// been unpaired, or moved to another key, since (X8-01). A request
    /// from a key that is no longer the pair's is refused as not shared,
    /// as one from no pair is: the pin is the key's proof, read for each
    /// request.
    async fn pair(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
    ) -> Result<PeerRecord, Unshared> {
        self.live_pair_at(server_id, endpoint)
            .await
            .map_err(|e| unavailable("request", e))?
            .ok_or(Unshared::NotShared)
    }

    /// The live pair pinned under `server_id`, if it is pinned to
    /// `endpoint` now: what a request from that key is answered as.
    pub(super) async fn live_pair_at(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
    ) -> Result<Option<PeerRecord>, StoreError> {
        self.pair_at(server_id, &crate::identity::endpoint_key(&endpoint))
            .await
    }

    /// Library `id`, if it is shared with `peer` and served now.
    ///
    /// `id` is the pair's text: one that is not a library id was never
    /// shared, and is answered as any library not shared.
    async fn shared_library(&self, peer: &PeerRecord, id: &str) -> Result<Library, Unshared> {
        let Ok(id) = id.parse::<LibraryId>() else {
            return Err(Unshared::NotShared);
        };
        self.granted(&peer.id, &id)
            .await
            .map_err(|e| unavailable("sync", e))?
            .ok_or(Unshared::NotShared)
    }

    /// `library` walked, or its walk made within the reuse: one walk at a
    /// time per library, for every pair.
    async fn walked(&self, library: &LibraryId) -> Result<Walk, CatalogError> {
        let _walking = self.answering.walking.lock(&library.to_string()).await;
        if let Some(walk) = self.answering.reused(library, self.limits().walk_reuse) {
            return Ok(walk);
        }
        // Its age counts from its start, as its stamp does: never kept
        // past what a change is remembered.
        let (at, began) = (Instant::now(), self.answering.changes.stamp());
        let walk = Arc::new(self.walk_chunks(library, at).await?);
        self.answering
            .walks
            .lock()
            .insert(library.clone(), Stamped::new(at, began, walk.clone()));
        Ok(walk)
    }

    /// [`Federation::walk_chunks`] now, as one list: for tests.
    #[cfg(test)]
    async fn walk(&self, library: &LibraryId) -> Result<Vec<RemoteItem>, CatalogError> {
        self.walk_at(library, Instant::now()).await
    }

    /// [`Federation::walk_chunks`] at `now`, as one list: for tests.
    #[cfg(test)]
    async fn walk_at(
        &self,
        library: &LibraryId,
        now: Instant,
    ) -> Result<Vec<RemoteItem>, CatalogError> {
        Ok(self
            .walk_chunks(library, now)
            .await?
            .iter()
            .cloned()
            .collect())
    }

    /// Every item of `library` as federation/1 carries it: its top-level
    /// items, a show's seasons and episodes, an artist's albums and their
    /// tracks. `now` is what a kept show's or artist's age is judged by.
    async fn walk_chunks(
        &self,
        library: &LibraryId,
        now: Instant,
    ) -> Result<Chunked, CatalogError> {
        // The external ids kept, read once for the walk; those read anew
        // are kept at its end, together.
        let mut ids = Ids {
            library: library.clone(),
            kept: self
                .store()
                .external_ids_of(library)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "cannot read the kept external ids");
                    HashMap::new()
                }),
            read: Vec::new(),
        };
        let walked = self.walk_with(library, &mut ids, now).await;
        if let Err(e) = self.store().keep_all_external_ids(&ids.read).await {
            tracing::warn!(error = %e, "cannot keep the external ids read");
        }
        walked
    }

    async fn walk_with(
        &self,
        library: &LibraryId,
        ids: &mut Ids,
        now: Instant,
    ) -> Result<Chunked, CatalogError> {
        // The top of the library, with what its listing says of each to
        // sort and filter by.
        let mut top = Vec::new();
        loop {
            let (page, facts) = self
                .catalog
                .items_with_facts(
                    library,
                    Page {
                        offset: u32::try_from(top.len()).unwrap_or(u32::MAX),
                        limit: WALK_PAGE,
                    },
                )
                .await?;
            let got = page.items.len();
            let mut facts = facts.into_iter();
            top.extend(
                page.items
                    .into_iter()
                    .map(|item| (item, facts.next().unwrap_or_default())),
            );
            if got == 0 || top.len() >= page.total as usize {
                break;
            }
        }
        // Each kept show or artist is shared as its own chunk; the items
        // between them are a chunk each run.
        let mut walked = Chunked::new();
        let mut leaves = Vec::new();
        // The shows and artists of this walk, kept for the next: those no
        // longer listed are not, so the map holds what the library has.
        let mut branches = HashMap::new();
        for (item, facts) in top {
            if !matches!(item, Item::Show(_) | Item::Artist(_)) {
                leaves.push(self.leaf(&item, &facts, ids).await?);
                continue;
            }
            let id = item.id().to_string();
            let listing = Listing {
                shallow: remote(&item, Vec::new(), &facts).hash,
                updated_at: facts.updated_at,
                leaves: facts.leaves,
            };
            let branch = match self.answering.branch(&ids.library, &id, &listing, now) {
                Some(branch) => branch,
                None => {
                    let stamp = self.answering.changes.stamp();
                    // Kept for hours: built from no reply answered stale.
                    let read = crate::catalog::replies::fresh_only(self.branch(&item, &facts, ids));
                    let branch = Branch {
                        items: read.await?.into(),
                        listing,
                    };
                    Stamped::new(now, stamp, branch)
                }
            };
            walked.push(std::mem::take(&mut leaves).into());
            walked.push(branch.value.items.clone());
            branches.insert(id, branch);
        }
        walked.push(leaves.into());
        self.answering
            .keep_branches(&ids.library, branches, self.limits().branch_items);
        Ok(walked)
    }

    /// Show or artist `item`, listed with `facts`, read whole: its own
    /// record, a show's seasons and episodes, an artist's albums and their
    /// tracks.
    async fn branch(
        &self,
        item: &Item,
        facts: &Facts,
        ids: &mut Ids,
    ) -> Result<Vec<RemoteItem>, CatalogError> {
        let none = Facts::default();
        let mut walked = Vec::new();
        if let Item::Show(_) = item {
            let show = self.catalog.item(item.id()).await?;
            walked.push(remote(&show.item, show.external_ids, facts));
            for season in show.children {
                walked.push(remote(&season, Vec::new(), &none));
            }
            for episode in self.catalog.episodes(item.id()).await? {
                walked.push(self.leaf(&episode, &none, ids).await?);
            }
        } else {
            let artist = self.catalog.item(item.id()).await?;
            walked.push(remote(&artist.item, artist.external_ids, facts));
            for album in artist.children {
                let album = self.catalog.item(album.id()).await?;
                walked.push(remote(&album.item, album.external_ids, &none));
                for track in album.children {
                    walked.push(self.leaf(&track, &none, ids).await?);
                }
            }
        }
        Ok(walked)
    }

    /// A film, episode or track as sent, with its external ids: the ones
    /// kept while the rest of it is unchanged, else the catalog's now. A
    /// listing has none, and asking for each at every sync would cost a
    /// request per item. A film's own record also says what its listing
    /// does not (every genre, its dynamic range), read and kept with them;
    /// one kept from before that is read once more.
    async fn leaf(
        &self,
        item: &Item,
        listed: &Facts,
        ids: &mut Ids,
    ) -> Result<RemoteItem, CatalogError> {
        let film = matches!(item, Item::Movie(_));
        let id = item.id().to_string();
        let shallow = remote(item, Vec::new(), listed).hash;
        let kept = ids
            .kept
            .get(&id)
            .filter(|(was, _, details)| *was == shallow && (!film || details.is_some()));
        let (external_ids, details) = match kept {
            Some((_, kept, details)) => (
                kept.clone(),
                details
                    .as_deref()
                    .and_then(|d| serde_json::from_str::<Details>(d).ok())
                    .unwrap_or_default(),
            ),
            None if film => {
                let (read, record) = self.catalog.details(item.id()).await?;
                let details = Details {
                    genres: record.genres,
                    dynamic_range: record.dynamic_range,
                };
                ids.read.push(KeptIds {
                    item: id,
                    library: ids.library.clone(),
                    shallow,
                    external_ids: read.clone(),
                    details: Some(serde_json::to_string(&details).expect("details serialize")),
                });
                (read, details)
            }
            None => {
                let read = self.catalog.external_ids(item.id()).await?;
                ids.read.push(KeptIds {
                    item: id,
                    library: ids.library.clone(),
                    shallow,
                    external_ids: read.clone(),
                    details: None,
                });
                (read, Details::default())
            }
        };
        let facts = Facts {
            genres: if details.genres.is_empty() {
                listed.genres.clone()
            } else {
                details.genres
            },
            dynamic_range: details.dynamic_range.or(listed.dynamic_range),
            ..listed.clone()
        };
        Ok(remote(item, external_ids, &facts))
    }

    /// Answer pair `peer`'s `sync` of `library`, walked as `walked`: what
    /// changed since its cursor's state `base`, or the whole library for
    /// a cursor not kept, and keep what is sent.
    async fn diff(
        &self,
        peer: &PeerRecord,
        library: &LibraryId,
        sync: &SyncLibrary,
        base: Option<HashMap<String, String>>,
        walked: &Walk,
    ) -> Result<SyncAnswer, StoreError> {
        let store = self.store();
        let since = base.as_ref().and(sync.since.as_deref());
        let sent: Vec<SentItem> = walked
            .iter()
            .map(|item| SentItem {
                item: item.id.clone(),
                hash: item.hash.clone(),
                artwork: item.artwork.iter().map(|a| a.id.clone()).collect(),
            })
            .collect();
        let Some(base) = base else {
            let cursor = Uuid::now_v7().simple().to_string();
            store
                .keep_sync_state(&peer.id, library, None, &cursor, &sent)
                .await?;
            // The walk itself, not a copy of it (Y8-04): every snapshot
            // in hand of this walk is the one vector.
            return Ok(SyncAnswer {
                mode: SyncMode::Snapshot,
                cursor,
                items: walked.clone(),
                removed: Vec::new(),
            });
        };
        let found: HashSet<&str> = walked.iter().map(|i| i.id.as_str()).collect();
        let removed: Vec<String> = base
            .keys()
            .filter(|id| !found.contains(id.as_str()))
            .cloned()
            .collect();
        let changed: Vec<RemoteItem> = walked
            .iter()
            .filter(|i| base.get(&i.id) != Some(&i.hash))
            .cloned()
            .collect();
        // Nothing changed: the pair's cursor stands, and nothing is written
        // but the forgetting of a state it never took up.
        let cursor = if changed.is_empty() && removed.is_empty() {
            since.expect("a base is a kept cursor's").to_owned()
        } else {
            Uuid::now_v7().simple().to_string()
        };
        store
            .keep_sync_state(&peer.id, library, since, &cursor, &sent)
            .await?;
        Ok(SyncAnswer {
            mode: SyncMode::Changes,
            cursor,
            items: Arc::new(changed.into()),
            removed,
        })
    }
}

/// Why a paired server's asks are answered from the whole catalog: what
/// it is shared is the federation's grants, which each answer checks.
const PAIRS: &str = "a paired server is answered by its grants, checked here";

#[async_trait::async_trait]
impl Shares for Federation {
    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = PeerRequest::SharesChanged.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    async fn shares_changed(&self, server_id: &ServerId, endpoint: iroh::EndpointId) {
        crate::catalog::scope::whole(PAIRS, async move {
            // Only from the pair's key now (X8-01), as every request.
            let peer = self.pair(server_id, endpoint).await;
            self.answered(PeerRequest::SharesChanged, unshared_as(&peer));
            let Ok(peer) = peer else {
                return;
            };
            tracing::debug!(
                peer = %peer.id,
                server_id = %server_id,
                "a paired server's shares changed: it is synced soon"
            );
            self.notices.noticed(&peer.id);
            self.wake.notify_one();
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = PeerRequest::Libraries.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    async fn libraries(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
    ) -> Result<Vec<SharedLibrary>, Unshared> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_libraries(server_id, endpoint).await;
            self.answered(PeerRequest::Libraries, unshared_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = PeerRequest::Sync.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    async fn sync(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        sync: &SyncLibrary,
    ) -> Result<SyncAnswer, Unshared> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_sync(server_id, endpoint, sync).await;
            self.answered(PeerRequest::Sync, unshared_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = PeerRequest::Artwork.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    async fn artwork(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        id: &str,
    ) -> Result<(String, Vec<u8>), Unshared> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_artwork(server_id, endpoint, id).await;
            self.answered(PeerRequest::Artwork, unshared_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = PeerRequest::Assertion.as_str(),
            outcome = tracing::field::Empty,
        )
    )]
    async fn assert_user(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        assertion: &AssertUser,
    ) -> Result<TokenGranted, AssertionRefused> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered =
                if self
                    .answering
                    .allowed(server_id.as_str(), Ask::Assertion, &self.limits())
                {
                    self.mint(server_id, endpoint, assertion).await
                } else {
                    tracing::info!(server_id = %server_id, "a paired server vouches too fast");
                    Err(AssertionRefused::Unavailable)
                };
            self.answered(PeerRequest::Assertion, asserted_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = "subtitle_search",
            outcome = tracing::field::Empty,
        )
    )]
    async fn search_subtitles(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        ask: &SubtitleSearchAsk,
    ) -> Result<SubtitleSearch, spoolframe_protocol::Error> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_search(server_id, endpoint, ask).await;
            self.answered(PeerRequest::Subtitles, protocol_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = "subtitle_download",
            outcome = tracing::field::Empty,
        )
    )]
    async fn download_subtitle(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        ask: &SubtitleDownloadAsk,
    ) -> Result<SubtitleDownloaded, spoolframe_protocol::Error> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_download(server_id, endpoint, ask).await;
            self.answered(PeerRequest::Subtitles, protocol_as(&answered));
            answered
        })
        .await
    }

    #[tracing::instrument(
        name = "federation answer",
        skip_all,
        fields(
            peer.server_id = %server_id,
            request = "subtitle_removal",
            outcome = tracing::field::Empty,
        )
    )]
    async fn remove_subtitle_download(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        ask: &SubtitleRemovalAsk,
    ) -> Result<(), spoolframe_protocol::Error> {
        crate::catalog::scope::whole(PAIRS, async move {
            let answered = self.answer_removal(server_id, endpoint, ask).await;
            self.answered(PeerRequest::Subtitles, protocol_as(&answered));
            answered
        })
        .await
    }
}

impl Federation {
    /// [`Shares::libraries`], in its span.
    async fn answer_libraries(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
    ) -> Result<Vec<SharedLibrary>, Unshared> {
        let peer = self.pair(server_id, endpoint).await?;
        // The store and the catalog at once: neither waits on the other.
        let (granted, served) = tokio::join!(self.grants(&peer.id), self.shareable());
        let granted = granted.map_err(|e| unavailable("libraries", e))?;
        let served: HashMap<LibraryId, Library> = served
            .map_err(|e| unavailable("libraries", e))?
            .into_iter()
            .map(|l| (l.id.clone(), l))
            .collect();
        // A library shared but no longer served is not listed: the pair
        // drops it as it would a revoked one.
        Ok(granted
            .iter()
            .filter_map(|g| served.get(&g.library))
            .map(|l| SharedLibrary {
                id: l.id.to_string(),
                title: l.title.clone(),
                kind: library_kind(l.kind),
            })
            .collect())
    }

    /// [`Shares::sync`], in its span.
    async fn answer_sync(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        sync: &SyncLibrary,
    ) -> Result<SyncAnswer, Unshared> {
        let peer = self.pair(server_id, endpoint).await?;
        let library = self.shared_library(&peer, &sync.library).await?;
        #[cfg(test)]
        self.holds.answering.here().await;
        let _syncing = self
            .answering
            .syncing
            .lock(&format!("{}\n{}", peer.id, library.id))
            .await;
        // Read under the lock, before the walk: a whole library past the
        // pair's pace is refused before anything is walked (M8-02).
        let base = match &sync.since {
            Some(since) => self
                .store()
                .sync_state(&peer.id, &library.id, since)
                .await
                .map_err(|e| unavailable("sync", e))?,
            None => None,
        };
        // A kept cursor older than the last one given: a reply lost, or
        // a pair asking for the same changes again (Z8-02).
        let replay = match (&base, &sync.since) {
            (Some(_), Some(since)) => {
                self.store()
                    .newest_sync_cursor(&peer.id, &library.id)
                    .await
                    .map_err(|e| unavailable("sync", e))?
                    .as_deref()
                    != Some(since.as_str())
            }
            _ => false,
        };
        let whole = base.is_none() || replay;
        if whole
            && !self
                .answering
                .allowed(server_id.as_str(), Ask::Snapshot, &self.limits())
        {
            tracing::info!(
                server_id = %server_id,
                replay,
                "a paired server asks for whole libraries, or old cursors, too often"
            );
            return Err(Unshared::Unavailable);
        }
        let answered = async {
            let walked = self
                .walked(&library.id)
                .await
                .map_err(|e| unavailable("sync", e))?;
            // The pair and the grant are read again after the walk, which
            // can take minutes: revoked, or the pair moved to another key,
            // meanwhile, none of it is sent, nor kept as sent to the pair
            // (X8-01). A change between this read and `diff`'s write is
            // not caught here, and heals itself: what `diff` keeps is
            // which items were sent, and a revoked pair's state goes with
            // the grant, a moved key's with the next sync the pair's new
            // key makes, whose cursor it never saw.
            let peer = self.pair(server_id, endpoint).await?;
            self.shared_library(&peer, &sync.library).await?;
            self.diff(&peer, &library.id, sync, base, &walked)
                .await
                .map_err(|e| unavailable("sync", e))
        }
        .await;
        // The pace is for answers: a walk that failed, or a grant revoked
        // while it ran, sent the pair nothing, and costs it no token.
        if whole && answered.is_err() {
            self.answering.give_back(server_id.as_str(), Ask::Snapshot);
        }
        answered
    }

    /// [`Shares::artwork`], in its span.
    async fn answer_artwork(
        &self,
        server_id: &ServerId,
        endpoint: iroh::EndpointId,
        id: &str,
    ) -> Result<(String, Vec<u8>), Unshared> {
        let peer = self.pair(server_id, endpoint).await?;
        // Before the shared check, on purpose: asking for images that are
        // not shared is a probe, and is paced as any ask is.
        if !self
            .answering
            .allowed(server_id.as_str(), Ask::Artwork, &self.limits())
        {
            tracing::debug!(server_id = %server_id, "a paired server asks for images too fast");
            return Err(Unshared::Unavailable);
        }
        // Only an image of an item this server sent the pair, from a
        // library still shared with it.
        if !self
            .store()
            .artwork_shared(&peer.id, id)
            .await
            .map_err(|e| unavailable("artwork", e))?
        {
            return Err(Unshared::NotShared);
        }
        let artwork: ArtworkId = id.parse().map_err(|_| Unshared::NotShared)?;
        // Sent from a library still shared is not enough: its item may
        // have moved since to one that is not. Read as the pair, so the
        // image's item is held to the library it is in now.
        let unshared = self
            .unshared_with(&peer.id)
            .await
            .map_err(|e| unavailable("artwork", e))?;
        let read = crate::catalog::scope::within(unshared, self.catalog.artwork(&artwork));
        match read.await {
            Ok(image) => Ok((image.content_type, image.bytes)),
            Err(CatalogError::NotFound(_) | CatalogError::NotServed(_)) => Err(Unshared::NotFound),
            Err(e) => Err(unavailable("artwork", e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every cache that follows Plex's changes keeps an entry, from its
    /// read's start, no longer than [`LONGEST_KEPT`], which a change is
    /// remembered past: else an entry could outlive the change that made
    /// it out of date, and be used again. A walk's reuse set higher is
    /// held to it.
    ///
    /// [`LONGEST_KEPT`]: spoolframe_plex::changes::LONGEST_KEPT
    #[test]
    fn no_cache_keeps_an_entry_past_what_a_change_is_remembered() {
        use crate::catalog::{meta, replies};
        use spoolframe_plex::changes::{FORGOTTEN_AFTER, LONGEST_KEPT};
        let walk_reuse = Duration::from_secs(Limits::MAX_WALK_REUSE_SECS);
        for (what, kept) in [
            ("a walk reused", walk_reuse),
            ("a reply", replies::KEPT_FOR),
            ("a stale reply", replies::STALE_FOR),
            ("a missing reply", replies::MISSING_FOR),
            ("a meta walk", meta::WALK_KEPT_FOR),
            ("a stale meta walk", meta::WALK_STALE_FOR),
            ("a Plex item", spoolframe_plex::ITEMS_KEPT_FOR),
        ] {
            assert!(kept <= LONGEST_KEPT, "{what}: {kept:?}");
        }
        assert!(LONGEST_KEPT < FORGOTTEN_AFTER);
    }

    /// A pair's images come in a burst of the bucket's size, then at its
    /// pace; each pair has its own, and its assertions are paced apart.
    #[test]
    fn each_pair_s_images_are_paced_by_its_own_bucket() {
        let answering = Answering::default();
        let limits = Limits::default();
        for _ in 0..limits.artwork_burst {
            assert!(answering.allowed("sb", Ask::Artwork, &limits));
        }
        assert!(!answering.allowed("sb", Ask::Artwork, &limits));
        assert!(answering.allowed("sc", Ask::Artwork, &limits));
        assert!(answering.allowed("sb", Ask::Assertion, &limits));
    }

    /// A pair's subtitle asks (P8-07) come in a burst of their own, apart
    /// from its images and its assertions.
    #[test]
    fn a_pair_s_subtitle_asks_are_paced_apart() {
        let answering = Answering::default();
        let limits = Limits {
            subtitle_burst: 2,
            ..Limits::default()
        };
        assert!(answering.allowed("sb", Ask::Subtitles, &limits));
        assert!(answering.allowed("sb", Ask::Subtitles, &limits));
        assert!(!answering.allowed("sb", Ask::Subtitles, &limits));
        assert!(answering.allowed("sb", Ask::Artwork, &limits));
        assert!(answering.allowed("sb", Ask::Assertion, &limits));
        assert!(answering.allowed("sc", Ask::Subtitles, &limits));
    }

    /// A pair's whole-library answers (M8-02) come in a burst of their
    /// own, apart from its other asks and from another pair's.
    #[test]
    fn a_pair_s_whole_libraries_are_paced_apart() {
        let answering = Answering::default();
        let limits = Limits::default();
        for _ in 0..SNAPSHOTS.capacity {
            assert!(answering.allowed("sb", Ask::Snapshot, &limits));
        }
        assert!(!answering.allowed("sb", Ask::Snapshot, &limits));
        assert!(answering.allowed("sb", Ask::Artwork, &limits));
        assert!(answering.allowed("sc", Ask::Snapshot, &limits));
    }

    /// A film's own record (every genre, its range) is read once, kept
    /// with its external ids and sent from there at the next walk; one
    /// kept from before it had them is read once more.
    #[tokio::test]
    async fn a_film_s_details_are_read_once_and_kept() {
        use super::super::test_pairs::sharing_from;
        use crate::test_support::FakeCatalog;
        let catalog = Arc::new(FakeCatalog::new("/nowhere/movie.mkv".into()));
        let (store, federation, _) = sharing_from("fed-walk-details", catalog.clone()).await;
        let library: LibraryId = "plex:1".parse().unwrap();
        let film: spoolframe_types::MediaId = "plex:movie:1".parse().unwrap();
        let sent = |walked: &[RemoteItem]| {
            let item = walked
                .iter()
                .find(|i| i.id == film.to_string())
                .expect("the film is walked")
                .clone();
            (item.genres, item.dynamic_range)
        };
        let expected = (
            vec!["Horror".to_owned(), "Science Fiction".to_owned()],
            Some(spoolframe_types::DynamicRange::Hdr),
        );
        catalog.take_calls(&film);
        let first = federation.walk(&library).await.unwrap();
        assert_eq!(sent(&first), expected);
        assert_eq!(catalog.take_calls(&film), ["details"]);
        let again = federation.walk(&library).await.unwrap();
        assert_eq!(sent(&again), expected);
        assert_eq!(catalog.take_calls(&film), Vec::<&str>::new());
        // Kept before details were: read again, once.
        let kept = store
            .external_ids_of(&"plex:1".parse().unwrap())
            .await
            .unwrap();
        let (shallow, ids, _) = kept[&film.to_string()].clone();
        store
            .keep_all_external_ids(&[KeptIds {
                item: film.to_string(),
                library: "plex:1".parse().unwrap(),
                shallow,
                external_ids: ids,
                details: None,
            }])
            .await
            .unwrap();
        assert_eq!(sent(&federation.walk(&library).await.unwrap()), expected);
        assert_eq!(catalog.take_calls(&film), ["details"]);
        federation.walk(&library).await.unwrap();
        assert_eq!(catalog.take_calls(&film), Vec::<&str>::new());
    }

    /// A library with the film, the show and the artist at its top, for
    /// the walks of its shows and artists; and the store, which must
    /// outlive the walks.
    async fn branching(
        test: &str,
    ) -> (
        crate::store::test_helpers::TestStore,
        Arc<crate::test_support::FakeCatalog>,
        Federation,
        LibraryId,
    ) {
        use super::super::test_pairs::sharing_from;
        use crate::test_support::{FakeCatalog, artist, show};
        let catalog = Arc::new(FakeCatalog::new("/nowhere/movie.mkv".into()));
        catalog.list_too(vec![show(), artist()]);
        let (store, federation, _) = sharing_from(test, catalog.clone()).await;
        (store, catalog, federation, "plex:1".parse().unwrap())
    }

    /// The ids of the items the catalog was asked of since the last
    /// time.
    fn asked_of(catalog: &crate::test_support::FakeCatalog) -> HashSet<String> {
        catalog
            .take_every_call()
            .into_iter()
            .map(|(_, id)| id.to_string())
            .collect()
    }

    /// Past the most items kept walked, a show and an artist are let go,
    /// and walked again at the next walk.
    #[tokio::test]
    async fn shows_past_the_most_kept_are_walked_again() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, federation, library) = branching("fed-walk-budget").await;
            federation.set_limits(Limits {
                branch_items: 0,
                ..Limits::default()
            });
            federation.walk(&library).await.unwrap();
            assert!(asked_of(&catalog).contains("plex:show:10"));
            federation.walk(&library).await.unwrap();
            assert!(asked_of(&catalog).contains("plex:show:10"), "kept");
            assert!(federation.answering.branches.lock().is_empty());
        })
        .await
    }

    /// A show and an artist whose listing says the same as at the last
    /// walk are sent as walked then: nothing of them is read again.
    #[tokio::test]
    async fn an_unchanged_show_or_artist_is_not_read_again() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, federation, library) = branching("fed-walk-unchanged").await;
            let first = federation.walk(&library).await.unwrap();
            assert!(asked_of(&catalog).contains("plex:show:10"));
            let again = federation.walk(&library).await.unwrap();
            assert_eq!(asked_of(&catalog), HashSet::new());
            assert_eq!(again, first);
        })
        .await
    }

    /// A show whose listing has another episode count, or another time
    /// it was changed, is read again; the artist beside it is not, and
    /// what is sent is the same.
    #[tokio::test]
    async fn a_show_whose_listing_changed_is_read_again_alone() {
        crate::catalog::scope::as_server(async move {
            use crate::test_support::show;
            let (_store, catalog, federation, library) = branching("fed-walk-changed").await;
            let first = federation.walk(&library).await.unwrap();
            catalog.take_every_call();
            let changes = [
                Facts {
                    leaves: Some(5),
                    ..Facts::default()
                },
                Facts {
                    leaves: Some(5),
                    updated_at: Some(1_700_000_000),
                    ..Facts::default()
                },
            ];
            for facts in changes {
                catalog.set_listed_facts(show().id(), facts);
                let walked = federation.walk(&library).await.unwrap();
                let asked = asked_of(&catalog);
                assert!(asked.contains("plex:show:10"), "{asked:?}");
                assert!(
                    asked
                        .iter()
                        .all(|id| !id.starts_with("plex:artist") && !id.starts_with("plex:album")),
                    "{asked:?}"
                );
                assert_eq!(walked, first);
            }
        })
        .await
    }

    /// A kept show or artist is read again once it is as old as
    /// [`BRANCH_KEPT_FOR`], though its listing says the same: an edit to
    /// one episode reaches the pairs within it.
    #[tokio::test]
    async fn a_kept_show_or_artist_is_read_again_past_its_age() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, mut federation, library) = branching("fed-walk-aged").await;
            let changes = Changes::new();
            changes.set_following("plex", true);
            federation.answering.follow(changes);
            let now = Instant::now();
            let first = federation.walk_at(&library, now).await.unwrap();
            catalog.take_every_call();
            let within = now + BRANCH_KEPT_FOR - Duration::from_secs(1);
            federation.walk_at(&library, within).await.unwrap();
            assert_eq!(asked_of(&catalog), HashSet::new());
            let past = federation
                .walk_at(&library, now + BRANCH_KEPT_FOR)
                .await
                .unwrap();
            let asked = asked_of(&catalog);
            assert!(asked.contains("plex:show:10"), "{asked:?}");
            assert!(asked.contains("plex:artist:30"), "{asked:?}");
            assert_eq!(past, first);
        })
        .await
    }

    /// RFC-007: while its Plex server's event stream is down, a kept show
    /// or artist is reused only as long as the replies it was built from
    /// are used as they are: no change would drop it. Once the stream is
    /// up, for [`BRANCH_KEPT_FOR`].
    #[tokio::test]
    async fn while_the_stream_is_down_a_kept_show_is_reused_only_within_today_s_limit() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, mut federation, library) = branching("fed-walk-down").await;
            let changes = Changes::new();
            federation.answering.follow(changes.clone());
            let now = Instant::now();
            federation.walk_at(&library, now).await.unwrap();
            catalog.take_every_call();
            let within = now + BRANCH_KEPT_WHILE_DOWN - Duration::from_secs(1);
            federation.walk_at(&library, within).await.unwrap();
            assert_eq!(asked_of(&catalog), HashSet::new());
            let past = now + BRANCH_KEPT_WHILE_DOWN;
            federation.walk_at(&library, past).await.unwrap();
            let asked = asked_of(&catalog);
            assert!(asked.contains("plex:show:10"), "{asked:?}");
            assert!(asked.contains("plex:artist:30"), "{asked:?}");
            changes.set_following("plex", true);
            federation
                .walk_at(&library, past + BRANCH_KEPT_WHILE_DOWN)
                .await
                .unwrap();
            assert_eq!(asked_of(&catalog), HashSet::new(), "the stream is up");
            changes.set_following("plex", false);
            federation
                .walk_at(&library, past + BRANCH_KEPT_WHILE_DOWN)
                .await
                .unwrap();
            assert!(asked_of(&catalog).contains("plex:show:10"), "down again");
        })
        .await
    }

    /// A kept show or artist is built from fresh reads only: no reply
    /// answered stale, up to ten minutes old, is kept for hours with it.
    #[tokio::test]
    async fn a_kept_show_or_artist_is_read_fresh_only() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, federation, library) = branching("fed-walk-fresh").await;
            federation.walk(&library).await.unwrap();
            let fresh: HashSet<String> = catalog
                .take_fresh_calls()
                .into_iter()
                .map(|(_, id)| id.to_string())
                .collect();
            for id in ["plex:show:10", "plex:artist:30"] {
                assert!(fresh.contains(id), "{id} not read fresh: {fresh:?}");
            }
        })
        .await
    }

    /// RFC-007: an episode edited in Plex drops its show's kept walk at
    /// once, by the show's `children` tag; the artist's stays kept.
    #[tokio::test]
    async fn a_change_under_a_kept_show_reads_it_again_at_once() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, mut federation, library) = branching("fed-walk-event").await;
            let changes = Changes::new();
            federation.answering.follow(changes.clone());
            let now = Instant::now();
            federation.walk_at(&library, now).await.unwrap();
            catalog.take_every_call();
            changes.touch([Tag::item("plex", "11"), Tag::children("plex", "10")]);
            federation.walk_at(&library, now).await.unwrap();
            let asked = asked_of(&catalog);
            assert!(asked.contains("plex:show:10"), "{asked:?}");
            assert!(!asked.contains("plex:artist:30"), "{asked:?}");
        })
        .await
    }

    /// A change of a kept show's section alone (another item edited, or a
    /// rescan) leaves the show kept: its listing and its own tags say
    /// whether it changed.
    #[tokio::test]
    async fn a_change_in_a_kept_show_s_section_leaves_it_kept() {
        crate::catalog::scope::as_server(async move {
            let (_store, catalog, mut federation, library) = branching("fed-walk-section").await;
            let changes = Changes::new();
            federation.answering.follow(changes.clone());
            let now = Instant::now();
            federation.walk_at(&library, now).await.unwrap();
            catalog.take_every_call();
            changes.touch([Tag::item("plex", "99"), Tag::section("plex", "1")]);
            federation.walk_at(&library, now).await.unwrap();
            let asked = asked_of(&catalog);
            assert!(!asked.contains("plex:show:10"), "{asked:?}");
            assert!(!asked.contains("plex:artist:30"), "{asked:?}");
        })
        .await
    }

    /// Plex rescans each section every 20 to 45 minutes. One that finds
    /// nothing changes nothing: the library's walk and its kept shows and
    /// artists are reused through it.
    #[tokio::test]
    async fn a_rescan_that_changes_nothing_leaves_the_walks_kept() {
        crate::catalog::scope::as_server(async move {
            use spoolframe_plex::events::{Follower, Frames, read};
            const SCAN: &str =
                include_str!("../../../spoolframe-plex/src/events/fixtures/scan.sse");
            let (_store, catalog, mut federation, library) = branching("fed-walk-rescan").await;
            let changes = Changes::new();
            federation.answering.follow(changes.clone());
            let now = Instant::now();
            let first = federation.walked(&library).await.unwrap();
            federation.walk_at(&library, now).await.unwrap();
            catalog.take_every_call();
            // The fixture's scan, of section 1, without its items.
            let rescan: String = SCAN
                .lines()
                .filter(|line| !line.starts_with('#'))
                .collect::<Vec<_>>()
                .join("\n")
                .split("\n\n")
                .filter(|frame| frame.contains("event: activity"))
                .map(|frame| {
                    format!(
                        "{}\n\n",
                        frame.replace(r#""librarySectionID":"3""#, r#""librarySectionID":"1""#)
                    )
                })
                .collect();
            let mut follower = Follower::new("plex");
            for frame in Frames::default().push(rescan.as_bytes()).unwrap() {
                changes.touch(follower.follow(&read(&frame).unwrap(), None));
            }
            let again = federation.walked(&library).await.unwrap();
            assert!(Arc::ptr_eq(&first, &again), "the library walked again");
            federation.walk_at(&library, now).await.unwrap();
            let asked = asked_of(&catalog);
            assert!(!asked.contains("plex:show:10"), "{asked:?}");
        })
        .await
    }

    /// RFC-007: a library's walk is reused within its minute until its
    /// section changes; then the next sync walks it again.
    #[tokio::test]
    async fn a_library_walk_is_not_reused_once_its_section_changed() {
        crate::catalog::scope::as_server(async move {
            let (_store, _catalog, mut federation, library) = branching("fed-walked-event").await;
            let changes = Changes::new();
            federation.answering.follow(changes.clone());
            let first = federation.walked(&library).await.unwrap();
            let again = federation.walked(&library).await.unwrap();
            assert!(Arc::ptr_eq(&first, &again), "reused");
            changes.touch([Tag::section("plex", "1")]);
            let after = federation.walked(&library).await.unwrap();
            assert!(!Arc::ptr_eq(&first, &after), "walked again");
        })
        .await
    }

    /// A show no longer listed is not kept past the walk that found it
    /// gone; a library walked no longer within the age goes at the tick.
    #[tokio::test]
    async fn kept_shows_go_with_the_listing() {
        crate::catalog::scope::as_server(async move {
            use crate::test_support::artist;
            let (_store, catalog, federation, library) = branching("fed-walk-gone").await;
            let now = Instant::now();
            federation.walk_at(&library, now).await.unwrap();
            catalog.list_too(vec![artist()]);
            federation.walk_at(&library, now).await.unwrap();
            let kept = |federation: &Federation| -> Vec<String> {
                let branches = federation.answering.branches.lock();
                let mut kept: Vec<String> = branches
                    .get(&"plex:1".parse().unwrap())
                    .map(|b| b.keys().cloned().collect())
                    .unwrap_or_default();
                kept.sort();
                kept
            };
            assert_eq!(kept(&federation), ["plex:artist:30"]);
            federation.answering.prune_branches(now);
            assert_eq!(kept(&federation), ["plex:artist:30"]);
            federation.answering.prune_branches(now + BRANCH_KEPT_FOR);
            assert_eq!(kept(&federation), Vec::<String>::new());
        })
        .await
    }

    /// M8-02: a pair that names no cursor kept, again and again, is
    /// refused the whole library past its burst, before any walk; a sync
    /// naming the cursor it was given is still answered with the changes.
    #[tokio::test]
    async fn a_pair_s_whole_library_syncs_past_the_burst_are_refused() {
        use super::super::test_pairs::{bob_s_key, sharing};
        let (_store, federation, bob_s) = sharing("fed-sync-snapshots").await;
        let unknown = SyncLibrary {
            library: "plex:1".into(),
            since: Some("not-a-kept-cursor".into()),
        };
        let mut cursor = String::new();
        for _ in 0..SNAPSHOTS.capacity {
            let answer = Shares::sync(&federation, &bob_s, bob_s_key(), &unknown)
                .await
                .unwrap();
            assert_eq!(answer.mode, SyncMode::Snapshot);
            cursor = answer.cursor;
        }
        assert_eq!(
            Shares::sync(&federation, &bob_s, bob_s_key(), &unknown)
                .await
                .map(|a| a.mode),
            Err(Unshared::Unavailable)
        );
        let kept = SyncLibrary {
            library: "plex:1".into(),
            since: Some(cursor),
        };
        assert_eq!(
            Shares::sync(&federation, &bob_s, bob_s_key(), &kept)
                .await
                .map(|a| a.mode),
            Ok(SyncMode::Changes)
        );
    }

    /// A whole-library sync that the pair's key moved under, while it
    /// ran, sent nothing and keeps its token; one that is answered does
    /// not.
    #[tokio::test]
    async fn a_whole_library_sync_that_fails_gives_its_token_back() {
        use super::super::test_pairs::{bob_s_key, sharing};
        let (store, federation, bob_s) = sharing("fed-sync-refund").await;
        let limits = federation.limits();
        // Fifteen of sixteen used up; one is left.
        for _ in 1..SNAPSHOTS.capacity {
            assert!(
                federation
                    .answering
                    .allowed(bob_s.as_str(), Ask::Snapshot, &limits)
            );
        }
        let peer = store.live_peer_by_server_id(&bob_s).await.unwrap().unwrap();
        let new = iroh::SecretKey::from_bytes(&[12; 32]).public();
        store
            .hold_peer_key(&peer.id, &crate::identity::endpoint_key(&new))
            .await
            .unwrap();
        let whole = SyncLibrary {
            library: "plex:1".into(),
            since: None,
        };
        let (held, go) = federation.holds.answering.next();
        let confirm = async {
            held.await.unwrap();
            federation
                .confirm_key(&peer.id, &crate::identity::endpoint_key(&new), "alice")
                .await
                .unwrap();
            go.send(()).unwrap();
        };
        let (failed, ()) = tokio::join!(
            Shares::sync(&federation, &bob_s, bob_s_key(), &whole),
            confirm
        );
        assert_eq!(failed.map(|a| a.mode), Err(Unshared::NotShared));
        // The token is back: the new key's whole-library sync is answered
        // with it, and takes the last.
        assert_eq!(
            Shares::sync(&federation, &bob_s, new, &whole)
                .await
                .map(|a| a.mode),
            Ok(SyncMode::Snapshot)
        );
        assert!(
            !federation
                .answering
                .allowed(bob_s.as_str(), Ask::Snapshot, &limits)
        );
    }

    /// Z8-02: a pair that keeps naming a cursor older than the last it was
    /// given is answered the changes since it, each time a new state,
    /// paced as whole libraries are; the cursor it was given last is
    /// answered as ever.
    #[tokio::test]
    async fn a_pair_replaying_an_old_cursor_is_paced() {
        use super::super::test_pairs::{bob_s_key, sharing_from};
        use crate::test_support::{FakeCatalog, movie};
        let catalog = Arc::new(FakeCatalog::new("/nowhere/movie.mkv".into()));
        let (store, federation, bob_s) = sharing_from("fed-sync-replay", catalog.clone()).await;
        federation.set_limits(Limits {
            walk_reuse: Duration::ZERO,
            ..Limits::default()
        });
        let sync = |since: Option<String>| SyncLibrary {
            library: "plex:1".into(),
            since,
        };
        let asked = |s: SyncLibrary| {
            let federation = &federation;
            let bob_s = &bob_s;
            async move { Shares::sync(federation, bob_s, bob_s_key(), &s).await }
        };
        let old = asked(sync(None)).await.unwrap().cursor;
        catalog.remove(movie().id());
        let newest = asked(sync(Some(old.clone()))).await.unwrap();
        assert_eq!(newest.mode, SyncMode::Changes);
        assert_ne!(newest.cursor, old);
        // The snapshot took one of sixteen; fifteen replays take the rest.
        for _ in 1..SNAPSHOTS.capacity {
            assert_eq!(
                asked(sync(Some(old.clone()))).await.map(|a| a.mode),
                Ok(SyncMode::Changes)
            );
        }
        assert_eq!(
            asked(sync(Some(old.clone()))).await.map(|a| a.mode),
            Err(Unshared::Unavailable)
        );
        let peer = store.live_peer_by_server_id(&bob_s).await.unwrap().unwrap();
        let last = store
            .newest_sync_cursor(&peer.id, &"plex:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            asked(sync(Some(last))).await.map(|a| a.mode),
            Ok(SyncMode::Changes)
        );
    }

    /// A walk past its reuse goes at the tick, though no pair asks for
    /// its library again; one within it stays.
    #[test]
    fn walks_past_their_reuse_go_at_the_tick() {
        let answering = Answering::default();
        let old = Instant::now()
            .checked_sub(Limits::default().walk_reuse + Duration::from_secs(1))
            .expect("the clock is past it");
        answering.walks.lock().insert(
            "plex:1".parse().unwrap(),
            Stamped::new(old, spoolframe_plex::Stamp::default(), Walk::default()),
        );
        answering.walks.lock().insert(
            "plex:2".parse().unwrap(),
            Stamped::new(
                Instant::now(),
                spoolframe_plex::Stamp::default(),
                Walk::default(),
            ),
        );
        answering.prune_walks(Limits::default().walk_reuse);
        let left: Vec<String> = answering
            .walks
            .lock()
            .keys()
            .map(ToString::to_string)
            .collect();
        assert_eq!(left, ["plex:2"]);
    }

    /// G8-05: a pair's buckets go at the tick once they are full again,
    /// and stay while any is not.
    #[test]
    fn a_pair_s_buckets_go_once_full_again() {
        let answering = Answering::default();
        let limits = Limits::default();
        assert!(answering.allowed("sb", Ask::Snapshot, &limits));
        assert!(answering.allowed("sc", Ask::Subtitles, &limits));
        answering.prune_asks(Instant::now());
        assert_eq!(answering.asks.lock().len(), 2);
        answering.prune_asks(Instant::now() + SNAPSHOTS.refill_every);
        let left: Vec<String> = answering.asks.lock().keys().cloned().collect();
        assert_eq!(left, Vec::<String>::new());
        assert!(answering.allowed("sb", Ask::Snapshot, &limits));
    }

    /// A burst raised by the settings (P8-04) holds at once, for a pair
    /// that had used its old one up.
    #[test]
    fn a_raised_burst_holds_at_once() {
        let answering = Answering::default();
        let limits = Limits::default();
        let first = limits.assertion_burst;
        for _ in 0..first {
            assert!(answering.allowed("sb", Ask::Assertion, &limits));
        }
        assert!(!answering.allowed("sb", Ask::Assertion, &limits));
        let limits = Limits {
            assertion_burst: first * 2,
            ..limits
        };
        for _ in 0..first * 2 {
            assert!(answering.allowed("sb", Ask::Assertion, &limits));
        }
        assert!(!answering.allowed("sb", Ask::Assertion, &limits));
    }
}
