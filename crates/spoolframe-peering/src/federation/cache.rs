//! What paired servers share, cached here (P8-02), as a [`Catalog`] of
//! `fed:` ids: one more backend of the composite
//! ([`crate::catalog::Composite::with_peers`]).
//!
//! Browsing reads this server's database only, so it works with the
//! origin offline. Artwork is files under the state directory: posters
//! fetched a few at a time after a sync, the rest when first asked for,
//! over the connection the replica holds to the origin ([`Links`]);
//! without one, an image not fetched yet is unavailable. Each origin's
//! files take at most the cache's limit, and all origins' together at
//! most the total, the least recently used going first. Only a JPEG, PNG
//! or WebP is kept. A cached image grants no access on its own: it is
//! served only while an available item names it.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use spoolframe_catalog::{
    Browsing, Catalog, CatalogError, Found, FoundGroup, Image, ItemPage, ItemQuery,
    ItemWithChildren, Page, Reach, SearchQuery, Viewer, episode_ids,
};
use spoolframe_federation::{DialError, Dialed};
use spoolframe_protocol::federation::{RemoteItem, RemoteKind};
use spoolframe_protocol::{EndpointKey, ServerId};
use spoolframe_types::{
    ArtworkId, ExternalId, FilterPart, Item, ItemFilterValues, Library, LibraryId, LibraryKind,
    MediaId, MediaKind, PersonId, SearchKind,
};

use super::items::{self, local};
use crate::store::federation::PeerRecord;
use crate::store::federation_browse::{CachedLibraryOf, SeenCached};
use crate::store::federation_cache::{BrowseLimits, Browsed, CachedFile, FileLimits};
use crate::store::watch::Seen;
use crate::store::{Store, StoreError};

/// The default limit on each origin's artwork files: 2 GiB.
pub const DEFAULT_MAX_BYTES: u64 = 2 << 30;

/// The default limit on every origin's artwork files together: 8 GiB.
pub const DEFAULT_TOTAL_BYTES: u64 = 8 << 30;

/// The connections held to the paired servers this one replicates from,
/// by origin (their server ids): what the replica dials, the cache fetches
/// artwork over, and what says whether an origin is online.
#[derive(Debug)]
pub struct Links {
    open: parking_lot::Mutex<HashMap<ServerId, Arc<Dialed>>>,
    /// Connections dialled whose pin is being checked: not online, and
    /// not used, until [`Links::keep`]; closed by a cleanup meanwhile, as
    /// an open one is (C8-01).
    checking: parking_lot::Mutex<HashMap<ServerId, Arc<Dialed>>>,
    /// The pairs a play's dial did not reach lately, by origin: the key
    /// dialled, and when (FD-118). Forgotten once a link is kept.
    unreached: parking_lot::Mutex<HashMap<ServerId, (EndpointKey, Instant)>>,
    /// Told when an origin comes online or goes offline (P8-02's
    /// `LibrariesChanged`).
    changed: tokio::sync::broadcast::Sender<()>,
}

impl Default for Links {
    fn default() -> Self {
        Self {
            open: parking_lot::Mutex::default(),
            checking: parking_lot::Mutex::default(),
            unreached: parking_lot::Mutex::default(),
            changed: tokio::sync::broadcast::Sender::new(16),
        }
    }
}

impl Links {
    /// Told each time an origin comes online or goes offline.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.changed.subscribe()
    }

    /// The libraries' servers changed: nobody listening is fine.
    pub(crate) fn told(&self) {
        let _ = self.changed.send(());
    }

    /// The open connection to `peer`, the live pair as the caller read
    /// it, if there is one to the key it is pinned to (C8-01): nothing is
    /// sent to, or taken from, a key the pair has moved from. One that
    /// closed is forgotten; one to another key is left to the cleanup of
    /// the pair's move, as the caller's `peer` may be the older.
    pub fn pinned(&self, peer: &PeerRecord) -> Option<Arc<Dialed>> {
        self.open(&peer.server_id)
            .filter(|dialed| peer.pinned_to(&dialed.connection().remote_id()))
    }

    /// The connection to `origin` that is open now, whatever key it is
    /// to; one that closed is forgotten.
    fn open(&self, origin: &ServerId) -> Option<Arc<Dialed>> {
        let mut open = self.open.lock();
        let dialed = open.get(origin)?;
        if dialed.connection().close_reason().is_some() {
            open.remove(origin);
            return None;
        }
        Some(dialed.clone())
    }

    /// `dialed`, to `origin`, is held while its pin is checked: neither
    /// online nor used until [`Links::keep`], and closed by a cleanup
    /// meanwhile.
    pub(crate) fn check(&self, origin: &ServerId, dialed: Arc<Dialed>) {
        if let Some(old) = self.checking.lock().insert(origin.to_owned(), dialed) {
            close(&old);
        }
    }

    /// `dialed`, held by [`Links::check`], passed its pin check: `origin`
    /// is online over it. False if a cleanup closed it meanwhile.
    pub(crate) fn keep(&self, origin: &ServerId, dialed: &Arc<Dialed>) -> bool {
        let held = super::forget_kept(
            &mut self.checking.lock(),
            &origin.to_owned(),
            dialed,
            |held| held,
        );
        if held {
            self.set(origin, dialed.clone());
        }
        held
    }

    /// `origin` is online over `dialed`, until that connection closes.
    fn set(&self, origin: &ServerId, dialed: Arc<Dialed>) {
        let connection = dialed.connection().clone();
        self.unreached.lock().remove(origin);
        if let Some(old) = self.open.lock().insert(origin.to_owned(), dialed) {
            close(&old);
        }
        self.told();
        let changed = self.changed.clone();
        tokio::spawn(async move {
            connection.closed().await;
            let _ = changed.send(());
        });
    }

    /// Close and forget the connection to `origin`.
    pub(crate) fn drop_origin(&self, origin: &ServerId) {
        if let Some(old) = self.open.lock().remove(origin) {
            close(&old);
        }
        if let Some(held) = self.checking.lock().remove(origin) {
            close(&held);
        }
    }

    /// Close `dialed`, and forget it as `origin`'s if it still is.
    pub(crate) fn forget(&self, origin: &ServerId, dialed: &Arc<Dialed>) {
        super::forget_kept(&mut self.open.lock(), &origin.to_owned(), dialed, |kept| {
            kept
        });
        super::forget_kept(
            &mut self.checking.lock(),
            &origin.to_owned(),
            dialed,
            |held| held,
        );
        close(dialed);
    }

    /// Whether `origin` is online: a connection to it is open. Only what
    /// the pages say: anything sent goes over [`Links::pinned`].
    pub fn online(&self, origin: &ServerId) -> bool {
        self.open(origin).is_some()
    }

    /// A play's dial of `peer` did not reach it, as of `now`.
    pub(crate) fn unreached(&self, peer: &PeerRecord, now: Instant) {
        self.unreached
            .lock()
            .insert(peer.server_id.clone(), (peer.endpoint_id, now));
    }

    /// Whether a play's dial of `peer`, at the key it is pinned to now,
    /// failed within `within` of `now`, and no link was kept since.
    pub(crate) fn unreached_within(
        &self,
        peer: &PeerRecord,
        now: Instant,
        within: Duration,
    ) -> bool {
        self.unreached
            .lock()
            .get(&peer.server_id)
            .is_some_and(|(key, at)| {
                *key == peer.endpoint_id && now.saturating_duration_since(*at) < within
            })
    }
}

fn close(dialed: &Dialed) {
    dialed
        .connection()
        .close(iroh::endpoint::VarInt::from_u32(0), b"done");
}

