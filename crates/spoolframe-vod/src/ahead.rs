//! Work done ahead of any play over every library: one walk of the
//! catalog ([`AheadWalk`]) feeds each job's worker ([`AheadWorker`]),
//! the keyframes read ahead ([`crate::index_ahead`]) and the background
//! OCR ([`crate::ocr_ahead`]).
//!
//! The walk's order is previews' made ahead (`spoolframe_bulk::previews::ahead`):
//! the catalog's newest items every [`NEWEST_EVERY`], and every movie and
//! episode of every library at start, when a job is turned on, when the
//! catalog changes, and every [`ALL_EVERY`]. The newest go ahead of the
//! rest each time. An item walked is one [`Item`] for every job, so its
//! file is asked of the catalog once, by whichever job reaches it first.
//!
//! A worker takes its items one at a time, and looks at a file again only
//! once it changed (its size or modification time) since its job last
//! settled it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use spoolframe_catalog::Catalog;
use spoolframe_types::{MediaId, MediaKind};
use tokio::sync::{Notify, OnceCell, watch};

use crate::encode::Encoding;

mod listing;

pub use listing::{FIRST, LibraryEpisodes, candidates};

/// How often the newest items are queued.
pub const NEWEST_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often every library is walked.
pub const ALL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How often the walk looks at whether one is due.
const TICK: Duration = Duration::from_secs(30);

/// A movie or episode walked, its file asked of the catalog once for
/// every job ([`Item::path`]).
#[derive(Debug, Clone)]
pub(crate) struct Item {
    id: MediaId,
    path: Arc<OnceCell<Option<PathBuf>>>,
}

impl Item {
    fn new(id: MediaId) -> Self {
        Self {
            id,
            path: Arc::default(),
        }
    }

    /// Its file: asked of `catalog` by the first job that wants it, the
    /// rest sharing the answer. `None` when Plex or the mount is away
    /// (logged): the next walk asks again.
    async fn path(&self, catalog: &dyn Catalog) -> Option<&Path> {
        self.path
            .get_or_init(|| async {
                let id = &self.id;
                catalog
                    .media_path(id)
                    .await
                    .inspect_err(|e| tracing::debug!(%id, error = %e, "no file to work on ahead"))
                    .ok()
            })
            .await
            .as_deref()
    }
}

/// Items waiting, each once: what a walk queues, and a worker pops.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    items: VecDeque<Item>,
    queued: HashSet<MediaId>,
}

impl Queue {
    /// `items` first, in order, then what was queued before.
    fn ahead_of_the_rest(&mut self, items: impl Iterator<Item = Item>) {
        let before = std::mem::take(&mut self.items);
        self.queued.clear();
        for item in items.chain(before) {
            if self.queued.insert(item.id.clone()) {
                self.items.push_back(item);
            }
        }
    }

    fn pop(&mut self) -> Option<Item> {
        let item = self.items.pop_front()?;
        self.queued.remove(&item.id);
        Some(item)
    }

    fn clear(&mut self) {
        self.items.clear();
        self.queued.clear();
    }

    fn len(&self) -> usize {
        self.items.len()
    }
}

/// The catalog walked for every job, and what wakes the walk and the
/// workers: anything queued, a switch changed, a stop.
pub struct AheadWalk {
    catalog: Arc<dyn Catalog>,
    /// A TV library's episodes in pages; `None` walks show by show.
    episodes: Option<Arc<dyn LibraryEpisodes>>,
    wake: Arc<Notify>,
    fed: Mutex<Vec<Weak<dyn Fed>>>,
    /// Walk everything at the loop's next turn ([`AheadWalk::walk_again`]).
    again: AtomicBool,
}

impl std::fmt::Debug for AheadWalk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AheadWalk")
            .field("fed", &self.fed.lock().len())
            .finish_non_exhaustive()
    }
}

impl AheadWalk {
    /// The walk of `catalog`, started: walked again in full on each of
    /// `changes` (other libraries, or other servers).
    pub fn start(
        catalog: Arc<dyn Catalog>,
        episodes: Option<Arc<dyn LibraryEpisodes>>,
        changes: Option<watch::Receiver<u64>>,
    ) -> Arc<Self> {
        let walk = Arc::new(Self {
            catalog,
            episodes,
            wake: Arc::default(),
            fed: Mutex::default(),
            again: AtomicBool::new(false),
        });
        tokio::spawn(crate::catalog::scope::whole(
            "work made ahead walks every library",
            walk_loop(Arc::downgrade(&walk), walk.wake.clone(), changes),
        ));
        walk
    }

