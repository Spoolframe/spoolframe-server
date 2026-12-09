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
//! [`KEPT_FOR`], or at once when Plex's events say it changed (RFC-007):
//! each item is tagged with its own key and its server
//! ([`crate::changes`]), and stamped as its read started. A replaced
//! catalog forgets them all ([`KeptItems::forget`]).
//!
//! The items kept also say whose child an episode, a season or an album
//! is, which Plex's events do not ([`crate::events::Parents`]), and each
//! item read says which section it is in, which does not change: kept
//! apart, however old, so where an item just served is needs no request
//! ([`KeptItems::section_of`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use spoolframe_catalog::CatalogError;
use spoolframe_catalog::flight::Flights;
use spoolframe_types::{Item, MediaId, MediaKind, Namespace};

use crate::Source;
use crate::changes::{Stamp, Stamped};
use crate::wire::SectionKey;

/// How long an item is used after it was read.
pub const KEPT_FOR: Duration = Duration::from_secs(300);

/// The most the items of one PMS may take by default, in bytes.
pub const DEFAULT_BYTES: u64 = 32 << 20;

/// The most items whose section is remembered: a key and a section
/// each, well under a megabyte. Past it, all are forgotten.
const MOST_SECTIONS: usize = 16_384;

/// The most children whose parents are remembered: a key and one or two
/// parents' keys each, a few megabytes. Past it, all are forgotten. A
/// big music library's tracks may pass it: a track's change whose
/// parents are forgotten changes its section instead, as before.
const MOST_PARENTS: usize = 65_536;

/// A child's parent and grandparent keys, as [`KeptItems`] remembers
/// them.
type ParentKeys = Box<[Box<str>]>;

/// An item as a fill read it: the section Plex says it is in, and the
/// item, or why it did not convert. A caller whose view does not serve
/// the section leaves it out, the error too, as it did reading alone.
pub(crate) type Read = (Option<SectionKey>, Result<Item, CatalogError>);

/// What one fill of misses read, and in how many requests.
pub(crate) type Filled = (Vec<Read>, usize);

/// One kept item, and under which generation: kept stamped as its read
/// started.
#[derive(Debug)]
struct Kept {
    generation: u64,
    section: Option<SectionKey>,
    item: Item,
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The items of one PMS read lately, shared by every view of its catalog.
pub struct KeptItems {
    cache: foyer::Cache<MediaId, Stamped<Kept>>,
    /// Bumped as the catalog is replaced: an item read before is not kept.
    generation: AtomicU64,
    /// The limit last set: foyer says only the one it was built with.
    limit: AtomicU64,
    kept_for: Duration,
    now: Clock,
    /// The server the items are from, and what changed on it.
    source: Source,
    /// The misses being read, by their sorted ids, with when each read
    /// began: identical pages asked together read Plex once, unless one
    /// of the items changed since the read under way began.
    pub(crate) filling: Flights<Vec<String>, Filled, CatalogError, Stamp>,
    /// The section each item read is in, by its key: Plex never moves an
    /// item to another section, so one read says it for good.
    sections: Mutex<HashMap<String, SectionKey>>,
    /// The parent and grandparent of each season, episode, album and
    /// track read, by its key, as a children's listing or the item says
    /// them: Plex's events name none ([`crate::events::Parents`]), and
    /// what is cached under a parent holds children never kept here (a
    /// track never is, nor a show's episodes read through it).
    parents: Mutex<HashMap<Box<str>, ParentKeys>>,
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

    /// At most about `bytes` of items from `source`.
    pub(crate) fn of(bytes: u64, source: Source) -> Self {
        Self {
            source,
            ..Self::new(bytes)
        }
    }

    fn with_clock(bytes: u64, now: Clock) -> Self {
        let cache = foyer::CacheBuilder::new(bytes as usize)
            .with_name("plex-items")
            // One shard: the limit is the whole cache's, not a shard's.
            .with_shards(1)
            .with_eviction_config(foyer::LruConfig {
                high_priority_pool_ratio: 0.0,
            })
            .with_weighter(|id: &MediaId, kept: &Stamped<Kept>| weigh(id, &kept.value))
            .build();
        Self {
            cache,
            generation: AtomicU64::new(0),
            limit: AtomicU64::new(bytes),
            kept_for: KEPT_FOR,
            now,
            source: Source::default(),
            filling: Flights::default(),
            sections: Mutex::default(),
            parents: Mutex::default(),
        }
    }