/// The paired servers' cache, as a catalog of `fed:` ids.
#[derive(Debug)]
pub struct PeerCache {
    store: Store,
    /// Where the artwork files go: a directory per origin.
    dir: PathBuf,
    /// [`FileLimits::per_origin`] and [`FileLimits::total`]: live
    /// settings.
    max_bytes: AtomicU64,
    total_bytes: AtomicU64,
    links: Arc<Links>,
    /// Each origin's posters that failed, by id: each is not asked for
    /// again until its wait is over, a longer one each time it fails.
    misses: parking_lot::Mutex<HashMap<ServerId, HashMap<String, Miss>>>,
    /// The most of a hierarchy browsed at once; the default but in tests.
    browse: BrowseLimits,
    /// Held while an image is written and accounted for (M8-05), by work
    /// of its own that a cancelled fetch does not stop (Z8-03): a file is
    /// on disk before its bytes count against the limits, so at most
    /// [`MAX_KEEPING`] images at once are past them. All of it is taken
    /// to sweep the files no row names.
    keeping: Arc<tokio::sync::Semaphore>,
    /// When the files no row names were last swept.
    swept: parking_lot::Mutex<Option<std::time::Instant>>,
    /// The federation, which dials an offline origin for a play
    /// (FD-118), once its endpoint is attached.
    plays: OnceLock<Weak<super::Federation>>,
}

/// The most images written at once, not yet accounted for: four of 16 MiB
/// past the limits at worst. An image fetched past them is served, not
/// kept, and fetched again when next asked for.
const MAX_KEEPING: usize = 4;

/// The first wait before a poster that failed is asked for again,
/// doubled at each failure, to at most [`MAX_POSTER_RETRY`]. Without it
/// a poster the origin cannot answer `unavailable` was asked for at each
/// of the replica's 15 s ticks.
pub(super) const FIRST_POSTER_RETRY: std::time::Duration = std::time::Duration::from_secs(30);
pub(super) const MAX_POSTER_RETRY: std::time::Duration = std::time::Duration::from_secs(3600);

/// A poster that failed: how many times in a row, and when it is asked
/// for again. The times are the store's clock's.
#[derive(Debug, Clone, Copy)]
struct Miss {
    failures: u32,
    retry_at: std::time::Instant,
}

/// The wait after a poster's `failures`th failure in a row.
fn poster_retry_after(failures: u32) -> std::time::Duration {
    FIRST_POSTER_RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_POSTER_RETRY)
}

/// How often the files no row names are swept (Z8-03): those a process
/// stopped part way left, or a part whose rename failed.
const ORPHAN_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// `browsed`, the items under `what` of `origin`'s: a hierarchy past what
/// is browsed at once is refused as too large, nothing of it read.
fn within_browse(what: &str, browsed: Browsed) -> Result<Vec<RemoteItem>, CatalogError> {
    match browsed {
        Browsed::Items(items) => Ok(items),
        Browsed::OverLimit { items, bytes } => Err(CatalogError::TooLarge {
            what: what.to_owned(),
            items,
            bytes,
        }),
    }
}

/// A store failure as a catalog's: the federation cache is the one
/// catalog that reads this server's store. A function, not `From`: the
/// store and the catalog are in crates below the federation's (RFC-016),
/// so `From` here would be an orphan impl.
pub(super) fn store_failure(e: StoreError) -> CatalogError {
    CatalogError::Backend {
        url: "the federation cache".into(),
        call: "a read".into(),
        item: None,
        message: e.to_string(),
    }
}

fn foreign(id: &impl ToString) -> CatalogError {
    CatalogError::ForeignId(id.to_string())
}

/// The kind of item a library of `kind` lists at its top.
fn top_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "movies" => "movie",
        "shows" => "show",
        "music" => "artist",
        _ => return None,
    })
}

fn library_kind(kind: &str) -> Option<LibraryKind> {
    Some(match kind {
        "movies" => LibraryKind::Movies,
        "shows" => LibraryKind::Shows,
        "music" => LibraryKind::Music,
        _ => return None,
    })
}

/// The kind a search group finds, as the cache's tables name it; `None`
/// for people, who are not cached.
fn search_kind(kind: SearchKind) -> Option<&'static str> {
    Some(match kind {
        SearchKind::Movies => "movie",
        SearchKind::Shows => "show",
        SearchKind::Episodes => "episode",
        SearchKind::Artists => "artist",
        SearchKind::Albums => "album",
        SearchKind::Tracks => "track",
        SearchKind::People => return None,
    })
}

fn locals(origin: &ServerId, items: &[RemoteItem]) -> Vec<Item> {
    items.iter().filter_map(|i| local(origin, i)).collect()
}

/// The file an origin's image is kept as: its id's hash, so any id makes
/// a plain file name.
fn file_name(artwork: &str) -> String {
    blake3::hash(artwork.as_bytes()).to_hex().to_string()
}

impl PeerCache {
    /// The cached library `library` names: its origin, its id there, and
    /// the kind of its top-level items.
    async fn cached_of(
        &self,
        library: &LibraryId,
    ) -> Result<(ServerId, LibraryId, &'static str), CatalogError> {
        let (origin, remote) = library.remote().ok_or_else(|| foreign(library))?;
        let cached = self
            .store
            .cached_library(&origin, &remote)
            .await
            .map_err(store_failure)?
            .ok_or_else(|| CatalogError::NotFound(library.to_string()))?;
        let kind =
            top_kind(&cached.kind).ok_or_else(|| CatalogError::NotFound(library.to_string()))?;
        Ok((origin, cached.library, kind))
    }

    /// `viewer`'s state of each of `origin`'s top-level items they have
    /// one of, by its id there: from their rows, as this server's own
    /// libraries' ([`Seen::of_rows`]), a show judged by its episodes
    /// cached.
    async fn seen(
        &self,
        origin: &ServerId,
        viewer: &Viewer,
    ) -> Result<Vec<SeenCached>, CatalogError> {
        let Ok(principal) = viewer.principal.parse::<crate::principal::Principal>() else {
            return Ok(Vec::new());
        };
        let rows = self
            .store
            .all_watch(principal)
            .await
            .map_err(store_failure)?;
        let started_ms = i64::try_from(viewer.started_after_ms).unwrap_or(i64::MAX);
        let seen: Vec<(String, MediaKind, Seen)> = Seen::of_rows(&rows, started_ms)
            .into_iter()
            .filter_map(|(id, seen)| {
                let (of, remote) = id.remote()?;
                (of == *origin).then(|| (remote.to_string(), id.kind(), seen))
            })
            .collect();
        let shows: Vec<&str> = seen
            .iter()
            .filter(|(_, kind, _)| *kind == MediaKind::Show)
            .map(|(item, _, _)| item.as_str())
            .collect();
        let leaves = self
            .store
            .cached_episode_counts(origin, &shows)
            .await
            .map_err(store_failure)?;
        Ok(seen
            .iter()
            .map(|(item, kind, seen)| SeenCached {
                item: item.clone(),
                state: seen.state(leaves.get(item).copied(), *kind == MediaKind::Show),
                last: seen.last,
            })
            .collect())
    }

    /// The cache over `store`, its artwork files under `dir` within
    /// `limits`, fetched over `links`.
    pub fn new(store: Store, dir: PathBuf, limits: FileLimits, links: Arc<Links>) -> Self {
        Self {
            store,
            dir,
            max_bytes: AtomicU64::new(limits.per_origin),
            total_bytes: AtomicU64::new(limits.total),
            links,
            misses: parking_lot::Mutex::default(),
            browse: BrowseLimits::default(),
            keeping: Arc::new(tokio::sync::Semaphore::new(MAX_KEEPING)),
            swept: parking_lot::Mutex::default(),
            plays: OnceLock::new(),
        }
    }

