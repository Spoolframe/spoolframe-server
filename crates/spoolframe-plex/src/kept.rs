//! Items read from a PMS, kept a few minutes in memory (foyer, without a
//! disk tier), so a page shown again, or Home's rows, does not ask Plex
//! for the same items again.
//!
//! A page cut from a walk was hydrated by id from Plex each time it was
//! shown, and `plex.by_id`'s `recent` said 34 % of the ids hydrated had
//! been hydrated in the minute before. Each item is kept by its id with
//! the section Plex said it is in: the cache is shared by every view
//! of a catalog, and each view checks that it serves the section before
//! it uses one, as it checks an item Plex sends.
//!
//! An item carries nothing of a user's (the catalog drops Plex's watch
//! state), so one kept serves everyone whose view serves its section.
//! What goes stale is the item itself: an edit in Plex shows within
//! [`KEPT_FOR`]. Plex has no change feed to say so sooner. A replaced
//! catalog forgets them all ([`KeptItems::forget`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spoolframe_catalog::CatalogError;
use spoolframe_catalog::flight::Flights;
use spoolframe_types::{Item, MediaId, MediaKind};

use crate::wire::SectionKey;

/// How long an item is used after it was read.
pub const KEPT_FOR: Duration = Duration::from_secs(300);

/// The most the items of one PMS may take by default, in bytes.
pub const DEFAULT_BYTES: u64 = 32 << 20;

/// An item as a fill read it: the section Plex says it is in, and the
/// item, or why it did not convert. A caller whose view does not serve
/// the section leaves it out, the error too, as it did reading alone.
pub(crate) type Read = (Option<SectionKey>, Result<Item, CatalogError>);

/// What one fill of misses read, and in how many requests.
pub(crate) type Filled = (Vec<Read>, usize);

/// One kept item, when it was read, and under which generation.
#[derive(Debug)]
struct Kept {
    at: Instant,
    generation: u64,
    section: Option<SectionKey>,
    item: Item,
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The items of one PMS read lately, shared by every view of its catalog.
pub struct KeptItems {
    cache: foyer::Cache<MediaId, Kept>,
    /// Bumped as the catalog is replaced: an item read before is not kept.
    generation: AtomicU64,
    /// The limit last set: foyer says only the one it was built with.
    limit: AtomicU64,
    kept_for: Duration,
    now: Clock,
    /// The misses being read, by their sorted ids: identical pages asked
    /// together read Plex once.
    pub(crate) filling: Flights<Vec<String>, Filled, CatalogError>,
}

impl std::fmt::Debug for KeptItems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptItems")
            .field("limit", &self.limit())
            .field("bytes", &self.memory_bytes())
            .finish_non_exhaustive()
    }
}

impl Default for KeptItems {
    fn default() -> Self {
        Self::new(DEFAULT_BYTES)
    }
}

impl KeptItems {
    /// At most about `bytes` of items: an item weighs as it does as JSON.
    pub fn new(bytes: u64) -> Self {
        Self::with_clock(bytes, Arc::new(Instant::now))
    }

    fn with_clock(bytes: u64, now: Clock) -> Self {
        let cache = foyer::CacheBuilder::new(bytes as usize)
            .with_name("plex-items")
            // One shard: the limit is the whole cache's, not a shard's.
            .with_shards(1)
            .with_eviction_config(foyer::LruConfig {
                high_priority_pool_ratio: 0.0,
            })
            .with_weighter(|id: &MediaId, kept: &Kept| weigh(id, kept))
            .build();
        Self {
            cache,
            generation: AtomicU64::new(0),
            limit: AtomicU64::new(bytes),
            kept_for: KEPT_FOR,
            now,
            filling: Flights::default(),
        }
    }

