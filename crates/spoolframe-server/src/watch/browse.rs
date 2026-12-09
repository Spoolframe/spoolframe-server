//! A library's items sorted and filtered,
//! the session user's watch state included.
//!
//! The catalog sorts and filters by what its items have. The `watched`
//! filter and the `last_played` sort are by the user's watch state, which
//! is here: a catalog that keeps its items in this server's database (the
//! paired servers' cache) joins it there ([`WatchParts::InCatalog`]); for
//! one that does not (Plex), the library is walked in the order asked
//! without them, that order filtered and reordered by the user's state
//! here, and the result kept a while ([`Walks`]) for the pages that
//! follow. A walk is tagged with the sections it read, and is not used
//! once Plex's events say one changed since it began (RFC-007).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use spoolframe_catalog::flight::Flights;
use spoolframe_catalog::{CatalogError, ItemPage, ItemQuery, Listed, Page, Viewer, WatchParts};
use spoolframe_plex::{Changes, Stamp, Stamped, Tag};
use spoolframe_types::{
    ItemFilter, ItemFilterValues, ItemSort, Library, LibraryId, MediaId, MediaKind, SortKey,
};

use super::{Watch, WatchError};
use crate::catalog::lookups::{self, Lookup, WalkCache};
use crate::metrics::stage::PERF;
use crate::principal::Principal;
use crate::store::watch::Seen;
use tracing::Instrument as _;

/// How long a walk is kept for the pages after the first.
const WALK_FOR: Duration = Duration::from_secs(60);

/// The most ids all kept walks hold together: about 40 MB. The oldest go
/// first; a walk larger than this alone is used once and not kept.
const WALKS_HOLD: usize = 1_000_000;

/// One walk's key: whose, under which sources hidden from them (P9-12:
/// a sharing change walks again), which library, and what was asked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WalkKey {
    principal: Principal,
    scope: String,
    library: String,
    sort: ItemSort,
    filter: ItemFilter,
}

/// A library walked by watch state: the ids in order, and the sources
/// left out of it (a meta library's whose server is down).
#[derive(Debug, Default)]
pub(super) struct Watched {
    ids: Vec<MediaId>,
    left_out: Vec<LibraryId>,
    /// When the walk began, on the changes' counter, and what it read:
    /// the library's sections.
    stamp: Stamp,
    tags: Vec<Tag>,
}

impl Watched {
    /// How long it is kept: a minute, a partial one a moment.
    fn kept_for(&self) -> Duration {
        if self.left_out.is_empty() {
            WALK_FOR
        } else {
            WALK_FOR.min(spoolframe_catalog::PARTIAL_KEPT_FOR)
        }
    }
}

/// One walk kept: what was asked, and what it found, stamped as its walk
/// began and dated as it was kept.
type Kept = (WalkKey, Stamped<Arc<Watched>>);

/// The walks kept, oldest first, and each principal's generation: bumped
/// when their watch state changes, so a walk begun before is not kept.
/// One lock, so a walk is never kept between a change's bump and its
/// letting go of the walks before it.
#[derive(Debug, Default)]
struct Held {
    walks: VecDeque<Kept>,
    generations: HashMap<Principal, u64>,
}

impl Held {
    fn generation(&self, principal: &Principal) -> u64 {
        self.generations.get(principal).copied().unwrap_or(0)
    }
}

/// Walks kept, oldest first, at most `hold` ids together; and the walks
/// being made, so a person's requests that miss together (pages asked at
/// once) walk once.
#[derive(Debug)]
pub(super) struct Walks {
    held: Mutex<Held>,
    hold: usize,
    /// With when each began: one is joined only while nothing its tags
    /// name changed since.
    flights: Flights<WalkKey, Watched, WatchError, Stamp>,
    /// What changed in Plex, which a walk's tags are checked against.
    changes: Arc<Changes>,
}

impl Default for Walks {
    fn default() -> Self {
        Self::following(Changes::new())
    }
}

impl Walks {
    /// Walks that go out of date as `changes` says.
    pub(super) fn following(changes: Arc<Changes>) -> Self {
        Self {
            held: Mutex::default(),
            hold: WALKS_HOLD,
            flights: Flights::default(),
            changes,
        }
    }

    /// The walk kept for `key`, or why there is none; not counted, as a
    /// miss may turn out joined. Looked up before the expired are let go,
    /// so one past its time is told from one never kept.
    fn find(&self, key: &WalkKey) -> Lookup<Arc<Watched>> {
        let mut held = self.held.lock();
        let found = match held.walks.iter().find(|(k, _)| k == key) {
            None => Lookup::Miss,
            Some((_, kept))
                if kept.usable(&self.changes, &kept.value.tags, kept.value.kept_for()) =>
            {
                Lookup::Hit(kept.value.clone())
            }
            Some(_) => Lookup::Expired,
        };
        held.walks
            .retain(|(_, kept)| kept.at.elapsed() < kept.value.kept_for());
        found
    }

    /// `principal`'s generation now: what a walk begun now is kept under.
    fn generation(&self, principal: Principal) -> u64 {
        self.held.lock().generation(&principal)
    }