    /// A play of an offline origin's item dials it through `federation`.
    pub(super) fn plays_through(&self, federation: Weak<super::Federation>) {
        let _ = self.plays.set(federation);
    }

    /// With `limits` on a hierarchy browsed at once instead of
    /// [`BrowseLimits::default`]: for tests, which set them small.
    #[must_use]
    pub fn with_browse_limits(mut self, limits: BrowseLimits) -> Self {
        self.browse = limits;
        self
    }

    /// At most `limit` of `origin`'s posters to fetch: an available
    /// item's, with no file yet, and not waiting after a failure.
    pub(crate) async fn missing_posters(
        &self,
        origin: &ServerId,
        limit: u32,
    ) -> Result<Vec<String>, StoreError> {
        let now = self.store.clock().now();
        let waiting = |misses: &HashMap<ServerId, HashMap<String, Miss>>| -> HashSet<String> {
            misses.get(origin).map_or_else(HashSet::new, |m| {
                m.iter()
                    .filter(|(_, miss)| now < miss.retry_at)
                    .map(|(poster, _)| poster.clone())
                    .collect()
            })
        };
        let waiting = waiting(&self.misses.lock());
        let posters = self
            .store
            .missing_posters(origin, limit.saturating_add(waiting.len() as u32))
            .await?;
        Ok(posters
            .into_iter()
            .filter(|p| !waiting.contains(p))
            .take(limit as usize)
            .collect())
    }

    /// `origin`'s `poster` could not be fetched, again: how long it waits
    /// before it is asked for again.
    pub(crate) fn missed(&self, origin: &ServerId, poster: String) -> std::time::Duration {
        let now = self.store.clock().now();
        let mut misses = self.misses.lock();
        let miss = misses
            .entry(origin.to_owned())
            .or_default()
            .entry(poster)
            .or_insert(Miss {
                failures: 0,
                retry_at: now,
            });
        miss.failures = miss.failures.saturating_add(1);
        let wait = poster_retry_after(miss.failures);
        miss.retry_at = now + wait;
        wait
    }

    /// `origin`'s `artwork` was fetched: a wait of its after failures
    /// starts afresh.
    fn fetched(&self, origin: &ServerId, artwork: &str) {
        let mut misses = self.misses.lock();
        if let Some(missed) = misses.get_mut(origin) {
            missed.remove(artwork);
            if missed.is_empty() {
                misses.remove(origin);
            }
        }
    }

    /// `origin` syncs: its posters that failed are asked for again after
    /// it, what the sync brought maybe new. Their failures are kept, so
    /// one that fails again waits longer still.
    pub(crate) fn sync_began(&self, origin: &ServerId) {
        let now = self.store.clock().now();
        if let Some(missed) = self.misses.lock().get_mut(origin) {
            for miss in missed.values_mut() {
                miss.retry_at = now;
            }
        }
    }

    /// New limits on the artwork files: a live setting. Files past them
    /// go at the replica's next tick (`PeerCache::evict`), or as the
    /// next one is kept.
    pub fn set_limits(&self, limits: FileLimits) {
        self.max_bytes.store(limits.per_origin, Ordering::Relaxed);
        self.total_bytes.store(limits.total, Ordering::Relaxed);
    }

    fn limits(&self) -> FileLimits {
        FileLimits {
            per_origin: self.max_bytes.load(Ordering::Relaxed),
            total: self.total_bytes.load(Ordering::Relaxed),
        }
    }

    /// The files past the limits go (M5): a lower limit takes effect
    /// without waiting for the next image.
    pub(crate) async fn evict(&self) {
        match self.store.evict_cached_files(self.limits()).await {
            Ok(gone) => self.delete_gone(&gone).await,
            Err(e) => tracing::warn!(error = %e, "cannot hold the cached images to their limits"),
        }
    }

    /// Delete the files `gone` names, each of its origin.
    async fn delete_gone(&self, gone: &[(ServerId, String)]) {
        remove_gone(&self.dir, gone).await;
    }

    /// `origin`'s directory: a server id is a name of its own, never a
    /// path.
    fn origin_dir(&self, origin: &ServerId) -> PathBuf {
        self.dir.join(origin.as_str())
    }

    /// Delete `files` of `origin`'s; one already gone is no matter.
    pub(crate) async fn delete_files(&self, origin: &ServerId, files: &[String]) {
        remove_files(&self.dir, origin, files).await;
    }

    /// Sweep the files no row names, once [`ORPHAN_SWEEP_EVERY`] has
    /// passed since the last sweep: at the replica's tick.
    pub(crate) async fn sweep_orphans_if_due(&self) {
        {
            let mut swept = self.swept.lock();
            if swept.is_some_and(|at| at.elapsed() < ORPHAN_SWEEP_EVERY) {
                return;
            }
            *swept = Some(std::time::Instant::now());
        }
        self.sweep_orphans().await;
    }