    /// Walk every library again now, as when a job is turned on, without
    /// forgetting what each settled: a test's next walk.
    #[doc(hidden)]
    pub fn walk_again(&self) {
        self.again.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    fn feed(&self, worker: Weak<dyn Fed>) {
        self.fed.lock().push(worker);
        self.wake.notify_waiters();
    }
}

/// A job's worker as the walk sees it, whatever its job.
trait Fed: Send + Sync {
    fn wants_walk(&self) -> bool;
    fn stopped(&self) -> bool;
    fn queue(&self, items: &[Item]);
}

/// A job done ahead of any play, item by item.
pub trait AheadJob: Send + Sync + Sized + 'static {
    /// What it does, in its log lines.
    const WHAT: &'static str;

    /// Whether it runs now, besides its switch.
    fn wanted(&self) -> bool {
        true
    }

    /// Whether its work reads the subtitle files beside a film too: then a
    /// settled file is looked at again when one is added, rewritten or
    /// removed, not only when the film changes.
    const SIDECARS: bool = false;

    /// Its work on one item's file, as it is now; whether the file is
    /// settled, not to be looked at again until it changes. Turned off or
    /// stopped ([`AheadWorker::going`]), it ends as soon as it can.
    fn work<'a>(
        &'a self,
        worker: &'a AheadWorker<Self>,
        id: &'a MediaId,
        path: &'a Path,
    ) -> BoxFuture<'a, bool>;
}

/// The file as it was when it was last settled: its size, its
/// modification time (ns), and for a job that reads them, its subtitle
/// files' [`spoolframe_media::sidecar_stamp`] (else 0).
type Stamp = (u64, u128, u64);

/// A job's worker: its switch, its queue, the files it settled.
pub struct AheadWorker<J> {
    job: J,
    walk: Arc<AheadWalk>,
    encoding: Encoding,
    on: AtomicBool,
    stopped: AtomicBool,
    queue: Mutex<Queue>,
    /// Files settled, as they were then: not looked at again until they
    /// change or the server restarts.
    seen: Mutex<HashMap<PathBuf, Stamp>>,
}

impl<J> std::fmt::Debug for AheadWorker<J> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AheadWorker")
            .field("on", &self.on)
            .finish_non_exhaustive()
    }
}

impl<J: AheadJob> AheadWorker<J> {
    /// `job`'s worker, on if `on`, fed by `walk`; woken besides by
    /// `changes` (whatever its job waits on), on each of which a job
    /// no longer wanted has its queue emptied.
    pub fn spawn(
        walk: &Arc<AheadWalk>,
        job: J,
        encoding: Encoding,
        changes: Option<watch::Receiver<u64>>,
        on: bool,
    ) -> Arc<Self> {
        let worker = Arc::new(Self {
            job,
            walk: walk.clone(),
            encoding,
            on: AtomicBool::new(on),
            stopped: AtomicBool::new(false),
            queue: Mutex::default(),
            seen: Mutex::default(),
        });
        let weak = Arc::downgrade(&worker);
        walk.feed(weak.clone());
        if let Some(changes) = changes {
            tokio::spawn(crate::catalog::scope::whole(
                "work made ahead follows every library's changes",
                follow(weak.clone(), changes),
            ));
        }
        tokio::spawn(crate::catalog::scope::whole(
            "work made ahead is for every library",
            work_loop(weak, walk.wake.clone()),
        ));
        worker
    }

    /// Its walk ([`AheadWalk::walk_again`]).
    #[doc(hidden)]
    pub fn walk(&self) -> &AheadWalk {
        &self.walk
    }

    pub fn job(&self) -> &J {
        &self.job
    }

