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
//! follow.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use spoolframe_catalog::{CatalogError, ItemPage, ItemQuery, Listed, Page, Viewer, WatchParts};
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

/// One walk kept: what was asked, when, and what it found.
type Kept = (WalkKey, Instant, Arc<Watched>);

/// Walks kept, oldest first, at most `hold` ids together.
#[derive(Debug)]
pub(super) struct Walks {
    kept: Mutex<VecDeque<Kept>>,
    hold: usize,
}

impl Default for Walks {
    fn default() -> Self {
        Self {
            kept: Mutex::default(),
            hold: WALKS_HOLD,
        }
    }
}

impl Walks {
    /// The walk kept for `key`, or why there is none; counted. Looked
    /// up before the expired are let go, so one past its time is told
    /// from one never kept.
    fn get(&self, key: &WalkKey) -> Lookup<Arc<Watched>> {
        let fresh = |at: &Instant, walk: &Watched| at.elapsed() < walk.kept_for();
        let mut kept = self.kept.lock();
        let found = match kept.iter().find(|(k, _, _)| k == key) {
            None => Lookup::Miss,
            Some((_, at, walk)) if fresh(at, walk) => Lookup::Hit(walk.clone()),
            Some(_) => Lookup::Expired,
        };
        kept.retain(|(_, at, walk)| fresh(at, walk));
        lookups::counted(WalkCache::Watch, found)
    }

    fn keep(&self, key: WalkKey, walk: Arc<Watched>) {
        self.keep_at(key, walk, Instant::now());
    }

    /// Keep `walk` as if it were made `at`: a test's way to an old one.
    fn keep_at(&self, key: WalkKey, walk: Arc<Watched>, at: Instant) {
        if walk.ids.len() > self.hold {
            return;
        }
        let mut kept = self.kept.lock();
        kept.retain(|(k, _, _)| *k != key);
        let mut held: usize = kept.iter().map(|(_, _, w)| w.ids.len()).sum();
        while held + walk.ids.len() > self.hold {
            let Some((_, _, gone)) = kept.pop_front() else {
                break;
            };
            held -= gone.ids.len();
        }
        kept.push_back((key, at, walk));
    }

    /// Forget `principal`'s walks: their watch state changed.
    pub(super) fn forget(&self, principal: Principal) {
        self.kept
            .lock()
            .retain(|(k, _, _)| k.principal != principal);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.kept.lock().len()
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
    /// included: a walk kept from a page before, or one made now.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "watch.walk",
        skip_all,
        fields(
            cache = tracing::field::Empty,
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
        let lookup = self.walks.get(&key);
        span.record("cache", lookup.outcome());
        if let Some(walk) = lookup.hit() {
            span.record("kept", walk.ids.len());
            return Ok(walk);
        }
        let started = Instant::now();
        // The catalog's walk and the watch rows are read at once: each a
        // span, so a trace shows which of the two the wait was.
        let (walked, rows) = futures_util::future::try_join(
            async {
                self.catalog
                    .walk_items(&library.id, &query.without_watch_state())
                    .await
                    .map_err(WatchError::from)
            }
            .instrument(tracing::info_span!(target: PERF, "watch.catalog_walk")),
            async {
                self.store
                    .all_watch(principal)
                    .await
                    .map_err(WatchError::from)
            }
            .instrument(tracing::info_span!(target: PERF, "watch.rows")),
        )
        .await?;
        let read = walked.items.len();
        span.record("read", read);
        span.record("watch_rows", rows.len());
        let started_ms = i64::try_from(self.rules().started_after.as_millis()).unwrap_or(i64::MAX);
        let seen = Seen::of_rows(&rows, started_ms);
        let walk = Arc::new(Watched {
            ids: by_watch_state(walked.items, &seen, query.sort, &query.filter),
            left_out: walked.left_out,
        });
        span.record("kept", walk.ids.len());
        tracing::debug!(
            library = %library.id,
            read,
            kept = walk.ids.len(),
            took = ?started.elapsed(),
            "library walked for the watch state"
        );
        // A partial walk (a source left out) is kept only a moment, with
        // what was left out, so each page still names it.
        self.walks.keep(key, walk.clone());
        Ok(walk)
    }
}

#[cfg(test)]
mod tests;