    /// Delete every file under an origin's directory that no row of that
    /// origin's names (Z8-03): a part a stopped process or a failed rename
    /// left, or an image written and never accounted for. Every image's
    /// keeping is held off meanwhile, so none being written is taken for
    /// one. Only a real directory named as a server id is an origin's: a
    /// link, a file, or a directory of another name is passed over, and
    /// so is a directory within an origin's, so nothing outside the cache
    /// is ever deleted. What it deleted, and what it passed over.
    pub(crate) async fn sweep_orphans(&self) -> Swept {
        let mut swept = Swept::default();
        let Ok(_all) = self
            .keeping
            .clone()
            .acquire_many_owned(MAX_KEEPING as u32)
            .await
        else {
            return swept;
        };
        let Ok(mut origins) = tokio::fs::read_dir(&self.dir).await else {
            return swept;
        };
        while let Ok(Some(entry)) = origins.next_entry().await {
            // Not followed: a link's file type is a link's.
            let is_dir = entry.file_type().await.is_ok_and(|kind| kind.is_dir());
            let origin = entry
                .file_name()
                .to_str()
                .and_then(|name| ServerId::parse(name).ok());
            let (true, Some(origin)) = (is_dir, origin) else {
                tracing::warn!(
                    entry = ?entry.file_name(),
                    "not a paired server's cached images: left alone"
                );
                swept.skipped += 1;
                continue;
            };
            let named: HashSet<String> = match self.store.cached_file_names(&origin).await {
                Ok(named) => named.into_iter().collect(),
                Err(e) => {
                    tracing::warn!(%origin, error = %e, "cannot list a paired server's cached images");
                    continue;
                }
            };
            let Ok(mut files) = tokio::fs::read_dir(entry.path()).await else {
                continue;
            };
            let mut orphans: Vec<OsString> = Vec::new();
            while let Ok(Some(file)) = files.next_entry().await {
                if file.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                    swept.skipped += 1;
                    continue;
                }
                let name = file.file_name();
                if !name.to_str().is_some_and(|name| named.contains(name)) {
                    orphans.push(name);
                }
            }
            swept.deleted += remove_files(&self.dir, &origin, &orphans).await;
        }
        if swept.deleted > 0 {
            tracing::info!(
                gone = swept.deleted,
                "deleted cached images no record names"
            );
        }
        swept
    }

    /// Delete every file of `origin`'s, and its directory.
    pub(crate) async fn delete_origin(&self, origin: &ServerId) {
        let dir = self.origin_dir(origin);
        if let Err(e) = tokio::fs::remove_dir_all(&dir).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%origin, error = %e, "cannot delete a paired server's cached images");
        }
    }

    /// Image `artwork` of `origin`'s from its file, if it is kept and
    /// readable.
    async fn read_file(&self, origin: &ServerId, artwork: &str) -> Option<Image> {
        let kept = self
            .store
            .cached_file(origin, artwork)
            .await
            .inspect_err(|e| tracing::warn!(%origin, error = %e, "cannot look a cached image up"))
            .ok()??;
        match tokio::fs::read(self.origin_dir(origin).join(&kept.file)).await {
            Ok(bytes) => Some(Image {
                bytes,
                content_type: kept.content_type,
            }),
            Err(e) => {
                tracing::warn!(%origin, error = %e, "a cached image's file cannot be read");
                None
            }
        }
    }

    /// Fetch image `artwork` from `origin` over `dialed`, and keep it as a
    /// file; files past the limits go. What is not an image, by its type
    /// and its first bytes, is neither kept nor served (L7): `NotFound`.
    pub(crate) async fn fetch(
        &self,
        origin: &ServerId,
        dialed: &Dialed,
        artwork: &str,
    ) -> Result<Image, DialError> {
        let (content_type, bytes) = dialed.artwork(artwork).await?;
        if !content_type.starts_with("image/") || !crate::artwork::is_raster(&bytes) {
            tracing::warn!(%origin, content_type, "a paired server's image is not one");
            return Err(DialError::NotFound);
        }
        self.fetched(origin, artwork);
        if let Err(e) = self.keep_file(origin, artwork, &content_type, &bytes).await {
            tracing::warn!(%origin, error = %e, "cannot keep a paired server's image");
        }
        Ok(Image {
            bytes,
            content_type,
        })
    }

    async fn keep_file(
        &self,
        origin: &ServerId,
        artwork: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        // One past a limit on its own would only go again at once.
        let limits = self.limits();
        if bytes.len() as u64 > limits.per_origin.min(limits.total) {
            return Ok(());
        }
        let Ok(permit) = self.keeping.clone().try_acquire_owned() else {
            tracing::debug!(
                %origin,
                "images are being kept: one more is served, not kept"
            );
            return Ok(());
        };
        let keeping = Keeping {
            store: self.store.clone(),
            root: self.dir.clone(),
            origin: origin.clone(),
            artwork: artwork.to_owned(),
            content_type: content_type.to_owned(),
            bytes: bytes.to_vec(),
            limits,
            _permit: permit,
        };
        // On work of its own (Z8-03): a fetch dropped part way, a sweep's
        // sibling failing or a request's wait running out, leaves the file
        // accounted for or gone, and its place among the keepings held
        // until then.
        tokio::spawn(keep(keeping))
            .await
            .map_err(|e| format!("the image was not kept: {e}"))?
    }

    /// Cached item `id`, available: `NotServed` once its library or pair
    /// went, `NotFound` when nothing is cached under it. Its library is
    /// `None` when the cached text is not a library id this build reads;
    /// the item is served all the same.
    async fn available(
        &self,
        id: &MediaId,
    ) -> Result<(ServerId, RemoteItem, Option<LibraryId>), CatalogError> {
        let (origin, remote) = id.remote().ok_or_else(|| foreign(id))?;
        let cached = self
            .store
            .cached_item(&origin, &remote.to_string())
            .await
            .map_err(store_failure)?
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))?;
        if cached.unavailable {
            return Err(CatalogError::NotServed(id.to_string()));
        }
        if items::kind(cached.item.kind) != Some(id.kind()) {
            return Err(CatalogError::NotFound(id.to_string()));
        }
        Ok((origin, cached.item, cached.library))
    }

    /// The title `remote` of `origin`'s is a copy of ([`Found::titles`]):
    /// its external ids, and an episode's show's with its season and
    /// number. A show not cached adds none.
    async fn title(
        &self,
        origin: &ServerId,
        remote: &RemoteItem,
    ) -> Result<Vec<ExternalId>, StoreError> {
        let mut ids = ExternalId::all(&remote.external_ids);
        if let (RemoteKind::Episode, Some(show), Some(season), Some(episode)) = (
            remote.kind,
            &remote.grandparent,
            remote.parent_index,
            remote.index,
        ) && let Some(show) = self.store.cached_item(origin, show).await?
        {
            ids.extend(episode_ids(
                &ExternalId::all(&show.item.external_ids),
                season,
                episode,
            ));
        }
        Ok(ids)
    }

    /// Whether `origin` is online: its items play now (P8-03).
    pub fn online(&self, origin: &ServerId) -> bool {
        self.links.online(origin)
    }

    /// What `origin` shared most recently, as [`Catalog::recently_added`]
    /// gives it for every origin: its own Home row (P8-02).
    pub async fn recently_added_from(
        &self,
        origin: &ServerId,
        limit: u32,
    ) -> Result<Vec<Item>, StoreError> {
        let recent = self.store.recent_cached(Some(origin), limit).await?;
        Ok(recent
            .iter()
            .filter_map(|(origin, item)| local(origin, item))
            .collect())
    }
}

/// What one sweep of the cached images found and did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Swept {
    /// The files deleted.
    pub(crate) deleted: usize,
    /// What was passed over: entries that are no paired server's
    /// directory, and directories within one.
    pub(crate) skipped: usize,
}

/// Delete `files` of `origin`'s under `root`; one already gone is no
/// matter. How many were deleted.
async fn remove_files(root: &Path, origin: &ServerId, files: &[impl AsRef<Path>]) -> usize {
    let dir = root.join(origin.as_str());
    let mut deleted = 0;
    for file in files {
        match tokio::fs::remove_file(dir.join(file)).await {
            Ok(()) => deleted += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(%origin, error = %e, "cannot delete a cached image"),
        }
    }
    deleted
}

/// Delete the files `gone` names under `root`, as `(origin, file)` rows
/// give them; a row whose origin is no server id names no file here.
async fn remove_gone(root: &Path, gone: &[(ServerId, String)]) {
    for (origin, file) in gone {
        remove_files(root, origin, std::slice::from_ref(file)).await;
    }
}

/// An image to keep, and its place among the keepings, held to the end.
struct Keeping {
    store: Store,
    /// Where every origin's directory is.
    root: PathBuf,
    origin: ServerId,
    artwork: String,
    content_type: String,
    bytes: Vec<u8>,
    limits: FileLimits,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Keep `keeping`'s image as a file of its own, then account for it; the
/// files past the limits, and the one it replaced, go. Each write is its
/// own file (Z8-04): two of one image at once never share a name, so what
/// the row counts is the file it names, and a delete takes only the file
/// its own write made or its row gave up. Not accounted for, its file
/// goes; none is kept that the limits do not count (M8-05).
async fn keep(keeping: Keeping) -> Result<(), String> {
    let Keeping {
        store,
        root,
        origin,
        artwork,
        content_type,
        bytes,
        limits,
        _permit,
    } = keeping;
    let dir = root.join(origin.as_str());
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| e.to_string())?;
    let file = format!("{}-{}", file_name(&artwork), uuid::Uuid::now_v7().simple());
    write_atomically(&dir, &file, &bytes)
        .await
        .map_err(|e| e.to_string())?;
    let kept = store
        .keep_cached_file(
            &origin,
            &artwork,
            &CachedFile {
                file: file.clone(),
                content_type,
            },
            bytes.len() as u64,
            limits,
        )
        .await;
    match kept {
        Ok(gone) => {
            remove_gone(&root, &gone).await;
            Ok(())
        }
        Err(e) => {
            remove_files(&root, &origin, &[file]).await;
            Err(e.to_string())
        }
    }
}