    pub(crate) fn now(&self) -> Instant {
        (self.now)()
    }

    /// When a read starting now started: on the clock, and on the
    /// changes' counter.
    pub(crate) fn began(&self) -> Began {
        Began {
            generation: self.generation(),
            at: self.now(),
            stamp: self.source.changes.stamp(),
        }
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
        self.sections_mut().clear();
        self.parents_mut().clear();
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
    /// before `now` under this catalog, and has not changed in Plex since
    /// its read started.
    pub(crate) fn get(&self, id: &MediaId, now: Instant) -> Option<(Option<SectionKey>, Item)> {
        let entry = self.cache.get(id)?;
        let kept = entry.value();
        let tags = self.source.with_server(self.source.item(id.key()));
        (kept.value.generation == self.generation()
            && kept.usable_at(&self.source.changes, &tags, now, self.kept_for))
        .then(|| (kept.value.section.clone(), kept.value.item.clone()))
    }

    /// Keep `item`, read as `began` says in `section`, unless the catalog
    /// was replaced since. A track is not kept: a listing has none of its
    /// streams, which a read by id has.
    pub(crate) fn keep(&self, began: Began, section: Option<SectionKey>, item: &Item) {
        if began.generation != self.generation() {
            return;
        }
        if let Some(section) = &section {
            self.note_section(item.id().key(), section);
        }
        self.note_parents(item);
        if item.id().kind() == MediaKind::Track {
            return;
        }
        self.cache.insert(
            item.id().clone(),
            Stamped::new(
                began.at,
                began.stamp,
                Kept {
                    generation: began.generation,
                    section,
                    item: item.clone(),
                },
            ),
        );
    }
}

impl KeptItems {
    /// Plex said item `key` is in `section`.
    pub(crate) fn note_section(&self, key: &str, section: &SectionKey) {
        let mut sections = self.sections_mut();
        if sections.len() >= MOST_SECTIONS && !sections.contains_key(key) {
            sections.clear();
        }
        sections.insert(key.to_owned(), section.clone());
    }

    /// The section item `key` is in, if Plex said so since the catalog
    /// was made.
    pub(crate) fn section_of(&self, key: &str) -> Option<SectionKey> {
        self.sections_mut().get(key).cloned()
    }

    fn sections_mut(&self) -> std::sync::MutexGuard<'_, HashMap<String, SectionKey>> {
        // Only inserts and lookups run under it: a panic leaves it whole.
        self.sections.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `item` was read: its parents, if it has any, are remembered.
    pub(crate) fn note_parents(&self, item: &Item) {
        let Some(parents) = parents_of(item) else {
            return;
        };
        let key = item.id().key();
        let mut noted = self.parents_mut();
        if noted.len() >= MOST_PARENTS && !noted.contains_key(key) {
            noted.clear();
        }
        noted.insert(key.into(), parents.into_iter().map(Into::into).collect());
    }

    /// Plex said item `key`'s parent and grandparent are `parents`.
    pub(crate) fn note_parent_keys(&self, key: &str, parents: &[String]) {
        let mut noted = self.parents_mut();
        if noted.len() >= MOST_PARENTS && !noted.contains_key(key) {
            noted.clear();
        }
        noted.insert(
            key.into(),
            parents.iter().map(|p| p.as_str().into()).collect(),
        );
    }