    /// Keep `walk`, begun in `generation` of its principal's watch state;
    /// not if their state changed since, which it was read before.
    fn keep(&self, key: WalkKey, walk: Arc<Watched>, generation: u64) {
        let mut held = self.held.lock();
        if held.generation(&key.principal) != generation {
            return;
        }
        self.insert(&mut held, key, walk, Instant::now());
    }

    /// Keep `walk` as if it were made `at`: a test's way to an old one.
    #[cfg(test)]
    fn keep_at(&self, key: WalkKey, walk: Arc<Watched>, at: Instant) {
        let mut held = self.held.lock();
        self.insert(&mut held, key, walk, at);
    }

    fn insert(&self, held: &mut Held, key: WalkKey, walk: Arc<Watched>, at: Instant) {
        if walk.ids.len() > self.hold {
            return;
        }
        let kept = &mut held.walks;
        kept.retain(|(k, _)| *k != key);
        let mut total: usize = kept.iter().map(|(_, w)| w.value.ids.len()).sum();
        while total + walk.ids.len() > self.hold {
            let Some((_, gone)) = kept.pop_front() else {
                break;
            };
            total -= gone.value.ids.len();
        }
        let stamp = walk.stamp;
        kept.push_back((key, Stamped::new(at, stamp, walk)));
    }

    /// Forget `principal`'s walks: their watch state changed. A walk of
    /// theirs being made is neither kept nor joined after this.
    pub(super) fn forget(&self, principal: Principal) {
        {
            let mut held = self.held.lock();
            *held.generations.entry(principal).or_default() += 1;
            held.walks.retain(|(k, _)| k.principal != principal);
        }
        self.flights.forget(|k| k.principal == principal);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.held.lock().walks.len()
    }
}

/// What a walk of `library` reads: its section, or a meta library's
/// sources' sections, each with its server.
fn walk_tags(library: &Library) -> Vec<Tag> {
    use crate::catalog::meta::section_tags;
    if library.sources.is_empty() {
        section_tags(&library.id)
    } else {
        library
            .sources
            .iter()
            .flat_map(|s| section_tags(&s.id))
            .collect()
    }
}