/// Write `bytes` as `file` in `dir`, whole or not at all: a part named for
/// this write alone, renamed into place; a part not renamed goes.
async fn write_atomically(dir: &Path, file: &str, bytes: &[u8]) -> std::io::Result<()> {
    let part = dir.join(format!("{file}.part"));
    let written = match tokio::fs::write(&part, bytes).await {
        Ok(()) => tokio::fs::rename(&part, dir.join(file)).await,
        Err(e) => Err(e),
    };
    if written.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    written
}

#[async_trait]
impl Catalog for PeerCache {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        let cached = self
            .store
            .cached_libraries(None)
            .await
            .map_err(store_failure)?;
        Ok(cached
            .into_iter()
            .filter_map(|l| {
                Some(Library {
                    id: LibraryId::federated(&l.origin, &l.library),
                    title: l.title,
                    kind: library_kind(&l.kind)?,
                    server: None,
                    sources: Vec::new(),
                })
            })
            .collect())
    }

    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        let (origin, remote) = library.remote().ok_or_else(|| foreign(library))?;
        let cached = self
            .store
            .cached_library(&origin, &remote)
            .await
            .map_err(store_failure)?
            .ok_or_else(|| CatalogError::NotFound(library.to_string()))?;
        let kind =
            top_kind(&cached.kind).ok_or_else(|| CatalogError::NotFound(library.to_string()))?;
        let (items, total) = self
            .store
            .cached_page(&origin, &cached.library, kind, page.offset, page.limit)
            .await
            .map_err(store_failure)?;
        Ok(ItemPage {
            items: locals(&origin, &items),
            total,
            left_out: Vec::new(),
        })
    }

    /// Whatever its items carry, and the user's watch state, both in
    /// this server's own database.
    async fn browsing(&self, library: &Library) -> Result<Browsing, CatalogError> {
        Ok(Browsing::cached(library.kind))
    }

    async fn filter_values(&self, library: &Library) -> Result<ItemFilterValues, CatalogError> {
        let (origin, cached, kind) = self.cached_of(&library.id).await?;
        let of = CachedLibraryOf {
            origin: &origin,
            library: &cached,
            kind,
        };
        let browsing = Browsing::cached(library.kind);
        let mut values = self.store.cached_values(of).await.map_err(store_failure)?;
        let offered = |part| browsing.filters.contains(&part);
        if !offered(FilterPart::Resolutions) {
            values.resolutions.clear();
        }
        if !offered(FilterPart::Years) {
            values.years.clear();
        }
        if !offered(FilterPart::ContentRatings) {
            values.content_ratings.clear();
        }
        values
            .dynamic_ranges
            .retain(|r| browsing.dynamic_ranges.contains(&r.value));
        values.sorts = browsing.sorts;
        values.filters = browsing.filters;
        Ok(values)
    }

    async fn query_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        let (origin, cached, kind) = self.cached_of(library).await?;
        let of = CachedLibraryOf {
            origin: &origin,
            library: &cached,
            kind,
        };
        let seen = match &query.viewer {
            Some(viewer) if query.needs_viewer() => self.seen(&origin, viewer).await?,
            _ => Vec::new(),
        };
        let (items, total) = self
            .store
            .cached_sorted(
                of,
                query.sort,
                &query.filter,
                &seen,
                page.offset,
                page.limit,
            )
            .await
            .map_err(store_failure)?;
        Ok(ItemPage {
            items: locals(&origin, &items),
            total,
            left_out: Vec::new(),
        })
    }

    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        let (origin, remote, _) = self.available(id).await?;
        let item = local(&origin, &remote).ok_or_else(|| CatalogError::NotFound(id.to_string()))?;
        let children = self
            .store
            .cached_children(&origin, &remote.id, self.browse)
            .await
            .map_err(store_failure)?;
        let children = within_browse(&remote.id, children)?;
        Ok(ItemWithChildren {
            item,
            children: locals(&origin, &children),
            external_ids: ExternalId::all(&remote.external_ids),
            markers: Vec::new(),
        })
    }

    async fn episodes(&self, show: &MediaId) -> Result<Vec<Item>, CatalogError> {
        let (origin, remote, _) = self.available(show).await?;
        let episodes = self
            .store
            .cached_grandchildren(&origin, &remote.id, "episode", self.browse)
            .await
            .map_err(store_failure)?;
        let episodes = within_browse(&remote.id, episodes)?;
        Ok(locals(&origin, &episodes))
    }

    async fn tracks(&self, library: &LibraryId) -> Result<Vec<Item>, CatalogError> {
        let (origin, remote) = library.remote().ok_or_else(|| foreign(library))?;
        let tracks = self
            .store
            .cached_all(&origin, &remote, "track", self.browse)
            .await
            .map_err(store_failure)?;
        let tracks = within_browse(&remote.to_string(), tracks)?;
        Ok(locals(&origin, &tracks))
    }

    async fn external_ids(
        &self,
        id: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        Ok(ExternalId::all(&self.available(id).await?.1.external_ids))
    }

    async fn find_external(
        &self,
        kind: MediaKind,
        external_ids: &[spoolframe_types::ExternalId],
    ) -> Result<Option<MediaId>, CatalogError> {
        let found = self
            .store
            .find_cached_external(kind.as_str(), external_ids)
            .await
            .map_err(store_failure)?;
        Ok(found.and_then(|(origin, item)| items::media_id(&origin, kind, &item)))
    }

    async fn item_kept(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        let (origin, remote) = id.remote().ok_or_else(|| foreign(id))?;
        let cached = self
            .store
            .cached_item(&origin, &remote.to_string())
            .await
            .map_err(store_failure)?
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))?;
        if !cached.unavailable {
            let reach = if self.online(&origin) {
                Reach::Here
            } else {
                Reach::Offline
            };
            return Ok((self.item(id).await?, reach));
        }
        let item = local(&origin, &cached.item)
            .filter(|item| item.id().kind() == id.kind())
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))?;
        let kept = ItemWithChildren {
            item,
            children: Vec::new(),
            external_ids: ExternalId::all(&cached.item.external_ids),
            markers: Vec::new(),
        };
        Ok((kept, Reach::Gone))
    }

    /// Offline, its origin is dialled first, within a play's wait.
    async fn item_to_play(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        let kept = self.item_kept(id).await?;
        if kept.1 != Reach::Offline {
            return Ok(kept);
        }
        let Some(federation) = self.plays.get().and_then(Weak::upgrade) else {
            return Ok(kept);
        };
        if !federation.reach_for_play(id).await {
            return Ok(kept);
        }
        self.item_kept(id).await
    }

    async fn library_of(&self, id: &MediaId) -> Result<Option<LibraryId>, CatalogError> {
        let (origin, _, library) = self.available(id).await?;
        Ok(library.map(|library| LibraryId::federated(&origin, &library)))
    }

    /// Each kind asked for, by title, year and library, over the cache
    /// alone: no paired server is asked anything. A library scope that is
    /// not a paired server's finds nothing here, nor do people, whose
    /// items are not shared. Each hit's title is its replicated external
    /// ids, and an episode's show's with its season and number, as the
    /// watch state's title key has them: what the server's search merges
    /// a title found here and on this server by (P8-05).
    async fn search(&self, query: &SearchQuery) -> Result<Found, CatalogError> {
        let scope = match &query.library {
            Some(library) => match library.remote() {
                Some((origin, remote)) => Some((origin, remote)),
                None => {
                    return Ok(Found::of(
                        query.kinds.iter().map(|&k| FoundGroup::empty(k)).collect(),
                    ));
                }
            },
            None => None,
        };
        let mut groups = Vec::with_capacity(query.kinds.len());
        let mut titles = HashMap::new();
        for &kind in &query.kinds {
            let Some(name) = search_kind(kind) else {
                groups.push(FoundGroup::empty(kind));
                continue;
            };
            let (found, total) = self
                .store
                .search_cached(
                    name,
                    &query.text,
                    query.year,
                    scope.as_ref().map(|(o, l)| (o, l)),
                    query.limit,
                )
                .await
                .map_err(store_failure)?;
            let mut items = Vec::with_capacity(found.len());
            for (origin, remote) in &found {
                let Some(item) = local(origin, remote) else {
                    continue;
                };
                titles.insert(
                    item.id().clone(),
                    self.title(origin, remote).await.map_err(store_failure)?,
                );
                items.push(item);
            }
            groups.push(FoundGroup {
                kind,
                items,
                people: Vec::new(),
                total,
            });
        }
        Ok(Found { groups, titles })
    }

    /// People are the origin's: their items are not shared.
    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        Err(CatalogError::NotFound(id.to_string()))
    }

    /// A paired server's item has no file here: it plays from its origin
    /// (P8-04), never from this server's disk.
    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        Err(CatalogError::NotServed(id.to_string()))
    }

    /// The films, shows and albums cached most recently, of every paired
    /// server: when this server first cached them, not when their origin
    /// added them.
    async fn recently_added(&self, limit: u32) -> Result<Vec<Item>, CatalogError> {
        let recent = self
            .store
            .recent_cached(None, limit)
            .await
            .map_err(store_failure)?;
        Ok(recent
            .iter()
            .filter_map(|(origin, item)| local(origin, item))
            .collect())
    }

    async fn authorize_artwork(&self, id: &ArtworkId) -> Result<(), CatalogError> {
        let (origin, remote) = id.remote().ok_or_else(|| foreign(id))?;
        let named = self
            .store
            .cached_artwork_named(&origin, &remote.to_string())
            .await
            .map_err(store_failure)?;
        if named {
            Ok(())
        } else {
            Err(CatalogError::NotFound(id.to_string()))
        }
    }

    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        self.authorize_artwork(id).await?;
        let (origin, remote) = id.remote().ok_or_else(|| foreign(id))?;
        let remote = remote.to_string();
        if let Some(image) = self.read_file(&origin, &remote).await {
            return Ok(image);
        }
        let unreachable = |e: String| CatalogError::Unreachable {
            url: format!("paired server {origin}"),
            call: "artwork".into(),
            source: e.into(),
        };
        let peer = self
            .store
            .live_peer_by_server_id(&origin)
            .await
            .map_err(store_failure)?
            .ok_or_else(|| unreachable("it is not paired".into()))?;
        let dialed = self
            .links
            .pinned(&peer)
            .ok_or_else(|| unreachable("it is offline".into()))?;
        match self.fetch(&origin, &dialed, &remote).await {
            Ok(image) => Ok(image),
            Err(DialError::NotShared | DialError::NotFound) => {
                Err(CatalogError::NotFound(id.to_string()))
            }
            Err(e) => Err(unreachable(e.to_string())),
        }
    }
}