    fn parents_mut(&self) -> std::sync::MutexGuard<'_, HashMap<Box<str>, ParentKeys>> {
        // Only inserts and lookups run under it: a panic leaves it whole.
        self.parents.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The keys of `item`'s parent and grandparent, for what has them.
fn parents_of(item: &Item) -> Option<Vec<&str>> {
    Some(match item {
        Item::Season(season) => vec![season.show_id.key()],
        Item::Episode(episode) => vec![episode.season_id.key(), episode.show_id.key()],
        Item::Album(album) => vec![album.artist_id.key()],
        Item::Track(track) => vec![track.album_id.key(), track.artist_id.key()],
        _ => return None,
    })
}

/// An item's parent and grandparent, as remembered when it was read
/// under this catalog, else from the one kept of it, however old: whose
/// child an episode, a season, an album or a track is does not change.
impl crate::events::Parents for KeptItems {
    fn parents(&self, item: &str, kind: i64) -> Option<Vec<String>> {
        if let Some(parents) = self.parents_mut().get(item) {
            return Some(parents.iter().map(|p| p.to_string()).collect());
        }
        let kind = match kind {
            crate::events::SEASON => MediaKind::Season,
            crate::events::EPISODE => MediaKind::Episode,
            crate::events::ALBUM => MediaKind::Album,
            _ => return None,
        };
        let id = MediaId::new(Namespace::Plex, kind, item).ok()?;
        let entry = self.cache.get(&id)?;
        let kept = &entry.value().value;
        if kept.generation != self.generation() {
            return None;
        }
        parents_of(&kept.item).map(|keys| keys.into_iter().map(str::to_owned).collect())
    }
}

/// When a read of items started: the catalog's generation, the clock,
/// and the changes' counter.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Began {
    pub(crate) generation: u64,
    pub(crate) at: Instant,
    pub(crate) stamp: Stamp,
}

/// About how much memory an item takes: its JSON, and the entry.
fn weigh(id: &MediaId, kept: &Kept) -> usize {
    let item = serde_json::to_vec(&kept.item).map_or(1024, |j| j.len());
    let section = kept.section.as_ref().map_or(0, |s| s.0.len());
    std::mem::size_of::<(MediaId, Stamped<Kept>)>() + id.key().len() + section + item
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{Changes, Tag};
    use spoolframe_types::{MergeFacts, Movie, PlaybackState};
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
        kept.keep(kept.began(), Some(SectionKey("2".into())), &film);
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

    /// An item's section is remembered past its time, and forgotten with
    /// the catalog.
    #[test]
    fn an_items_section_outlives_the_item_until_the_catalog_goes() {
        let (kept, clock) = clocked();
        let film = movie(1);
        kept.keep(kept.began(), Some(SectionKey("2".into())), &film);
        *clock.lock().unwrap() += KEPT_FOR * 2;
        assert!(kept.get(film.id(), kept.now()).is_none());
        assert_eq!(kept.section_of("1"), Some(SectionKey("2".into())));
        kept.forget();
        assert_eq!(kept.section_of("1"), None);
    }

    #[test]
    fn a_replaced_catalog_forgets_and_keeps_nothing_read_before() {
        let (kept, _) = clocked();
        let before = kept.began();
        kept.keep(before, None, &movie(1));
        kept.forget();
        assert!(kept.get(movie(1).id(), kept.now()).is_none());
        // Read before the replace, kept after it: not kept.
        kept.keep(before, None, &movie(2));
        assert!(kept.get(movie(2).id(), kept.now()).is_none());
    }

    #[test]
    fn the_items_stay_within_their_limit() {
        let one = weigh(
            movie(1).id(),
            &Kept {
                generation: 0,
                section: None,
                item: movie(1),
            },
        ) as u64;
        let limit = one * 10;
        let kept = KeptItems::new(limit);
        for key in 0..100 {
            kept.keep(kept.began(), None, &movie(key));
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

    /// Kept items of server `one`, whose changes the test makes.
    fn following() -> (KeptItems, Arc<Changes>) {
        let changes = Changes::new();
        let source = Source {
            changes: changes.clone(),
            server: "one".into(),
        };
        (KeptItems::of(1 << 20, source), changes)
    }

    #[test]
    fn an_item_changed_in_plex_is_read_again_and_the_others_stay() {
        let (kept, changes) = following();
        kept.keep(kept.began(), None, &movie(1));
        kept.keep(kept.began(), None, &movie(2));
        changes.touch([Tag::item("one", "1")]);
        assert!(kept.get(movie(1).id(), kept.now()).is_none(), "still kept");
        assert!(kept.get(movie(2).id(), kept.now()).is_some());
    }

    #[test]
    fn an_item_read_while_it_changed_is_not_used() {
        let (kept, changes) = following();
        let began = kept.began();
        changes.touch([Tag::item("one", "1")]);
        kept.keep(began, None, &movie(1));
        assert!(kept.get(movie(1).id(), kept.now()).is_none());
    }

    #[test]
    fn another_server_changing_leaves_the_items_alone() {
        let (kept, changes) = following();
        kept.keep(kept.began(), None, &movie(1));
        changes.touch([Tag::item("two", "1"), Tag::server("two")]);
        assert!(kept.get(movie(1).id(), kept.now()).is_some());
        changes.touch([Tag::server("one")]);
        assert!(kept.get(movie(1).id(), kept.now()).is_none());
    }
}