    pub(crate) fn now(&self) -> Instant {
        (self.now)()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Forget every item, and every read under way: the catalog was
    /// replaced.
    pub fn forget(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.filling.forget(|_| true);
        self.cache.clear();
    }

    /// Change the limit; a lower one evicts at once.
    pub fn set_limit(&self, bytes: u64) {
        self.limit.store(bytes, Ordering::Relaxed);
        if let Err(e) = self.cache.resize(bytes as usize) {
            tracing::warn!(error = %e, "cannot change the Plex items' memory limit");
        }
    }

    /// The most they may take, in bytes.
    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    /// Bytes kept now.
    pub fn memory_bytes(&self) -> u64 {
        self.cache.usage() as u64
    }

    /// Item `id` and its section, if it was read less than [`KEPT_FOR`]
    /// before `now` under this catalog.
    pub(crate) fn get(&self, id: &MediaId, now: Instant) -> Option<(Option<SectionKey>, Item)> {
        let entry = self.cache.get(id)?;
        let kept = entry.value();
        (kept.generation == self.generation()
            && now.saturating_duration_since(kept.at) < self.kept_for)
            .then(|| (kept.section.clone(), kept.item.clone()))
    }

    /// Keep `item`, read at `at` in `section`, unless the catalog was
    /// replaced since `generation`. A track is not kept: a listing has
    /// none of its streams, which a read by id has.
    pub(crate) fn keep(
        &self,
        generation: u64,
        at: Instant,
        section: Option<SectionKey>,
        item: &Item,
    ) {
        if generation != self.generation() || item.id().kind() == MediaKind::Track {
            return;
        }
        self.cache.insert(
            item.id().clone(),
            Kept {
                at,
                generation,
                section,
                item: item.clone(),
            },
        );
    }
}

/// About how much memory an item takes: its JSON, and the entry.
fn weigh(id: &MediaId, kept: &Kept) -> usize {
    let item = serde_json::to_vec(&kept.item).map_or(1024, |j| j.len());
    let section = kept.section.as_ref().map_or(0, |s| s.0.len());
    std::mem::size_of::<(MediaId, Kept)>() + id.key().len() + section + item
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_types::{MergeFacts, Movie, Namespace, PlaybackState};
    use std::sync::Mutex;

    fn movie(key: u32) -> Item {
        Item::Movie(Movie {
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, key.to_string()).unwrap(),
            title: format!("Film {key}"),
            year: None,
            release_date: None,
            summary: None,
            content_rating: None,
            duration: None,
            cast: Vec::new(),
            merge: MergeFacts::default(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    /// Kept items on a clock the test moves.
    fn clocked() -> (KeptItems, Arc<Mutex<Instant>>) {
        let at = Arc::new(Mutex::new(Instant::now()));
        let clock = at.clone();
        let kept = KeptItems::with_clock(1 << 20, Arc::new(move || *clock.lock().unwrap()));
        (kept, at)
    }

    #[test]
    fn an_item_is_used_for_its_time_then_not() {
        let (kept, clock) = clocked();
        let film = movie(1);
        kept.keep(
            kept.generation(),
            kept.now(),
            Some(SectionKey("2".into())),
            &film,
        );
        let id = film.id().clone();
        assert_eq!(
            kept.get(&id, kept.now()).map(|(s, _)| s),
            Some(Some(SectionKey("2".into())))
        );
        *clock.lock().unwrap() += KEPT_FOR - Duration::from_secs(1);
        assert!(kept.get(&id, kept.now()).is_some());
        *clock.lock().unwrap() += Duration::from_secs(1);
        assert!(kept.get(&id, kept.now()).is_none(), "kept past its time");
    }

    #[test]
    fn a_replaced_catalog_forgets_and_keeps_nothing_read_before() {
        let (kept, _) = clocked();
        let before = kept.generation();
        kept.keep(before, kept.now(), None, &movie(1));
        kept.forget();
        assert!(kept.get(movie(1).id(), kept.now()).is_none());
        // Read before the replace, kept after it: not kept.
        kept.keep(before, kept.now(), None, &movie(2));
        assert!(kept.get(movie(2).id(), kept.now()).is_none());
    }

    #[test]
    fn the_items_stay_within_their_limit() {
        let one = weigh(
            movie(1).id(),
            &Kept {
                at: Instant::now(),
                generation: 0,
                section: None,
                item: movie(1),
            },
        ) as u64;
        let limit = one * 10;
        let kept = KeptItems::new(limit);
        for key in 0..100 {
            kept.keep(kept.generation(), kept.now(), None, &movie(key));
        }
        assert!(
            kept.memory_bytes() <= limit,
            "{} > {limit}",
            kept.memory_bytes()
        );
        assert!(
            kept.get(movie(99).id(), kept.now()).is_some(),
            "the newest went"
        );
        assert!(
            kept.get(movie(0).id(), kept.now()).is_none(),
            "the oldest stayed"
        );
    }
}