#[cfg(test)]
mod browse_tests;

#[cfg(test)]
mod tests {
    use spoolframe_protocol::federation::RemoteKind;

    use super::*;
    use crate::store::federation::NewPeer;
    use crate::store::federation_cache::{CacheSynced, OriginLimits};
    use crate::store::test_helpers::{TestStore, state_dir, test_store};

    const ORIGIN: &str = "aaaaaaaaaaaaaaaa";

    fn remote(
        id: &str,
        kind: RemoteKind,
        parent: Option<&str>,
        grandparent: Option<&str>,
        index: Option<u32>,
    ) -> RemoteItem {
        RemoteItem {
            id: id.into(),
            kind,
            title: id.into(),
            parent: parent.map(str::to_owned),
            grandparent: grandparent.map(str::to_owned),
            parent_title: None,
            grandparent_title: None,
            index,
            parent_index: index.map(|_| 1),
            year: None,
            date: None,
            // Padding, so each body is a few hundred bytes.
            summary: Some("s".repeat(200)),
            content_rating: None,
            duration_ms: None,
            count: None,
            genres: Vec::new(),
            artwork: Vec::new(),
            external_ids: Vec::new(),
            sort_title: None,
            released: None,
            added_at: None,
            rating_tenths: None,
            audience_rating_tenths: None,
            rating_source: None,
            audience_rating_source: None,
            size: None,
            resolution: None,
            dynamic_range: None,
            hash: String::new(),
        }
        .hashed()
    }

    /// A show of one season of four episodes in Shows (`plex:2`), and an
    /// artist of one album of four tracks in Music (`plex:3`), cached
    /// from the origin, whole, within the sync limits.
    async fn cached_hierarchies(test: &str) -> (TestStore, crate::store::federation::PeerId) {
        let store = test_store(test).await;
        let peer = store
            .add_peer(
                NewPeer {
                    server_id: &ORIGIN.parse().unwrap(),
                    endpoint_id: &spoolframe_protocol::EndpointKey::from_bytes([0x0a; 32]),
                    display_name: "Alice's server",
                    addrs: &[],
                    relays: &[],
                },
                "bob",
            )
            .await
            .unwrap();
        let key = store
            .federation_peer(&peer.id)
            .await
            .unwrap()
            .unwrap()
            .endpoint_id;
        let show = remote("plex:show:1", RemoteKind::Show, None, None, None);
        let season = remote(
            "plex:season:2",
            RemoteKind::Season,
            Some(&show.id),
            None,
            Some(1),
        );
        let episodes = (10..14).map(|n| {
            remote(
                &format!("plex:episode:{n}"),
                RemoteKind::Episode,
                Some(&season.id),
                Some(&show.id),
                Some(n),
            )
        });
        let shows: Vec<RemoteItem> = [show.clone(), season.clone()]
            .into_iter()
            .chain(episodes)
            .collect();
        let artist = remote("plex:artist:5", RemoteKind::Artist, None, None, None);
        let album = remote(
            "plex:album:6",
            RemoteKind::Album,
            Some(&artist.id),
            None,
            None,
        );
        let tracks = (20..24).map(|n| {
            remote(
                &format!("plex:track:{n}"),
                RemoteKind::Track,
                Some(&album.id),
                Some(&artist.id),
                Some(n),
            )
        });
        let music: Vec<RemoteItem> = [artist.clone(), album.clone()]
            .into_iter()
            .chain(tracks)
            .collect();
        for (library, title, name, items) in [
            ("plex:2", "Shows", "shows", shows),
            ("plex:3", "Music", "music", music),
        ] {
            let library: spoolframe_types::LibraryId = library.parse().unwrap();
            store
                .cache_library(&ORIGIN.parse().unwrap(), &peer.id, &library, title, name)
                .await
                .unwrap();
            store
                .begin_cache_sync(&ORIGIN.parse().unwrap(), &library)
                .await
                .unwrap();
            store
                .stage_cache_page(&ORIGIN.parse().unwrap(), &library, &items, &[])
                .await
                .unwrap();
            let synced = store
                .finish_cache_sync(
                    &ORIGIN.parse().unwrap(),
                    (&peer.id, &key.to_string()),
                    &library,
                    "c1",
                    true,
                    OriginLimits::NONE,
                )
                .await
                .unwrap();
            assert_eq!(synced, CacheSynced::Written);
        }
        (store, peer.id)
    }