/// `walked`, the library in the order asked without the watch state,
/// kept by `filter`'s watch states and ordered by `sort` when it is by
/// last played: those played, by when, then the rest in title order.
fn by_watch_state(
    walked: Vec<Listed>,
    seen: &HashMap<String, Seen>,
    sort: ItemSort,
    filter: &ItemFilter,
) -> Vec<MediaId> {
    let none = Seen::default();
    let mut kept: Vec<(Listed, Option<i64>)> = walked
        .into_iter()
        .filter_map(|listed| {
            let seen = seen.get(&listed.id.to_string()).unwrap_or(&none);
            let show = listed.id.kind() == MediaKind::Show;
            let state = seen.state(listed.leaves, show);
            let keep = filter.watched.is_empty() || filter.watched.contains(&state);
            keep.then_some((listed, seen.last))
        })
        .collect();
    if sort.key == SortKey::LastPlayed {
        // Stable: equal times, and the never played, keep the walk's
        // title order.
        kept.sort_by(|(_, a), (_, b)| match (a, b) {
            (Some(a), Some(b)) if sort.descending => b.cmp(a),
            (Some(a), Some(b)) => a.cmp(b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    kept.into_iter().map(|(listed, _)| listed.id).collect()
}

impl Watch {
    /// What `library` can be sorted and filtered by, with the values its
    /// items have.
    pub async fn filter_values(&self, library: &Library) -> Result<ItemFilterValues, WatchError> {
        Ok(self.catalog.filter_values(library).await?)
    }

    /// A page of `library`'s items as `sort` and `filter` ask, by
    /// `principal`'s watch state where they ask for it; without either,
    /// the library's plain listing. A key or part the library does not
    /// have is [`CatalogError::CannotBrowse`].
    ///
    /// Its span says which way the page was read (`path`): `plain`,
    /// `query` (the catalog sorts and filters), `in_catalog` (it has the
    /// watch state too) or `walked` (walked here, by watch state).
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "watch.browse",
        skip_all,
        fields(path = tracing::field::Empty)
    )]
    pub async fn browse(
        &self,
        principal: Principal,
        library: &Library,
        sort: Option<ItemSort>,
        filter: Option<ItemFilter>,
        page: Page,
    ) -> Result<ItemPage, WatchError> {
        let path = |path: &'static str| {
            tracing::Span::current().record("path", path);
        };
        if sort.is_none() && filter.is_none() {
            path("plain");
            return Ok(self.catalog.items(&library.id, page).await?);
        }
        let cannot = |e: spoolframe_types::browse::BrowseError| {
            WatchError::Catalog(CatalogError::CannotBrowse(e.to_string()))
        };
        if let Some(sort) = &sort {
            sort.check().map_err(cannot)?;
        }
        if let Some(filter) = &filter {
            filter.check().map_err(cannot)?;
        }
        let browsing = self.catalog.browsing(library).await?;
        if let Some(why) = browsing.refuses(sort.as_ref(), filter.as_ref()) {
            return Err(CatalogError::CannotBrowse(why).into());
        }
        let mut query = ItemQuery {
            sort: sort.unwrap_or(ItemSort::DEFAULT),
            filter: filter.unwrap_or_default(),
            viewer: None,
        };
        if !query.needs_viewer() {
            path("query");
            return Ok(self.catalog.query_items(&library.id, &query, page).await?);
        }
        if browsing.watch == WatchParts::InCatalog {
            query.viewer = Some(Viewer {
                principal: principal.to_string(),
                started_after_ms: u64::try_from(self.rules().started_after.as_millis())
                    .unwrap_or(u64::MAX),
            });
            path("in_catalog");
            return Ok(self.catalog.query_items(&library.id, &query, page).await?);
        }
        path("walked");
        let walk = self.walked(principal, library, &query).await?;
        let ids = &walk.ids;
        let total = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        let start = usize::try_from(page.offset).unwrap_or(usize::MAX);
        let end = start
            .saturating_add(usize::try_from(page.limit).unwrap_or(usize::MAX))
            .min(ids.len());
        let items = match ids.get(start..end) {
            Some(slice) if !slice.is_empty() => self.catalog.items_by_id(slice).await?,
            _ => Vec::new(),
        };
        Ok(ItemPage {
            items,
            total,
            left_out: walk.left_out.clone(),
        })
    }

    /// `library` in `query`'s order and kept by it, the watch state
    /// included: a walk kept from a page before, or one made now, or
    /// being made for another of the person's requests (`flight`).
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "watch.walk",
        skip_all,
        fields(
            cache = tracing::field::Empty,
            flight = tracing::field::Empty,
            read = tracing::field::Empty,
            watch_rows = tracing::field::Empty,
            kept = tracing::field::Empty,
        )
    )]
    async fn walked(
        &self,
        principal: Principal,
        library: &Library,
        query: &ItemQuery,
    ) -> Result<Arc<Watched>, WatchError> {
        let key = WalkKey {
            principal,
            scope: crate::catalog::scope::key_now(),
            library: library.id.to_string(),
            sort: query.sort,
            filter: query.filter.clone(),
        };
        let span = tracing::Span::current();
        let found = self.walks.find(&key);
        if let Some(walk) = found.clone().hit() {
            let hit = lookups::counted(WalkCache::Watch, found);
            span.record("cache", hit.outcome());
            span.record("kept", walk.ids.len());
            return Ok(walk);
        }
        let generation = self.walks.generation(principal);
        let tags = walk_tags(library);
        // As the walk begins: a walk under way that began before a change
        // of its library is not joined, its listing being from before.
        let stamp = self.walks.changes.stamp();
        let joins_tags = tags.clone();
        // The walk is shared by requests that may each stop waiting, so
        // it owns what it reads with.
        let catalog = self.catalog.clone();
        let store = self.store.clone();
        let walks = self.walks.clone();
        let started_ms = i64::try_from(self.rules().started_after.as_millis()).unwrap_or(i64::MAX);
        let (library_id, query, keep_as) = (library.id.clone(), query.clone(), key.clone());
        let walk = async move {
            let started = Instant::now();
            // The catalog's walk and the watch rows are read at once: each
            // a span, so a trace shows which of the two the wait was.
            let (walked, rows) = futures_util::future::try_join(
                async {
                    catalog
                        .walk_items(&library_id, &query.without_watch_state())
                        .await
                        .map_err(WatchError::from)
                }
                .instrument(tracing::info_span!(target: PERF, "watch.catalog_walk")),
                async { store.all_watch(principal).await.map_err(WatchError::from) }
                    .instrument(tracing::info_span!(target: PERF, "watch.rows")),
            )
            .await?;
            let read = walked.items.len();
            let span = tracing::Span::current();
            span.record("read", read);
            span.record("watch_rows", rows.len());
            let seen = Seen::of_rows(&rows, started_ms);
            let walk = Arc::new(Watched {
                ids: by_watch_state(walked.items, &seen, query.sort, &query.filter),
                left_out: walked.left_out,
                stamp,
                tags,
            });
            tracing::debug!(
                library = %library_id,
                read,
                kept = walk.ids.len(),
                took = ?started.elapsed(),
                "library walked for the watch state"
            );
            // A partial walk (a source left out) is kept only a moment,
            // with what was left out, so each page still names it.
            walks.keep(keep_as, walk.clone(), generation);
            Ok(walk)
        }
        .in_current_span();
        let joins = self.walks.changes.joins(&joins_tags);
        let (answer, role) = self
            .walks
            .flights
            .run_from(key, generation, stamp, joins, walk)
            .await;
        let counted = lookups::counted(WalkCache::Watch, lookups::after_flight(found, role));
        span.record("cache", counted.outcome());
        span.record("flight", role.as_str());
        let walk = answer.map_err(WatchError::from_shared)?;
        span.record("kept", walk.ids.len());
        Ok(walk)
    }
}

#[cfg(test)]
mod tests;