    /// Whether it works: its switch is on and its job is wanted.
    pub fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst) && self.job.wanted()
    }

    /// Work from now on, or not: off empties the queue and ends the work
    /// in progress; on walks every library at once.
    pub fn set_on(&self, on: bool) {
        if self.on.swap(on, Ordering::SeqCst) != on {
            tracing::info!(on, "{}", J::WHAT);
        }
        if !on {
            self.queue.lock().clear();
        }
        self.walk.wake.notify_waiters();
    }

    /// Nothing more, and the work in progress ended: for a stopping
    /// server.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.queue.lock().clear();
        self.walk.wake.notify_waiters();
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Whether it goes on: on, and not stopped.
    pub fn going(&self) -> bool {
        !self.stopped() && self.on()
    }

    /// Items waiting.
    pub fn queued(&self) -> u64 {
        self.queue.lock().len() as u64
    }

    /// Files settled.
    pub fn settled(&self) -> u64 {
        self.seen.lock().len() as u64
    }

    /// The conversions running and playbacks being prepared.
    pub fn encoding(&self) -> &Encoding {
        &self.encoding
    }

    /// Empty the queue: nothing more until the next walk.
    pub fn clear(&self) {
        self.queue.lock().clear();
    }

    /// Resolves once `ready` holds, looked at again whenever anything it
    /// may read changes: a conversion starting or ending, `changes`, a
    /// switch, a stop.
    pub async fn wait_for(&self, changes: Option<watch::Receiver<u64>>, ready: impl Fn() -> bool) {
        let mut encoding = self.encoding.watch();
        let mut changes = changes;
        loop {
            let woken = self.walk.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if ready() {
                return;
            }
            let changed = async {
                match changes.as_mut() {
                    Some(changes) => {
                        let _ = changes.changed().await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = encoding.changed() => {}
                () = changed => {}
                () = &mut woken => {}
            }
        }
    }

    /// `item`'s work, if its file changed since it was settled.
    async fn work(&self, item: &Item) {
        let Some(path) = item.path(self.walk.catalog.as_ref()).await else {
            return;
        };
        let Ok((size, modified)) = crate::files::stamp(path).await else {
            return;
        };
        let sidecars = if J::SIDECARS {
            let media = path.to_owned();
            tokio::task::spawn_blocking(move || {
                #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
                let stamp = spoolframe_media::sidecar_stamp(&media);
                stamp
            })
            .await
            .unwrap_or(0)
        } else {
            0
        };
        let now = (size, modified, sidecars);
        if self.seen.lock().get(path) == Some(&now) {
            return;
        }
        if self.job.work(self, &item.id, path).await {
            self.seen.lock().insert(path.to_owned(), now);
        }
    }
}

impl<J: AheadJob> Fed for AheadWorker<J> {
    fn wants_walk(&self) -> bool {
        self.going()
    }

    fn stopped(&self) -> bool {
        AheadWorker::stopped(self)
    }

    fn queue(&self, items: &[Item]) {
        self.queue.lock().ahead_of_the_rest(items.iter().cloned());
        tracing::debug!(items = items.len(), "{}: queued", J::WHAT);
    }
}

impl<J> Drop for AheadWorker<J> {
    fn drop(&mut self) {
        // The loops hold only a weak reference: wake them to find that
        // the worker is gone, and end.
        self.walk.wake.notify_waiters();
    }
}

/// Queue items as the walks fall due, for as long as the walk exists and
/// a worker it feeds is not stopped: the newest every [`NEWEST_EVERY`],
/// everything at start, when a worker is turned on, when the catalog
/// changes, and every [`ALL_EVERY`].
async fn walk_loop(
    walk: Weak<AheadWalk>,
    wake: Arc<Notify>,
    mut changes: Option<watch::Receiver<u64>>,
) {
    let mut last_all: Option<Instant> = None;
    let mut last_newest: Option<Instant> = None;
    // Which workers were on, by their place in the walk's list.
    let mut was_on: Vec<bool> = Vec::new();
    loop {
        let woken = wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(now) = walk.upgrade() else {
            return;
        };
        let fed: Vec<Option<Arc<dyn Fed>>> = now.fed.lock().iter().map(Weak::upgrade).collect();
        if !fed.is_empty() && fed.iter().flatten().all(|worker| worker.stopped()) {
            return;
        }
        let on: Vec<bool> = fed
            .iter()
            .map(|worker| worker.as_ref().is_some_and(|w| w.wants_walk()))
            .collect();
        // Turned on, or asked to: everything, at once.
        if now.again.swap(false, Ordering::SeqCst) {
            last_all = None;
            last_newest = None;
        }
        if on
            .iter()
            .enumerate()
            .any(|(i, on)| *on && !was_on.get(i).copied().unwrap_or(false))
        {
            last_all = None;
            last_newest = None;
        }
        was_on = on.clone();
        let everything = last_all.is_none_or(|t| t.elapsed() >= ALL_EVERY);
        let newest = last_newest.is_none_or(|t| t.elapsed() >= NEWEST_EVERY);
        if on.contains(&true) && (everything || newest) {
            let ids = candidates(
                now.catalog.as_ref(),
                now.episodes.as_deref(),
                Vec::new(),
                everything,
            )
            .await;
            let items: Vec<Item> = ids
                .into_iter()
                .filter(|id| matches!(id.kind(), MediaKind::Movie | MediaKind::Episode))
                .map(Item::new)
                .collect();
            tracing::debug!(
                items = items.len(),
                everything,
                "items walked ahead of any play"
            );
            // One turned off during the walk is not fed.
            for worker in fed.iter().flatten().filter(|w| w.wants_walk()) {
                worker.queue(&items);
            }
            wake.notify_waiters();
            last_newest = Some(Instant::now());
            if everything {
                last_all = Some(Instant::now());
            }
        }
        drop(fed);
        drop(now);
        let changed = async {
            match changes.as_mut() {
                Some(changes) => changes.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let changed = tokio::select! {
            () = tokio::time::sleep(TICK) => None,
            () = &mut woken => None,
            still = changed => Some(still),
        };
        match changed {
            // Other libraries, or other servers: walk them all.
            Some(true) => last_all = None,
            // The catalog is gone: nothing more to hear of it.
            Some(false) => changes = None,
            None => {}
        }
    }
}

/// Wake the loops on each of `changes`, for as long as the worker
/// exists; a job no longer wanted has its queue emptied.
async fn follow<J: AheadJob>(worker: Weak<AheadWorker<J>>, mut changes: watch::Receiver<u64>) {
    while changes.changed().await.is_ok() {
        let Some(now) = worker.upgrade() else {
            return;
        };
        if !now.on() {
            now.clear();
        }
        now.walk.wake.notify_waiters();
    }
}

/// Work on the queued items one at a time, for as long as the worker
/// exists. A job's work is never dropped part-way: turned off or stopped,
/// it ends itself, its tools killed.
async fn work_loop<J: AheadJob>(worker: Weak<AheadWorker<J>>, wake: Arc<Notify>) {
    loop {
        let woken = wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(now) = worker.upgrade() else {
            return;
        };
        if now.stopped() {
            return;
        }
        let next = now.on().then(|| now.queue.lock().pop()).flatten();
        let Some(item) = next else {
            drop(now);
            woken.await;
            continue;
        };
        now.work(&item).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_types::Namespace;

    fn item(key: &str) -> Item {
        Item::new(MediaId::new(Namespace::Plex, MediaKind::Movie, key).unwrap())
    }

    fn keys(queue: &Queue) -> Vec<&str> {
        queue.items.iter().map(|item| item.id.key()).collect()
    }

    /// The newest, queued again, go ahead of the rest, each once.
    #[test]
    fn the_newest_go_ahead_of_the_rest_once() {
        let mut queue = Queue::default();
        queue.ahead_of_the_rest([item("a"), item("b"), item("c")].into_iter());
        queue.ahead_of_the_rest([item("c"), item("d")].into_iter());
        assert_eq!(keys(&queue), ["c", "d", "a", "b"]);
        assert_eq!(queue.pop().map(|i| i.id.key().to_owned()), Some("c".into()));
        assert!(!queue.queued.contains(&item("c").id));
    }

    /// An item walked for two jobs asks the catalog for its file once.
    #[tokio::test]
    async fn an_items_file_is_asked_for_once() {
        use async_trait::async_trait;
        use spoolframe_catalog::{
            CatalogError, Found, Image, ItemPage, ItemWithChildren, Page, SearchQuery,
        };
        use spoolframe_types::{ArtworkId, Library, LibraryId};
        use std::sync::atomic::AtomicUsize;
        #[derive(Default)]
        struct Counting(AtomicUsize);
        #[async_trait]
        impl Catalog for Counting {
            async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
                unreachable!()
            }
            async fn items(&self, _: &LibraryId, _: Page) -> Result<ItemPage, CatalogError> {
                unreachable!()
            }
            async fn item(&self, _: &MediaId) -> Result<ItemWithChildren, CatalogError> {
                unreachable!()
            }
            async fn external_ids(
                &self,
                _: &MediaId,
            ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
                unreachable!()
            }
            async fn search(&self, _: &SearchQuery) -> Result<Found, CatalogError> {
                unreachable!()
            }
            async fn person_items(
                &self,
                _: &spoolframe_types::PersonId,
            ) -> Result<Vec<spoolframe_types::Item>, CatalogError> {
                unreachable!()
            }
            async fn media_path(&self, _: &MediaId) -> Result<PathBuf, CatalogError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(PathBuf::from("/media/a.mkv"))
            }
            async fn authorize_artwork(&self, _: &ArtworkId) -> Result<(), CatalogError> {
                unreachable!()
            }
            async fn artwork(&self, _: &ArtworkId) -> Result<Image, CatalogError> {
                unreachable!()
            }
            async fn recently_added(
                &self,
                _: u32,
            ) -> Result<Vec<spoolframe_types::Item>, CatalogError> {
                unreachable!()
            }
        }
        let catalog = Counting::default();
        let walked = item("a");
        let (one, two) = (walked.clone(), walked.clone());
        assert_eq!(one.path(&catalog).await, Some(Path::new("/media/a.mkv")));
        assert_eq!(two.path(&catalog).await, Some(Path::new("/media/a.mkv")));
        assert_eq!(catalog.0.load(Ordering::SeqCst), 1);
    }
}