    /// The cache over `store`, browsing at most `limits` at once.
    async fn cache(test: &str, store: &TestStore, limits: BrowseLimits) -> PeerCache {
        let dir = state_dir(&format!("{test}-art")).await;
        PeerCache::new(
            store.store.clone(),
            dir.as_ref().join("peers"),
            FileLimits {
                per_origin: u64::MAX,
                total: u64::MAX,
            },
            Arc::new(Links::default()),
        )
        .with_browse_limits(limits)
    }

    fn fed(id: &str) -> MediaId {
        MediaId::federated(&ORIGIN.parse().unwrap(), &id.parse().unwrap())
    }

    /// [`ORIGIN`], as a server id.
    fn origin() -> ServerId {
        ServerId::parse(ORIGIN).unwrap()
    }

    /// The files in `origin`'s directory of `cache`'s, by name.
    async fn files_of(cache: &PeerCache, origin: &ServerId) -> Vec<String> {
        let mut names = Vec::new();
        let Ok(mut dir) = tokio::fs::read_dir(cache.origin_dir(origin)).await else {
            return names;
        };
        while let Some(entry) = dir.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names
    }

    /// M8-05: with [`MAX_KEEPING`] images being written, one more is not
    /// written at all; once they are done it is kept as its file alone,
    /// no part left beside it.
    #[tokio::test]
    async fn past_the_images_being_kept_one_more_is_not_written() {
        let (store, _) = cached_hierarchies("fed-cache-keeping").await;
        let cache = cache("fed-cache-keeping", &store, BrowseLimits::default()).await;
        let held = cache
            .keeping
            .acquire_many(MAX_KEEPING as u32)
            .await
            .unwrap();
        cache
            .keep_file(&origin(), "image:poster:1", "image/png", b"png")
            .await
            .unwrap();
        assert!(files_of(&cache, &ORIGIN.parse().unwrap()).await.is_empty());
        assert_eq!(
            store
                .cached_file(&ORIGIN.parse().unwrap(), "image:poster:1")
                .await
                .unwrap(),
            None
        );
        drop(held);
        cache
            .keep_file(&origin(), "image:poster:1", "image/png", b"png")
            .await
            .unwrap();
        let kept = store
            .cached_file(&ORIGIN.parse().unwrap(), "image:poster:1")
            .await
            .unwrap()
            .expect("kept");
        assert_eq!(
            files_of(&cache, &ORIGIN.parse().unwrap()).await,
            [kept.file]
        );
    }

    /// Z8-04: an image kept again is a file of its own, and the one it
    /// replaced goes: the file left is the one the row names, of the
    /// bytes kept last.
    #[tokio::test]
    async fn an_image_kept_again_replaces_its_file() {
        let (store, _) = cached_hierarchies("fed-cache-again").await;
        let cache = cache("fed-cache-again", &store, BrowseLimits::default()).await;
        let small = vec![1u8; 10];
        let large = vec![2u8; 1000];
        for body in [&small, &large] {
            cache
                .keep_file(&origin(), "image:poster:1", "image/png", body)
                .await
                .unwrap();
        }
        let kept = store
            .cached_file(&ORIGIN.parse().unwrap(), "image:poster:1")
            .await
            .unwrap()
            .expect("kept");
        assert_eq!(
            files_of(&cache, &ORIGIN.parse().unwrap()).await,
            std::slice::from_ref(&kept.file)
        );
        let on_disk = tokio::fs::read(cache.origin_dir(&origin()).join(&kept.file))
            .await
            .unwrap();
        assert_eq!(on_disk, large);
    }

    /// Z8-03: a fetch dropped as its image is being kept leaves the image
    /// accounted for, its keeping run to its end on work of its own.
    #[tokio::test]
    async fn an_image_whose_fetch_is_dropped_is_kept_whole() {
        let (store, _) = cached_hierarchies("fed-cache-dropped").await;
        let cache = cache("fed-cache-dropped", &store, BrowseLimits::default()).await;
        // Polled once, so its keeping has begun, then dropped: on a slow
        // machine it may have ended within that poll, kept all the same.
        let origin = origin();
        let mut keeping = Box::pin(cache.keep_file(&origin, "image:poster:1", "image/png", b"png"));
        let _ = futures_util::poll!(keeping.as_mut());
        drop(keeping);
        // Every keeping ended.
        drop(
            cache
                .keeping
                .acquire_many(MAX_KEEPING as u32)
                .await
                .unwrap(),
        );
        let kept = store
            .cached_file(&ORIGIN.parse().unwrap(), "image:poster:1")
            .await
            .unwrap()
            .expect("kept whole");
        assert_eq!(
            files_of(&cache, &ORIGIN.parse().unwrap()).await,
            [kept.file]
        );
    }

    /// Z8-03: the sweep deletes what no row names, a part and a file
    /// never accounted for, and leaves the files kept.
    #[tokio::test]
    async fn the_sweep_deletes_the_files_no_row_names() {
        let (store, _) = cached_hierarchies("fed-cache-orphans").await;
        let cache = cache("fed-cache-orphans", &store, BrowseLimits::default()).await;
        cache
            .keep_file(&origin(), "image:poster:1", "image/png", b"png")
            .await
            .unwrap();
        let dir = cache.origin_dir(&origin());
        for stray in ["abc-1.part", "abc-2"] {
            tokio::fs::write(dir.join(stray), b"x").await.unwrap();
        }
        assert_eq!(cache.sweep_orphans().await.deleted, 2);
        let kept = store
            .cached_file(&ORIGIN.parse().unwrap(), "image:poster:1")
            .await
            .unwrap()
            .expect("kept");
        assert_eq!(
            files_of(&cache, &ORIGIN.parse().unwrap()).await,
            [kept.file]
        );
    }

    /// A link at the cache's root named as a server, to a directory
    /// outside it: the sweep never follows it, and what it leads to stays.
    #[tokio::test]
    async fn the_sweep_leaves_what_a_symlinked_origin_leads_to() {
        let (store, _) = cached_hierarchies("fed-cache-sweep-link").await;
        let cache = cache("fed-cache-sweep-link", &store, BrowseLimits::default()).await;
        let outside = cache.dir.parent().unwrap().join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        tokio::fs::create_dir_all(&cache.dir).await.unwrap();
        tokio::fs::write(outside.join("keep.me"), b"x")
            .await
            .unwrap();
        tokio::fs::symlink(&outside, cache.dir.join("bbbbbbbbbbbbbbbb"))
            .await
            .unwrap();
        let swept = cache.sweep_orphans().await;
        assert!(
            tokio::fs::try_exists(outside.join("keep.me"))
                .await
                .unwrap()
        );
        assert_eq!(
            swept,
            Swept {
                deleted: 0,
                skipped: 1
            }
        );
    }

    /// A directory at the cache's root not named as a server is no
    /// origin's: what is in it stays.
    #[tokio::test]
    async fn the_sweep_passes_over_a_directory_not_named_as_a_server() {
        let (store, _) = cached_hierarchies("fed-cache-sweep-other").await;
        let cache = cache("fed-cache-sweep-other", &store, BrowseLimits::default()).await;
        let other = cache.dir.join("not-a-server");
        tokio::fs::create_dir_all(&other).await.unwrap();
        tokio::fs::write(other.join("x"), b"x").await.unwrap();
        let swept = cache.sweep_orphans().await;
        assert!(tokio::fs::try_exists(other.join("x")).await.unwrap());
        assert_eq!(swept.skipped, 1);
    }

    fn fed_library(id: &str) -> LibraryId {
        LibraryId::federated(&ORIGIN.parse().unwrap(), &id.parse().unwrap())
    }

    /// The refusal: too large, naming what was browsed.
    fn refused(what: &str, e: CatalogError) -> bool {
        matches!(e, CatalogError::TooLarge { what: item, .. } if item == what)
    }

    /// Y8-01: a season of more episodes than are browsed at once, or of
    /// more bytes of them, is refused as the client's `Item`, counted
    /// before a body is read; one within the limits is browsed whole.
    #[tokio::test]
    async fn a_parent_of_more_children_than_are_browsed_at_once_is_refused() {
        let (store, _) = cached_hierarchies("fed-browse-children").await;
        let four_items = BrowseLimits {
            items: 4,
            bytes: u64::MAX,
        };
        let season = fed("plex:season:2");
        let found = cache("fed-browse-children", &store, four_items)
            .await
            .item(&season)
            .await
            .unwrap();
        assert_eq!(found.children.len(), 4);
        for limits in [
            BrowseLimits {
                items: 3,
                bytes: u64::MAX,
            },
            // Four bodies of a few hundred bytes each.
            BrowseLimits {
                items: 4,
                bytes: 1000,
            },
        ] {
            let e = cache("fed-browse-children", &store, limits)
                .await
                .item(&season)
                .await
                .expect_err("past the limits");
            assert!(refused("plex:season:2", e));
        }
        // The show itself, of one season, is browsed under any of them.
        cache(
            "fed-browse-children",
            &store,
            BrowseLimits {
                items: 1,
                bytes: 1000,
            },
        )
        .await
        .item(&fed("plex:show:1"))
        .await
        .unwrap();
    }

    /// Y8-01: a show's episodes, every season's at once, are held to the
    /// same limits.
    #[tokio::test]
    async fn a_show_of_more_episodes_than_are_browsed_at_once_is_refused() {
        let (store, _) = cached_hierarchies("fed-browse-episodes").await;
        let show = fed("plex:show:1");
        let episodes = cache(
            "fed-browse-episodes",
            &store,
            BrowseLimits {
                items: 4,
                bytes: u64::MAX,
            },
        )
        .await
        .episodes(&show)
        .await
        .unwrap();
        assert_eq!(episodes.len(), 4);
        let e = cache(
            "fed-browse-episodes",
            &store,
            BrowseLimits {
                items: 3,
                bytes: u64::MAX,
            },
        )
        .await
        .episodes(&show)
        .await
        .expect_err("past the limits");
        assert!(refused("plex:show:1", e));
    }

    /// Y8-01: a music library's tracks, every album's at once (All,
    /// PX-43), are held to the same limits; its albums browse still.
    #[tokio::test]
    async fn a_library_of_more_tracks_than_are_browsed_at_once_is_refused() {
        let (store, _) = cached_hierarchies("fed-browse-tracks").await;
        let music = fed_library("plex:3");
        let tracks = cache(
            "fed-browse-tracks",
            &store,
            BrowseLimits {
                items: 4,
                bytes: u64::MAX,
            },
        )
        .await
        .tracks(&music)
        .await
        .unwrap();
        assert_eq!(tracks.len(), 4);
        let three = cache(
            "fed-browse-tracks",
            &store,
            BrowseLimits {
                items: 3,
                bytes: u64::MAX,
            },
        )
        .await;
        let e = three.tracks(&music).await.expect_err("past the limits");
        assert!(refused("plex:3", e));
        // The album, of four tracks, is past them too; the artist, of one
        // album, is not.
        assert!(refused(
            "plex:album:6",
            three
                .item(&fed("plex:album:6"))
                .await
                .expect_err("past the limits")
        ));
        three.item(&fed("plex:artist:5")).await.unwrap();
    }

    /// The review of Y8-01: a music library of 50,000 tracks, each body
    /// as a real track's measures and some, browses whole for All under
    /// the default limits.
    #[tokio::test]
    async fn a_library_of_fifty_thousand_tracks_browses_for_all() {
        let store = test_store("fed-browse-fifty-thousand").await;
        let peer = store
            .add_peer(
                NewPeer {
                    server_id: &ORIGIN.parse().unwrap(),
                    endpoint_id: &spoolframe_protocol::EndpointKey::from_bytes([0x0a; 32]),
                    display_name: "Alice's server",
                    addrs: &[],
                    relays: &[],
                },
                "bob",
            )
            .await
            .unwrap();
        let key = store
            .federation_peer(&peer.id)
            .await
            .unwrap()
            .unwrap()
            .endpoint_id;
        store
            .cache_library(
                &ORIGIN.parse().unwrap(),
                &peer.id,
                &"plex:3".parse::<spoolframe_types::LibraryId>().unwrap(),
                "Music",
                "music",
            )
            .await
            .unwrap();
        store
            .begin_cache_sync(&ORIGIN.parse().unwrap(), &"plex:3".parse().unwrap())
            .await
            .unwrap();
        let track = |n: u32| {
            RemoteItem {
                id: format!("plex:track:{n}"),
                kind: RemoteKind::Track,
                title: format!("Track {n}: a title about as long as a real one"),
                parent: Some(format!("plex:album:{}", n / 12)),
                grandparent: Some(format!("plex:artist:{}", n / 120)),
                parent_title: Some("An album title of the usual length".into()),
                grandparent_title: Some("An artist's name".into()),
                index: Some(n % 12),
                parent_index: Some(1),
                year: Some(2001),
                date: None,
                summary: None,
                content_rating: None,
                duration_ms: Some(240_000),
                count: None,
                genres: vec!["Electronic".into()],
                artwork: vec![spoolframe_protocol::federation::RemoteArtwork {
                    id: format!("plex:/library/metadata/{}/thumb/1700000000", n / 12),
                    kind: spoolframe_protocol::federation::RemoteArtworkKind::Poster,
                }],
                external_ids: vec![format!("mbid://a1b2c3d4-e5f6-7890-abcd-ef12345{n:05}")],
                sort_title: None,
                released: None,
                added_at: None,
                rating_tenths: None,
                audience_rating_tenths: None,
                rating_source: None,
                audience_rating_source: None,
                size: None,
                resolution: None,
                dynamic_range: None,
                hash: String::new(),
            }
            .hashed()
        };
        let body = serde_json::to_string(&track(49_999)).unwrap().len();
        assert!(body >= 600, "a track's body is {body} bytes");
        for page in 0..50 {
            let items: Vec<RemoteItem> = (page * 1000..(page + 1) * 1000).map(track).collect();
            store
                .stage_cache_page(
                    &ORIGIN.parse().unwrap(),
                    &"plex:3".parse().unwrap(),
                    &items,
                    &[],
                )
                .await
                .unwrap();
        }
        let synced = store
            .finish_cache_sync(
                &ORIGIN.parse().unwrap(),
                (&peer.id, &key.to_string()),
                &"plex:3".parse().unwrap(),
                "c1",
                true,
                OriginLimits::NONE,
            )
            .await
            .unwrap();
        assert_eq!(synced, CacheSynced::Written);
        let tracks = cache("fed-browse-fifty-thousand", &store, BrowseLimits::default())
            .await
            .tracks(&fed_library("plex:3"))
            .await
            .unwrap();
        assert_eq!(tracks.len(), 50_000);
    }
}
