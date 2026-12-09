//! The meta libraries (P9-12): Movies, Shows and Music, each the
//! libraries of its kind served, merged.
//!
//! A meta library's listing is its sources' walks, each in its
//! catalog's own order, k-way merged by the value each was sorted by
//! (trusting each source's order), then cut to the page and those items
//! asked for by id; the total is the merged walk's length. A walk for a
//! filter or sort by watch state is the same merge, so the two agree.
//! Filter values are their union, the sorts and filter parts those every
//! source has, never size. An item in two sources is listed twice: one
//! item per title across sources is P9-13's.
//!
//! A merged walk is kept a minute for the sources seen and the query
//! (review of P9-12), so paging through a meta library walks each source
//! once, not once a page. It is tagged with each source's section, and
//! is not used once Plex's events say one changed since the walk began
//! (RFC-007).
//!
//! A source whose Plex server cannot be reached is left out, logged, as
//! a server that is down is from search, and named in the walk
//! ([`Walk::left_out`]) and so in the reply. A partial walk is kept only
//! [`spoolframe_catalog::PARTIAL_KEPT_FOR`], so the pages after the
//! first do not each wait out the server, and one back up is soon asked
//! again. Any other error from a source fails the request: a
//! source is never dropped silently. When none answers, the first error
//! is the answer. The composite these run on is the one the person may see, so
//! a hidden source is not among the sources.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::lookups::Lookup;

use spoolframe_catalog::flight::Flights;
use spoolframe_catalog::{
    Browsing, CatalogError, ItemQuery, Listed, Walk, WatchParts, merge_sorted,
};
use spoolframe_plex::{Changes, Stamp, Stamped, Tag};
use spoolframe_types::{
    Counted, ItemFilterValues, ItemSort, Library, LibraryId, LibraryKind, Namespace, SortKey,
};

/// The name a meta library of `kind` goes by.
pub fn title(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Movies => "Movies",
        LibraryKind::Shows => "Shows",
        LibraryKind::Music => "Music",
    }
}

/// The answers that came, a source's error left out and logged; the
/// first error if every source failed.
pub fn answered<T>(
    what: &str,
    answers: Vec<(LibraryId, Result<T, CatalogError>)>,
) -> Result<Vec<T>, CatalogError> {
    let mut ok = Vec::new();
    let mut first_error = None;
    for (source, answer) in answers {
        match answer {
            Ok(value) => ok.push(value),
            Err(e) => {
                tracing::warn!(%source, error = %e, "{what} of a meta library: left out");
                first_error.get_or_insert(e);
            }
        }
    }
    match first_error {
        Some(e) if ok.is_empty() => Err(e),
        _ => Ok(ok),
    }
}

/// How long a merged walk is kept.
pub const WALK_KEPT_FOR: Duration = Duration::from_secs(60);

/// How long a whole merged walk past [`WALK_KEPT_FOR`] is still answered
/// with, while it is walked again behind it ([`Lookup::Stale`]). A
/// library in use then walks its sources in the background, not while a
/// person waits. A partial walk is never answered with once past its
/// time: it is walked again at once.
pub const WALK_STALE_FOR: Duration = Duration::from_secs(600);

/// How many merged walks are kept at most; the oldest goes first.
const WALKS_KEPT: usize = 64;

/// How many items the merged walks kept may list together; the oldest
/// go first. A walk is kept up to [`WALK_STALE_FOR`], so without it a
/// large library walked under many filters would hold hundreds of MiB.
/// A walk that lists more on its own is not kept.
const WALKS_HOLD: usize = 500_000;

/// What a merged walk is kept by: the meta library, the sources the
/// person may see in it (so one person's is never another's), and the
/// query without the watch state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WalkKey {
    pub library: String,
    pub sources: Vec<String>,
    pub query: ItemQuery,
}

/// Merged walks kept for [`WALK_KEPT_FOR`], a partial one less
/// ([`Walk::kept_for`]), a whole one answered stale up to
/// [`WALK_STALE_FOR`], and the walks being made.
pub struct Walks {
    kept: Mutex<HashMap<WalkKey, Kept>>,
    /// [`WALKS_HOLD`], but in tests.
    hold: usize,
    /// The walks being made, so requests that miss together (a client's
    /// pages asked at once) walk every source once. The key holds the
    /// sources the person may see, so no one joins a walk of sources
    /// hidden from them.
    /// Each with its walk's stamp: a caller after a source's section
    /// changed walks again rather than join it.
    pub flights: Flights<WalkKey, Walk, CatalogError, Stamp>,
    /// What changed in Plex, which a walk's sources are checked against.
    changes: Arc<Changes>,
}

impl Default for Walks {
    fn default() -> Self {
        Self::following(Changes::new())
    }
}

/// A merged walk, when it was made, and when it began on the changes'
/// counter.
type Kept = Stamped<Arc<Walk>>;

fn fresh(kept: &Kept) -> bool {
    kept.at.elapsed() < kept.value.kept_for(WALK_KEPT_FOR)
}

/// Whether a walk past its time may still be answered with: a whole one
/// under [`WALK_STALE_FOR`].
fn stale(kept: &Kept) -> bool {
    kept.value.left_out.is_empty() && kept.at.elapsed() < WALK_STALE_FOR
}

/// What Plex library `library` is read from: its section and its server.
/// Nothing for a library of no Plex server.
pub fn section_tags(library: &LibraryId) -> Vec<Tag> {
    if library.namespace() != Namespace::Plex {
        return Vec::new();
    }
    let (server, local) = super::ids::library_local(library);
    vec![Tag::section(server, local.key()), Tag::server(server)]
}

/// What a walk of `sources` is built from: each one's section and server.
pub fn source_tags(sources: &[String]) -> Vec<Tag> {
    sources
        .iter()
        .filter_map(|source| source.parse::<LibraryId>().ok())
        .flat_map(|id| section_tags(&id))
        .collect()
}

impl Walks {
    /// Walks that go out of date as `changes` says.
    pub fn following(changes: Arc<Changes>) -> Self {
        Self {
            kept: Mutex::default(),
            hold: WALKS_HOLD,
            flights: Flights::default(),
            changes,
        }
    }

    /// Whether nothing `key`'s walk reads changed since `stamp`: whether
    /// a walk under way, begun then, may be joined. Not counted as out of
    /// date: nothing kept was found so.
    pub fn unchanged_since(&self, stamp: Stamp, key: &WalkKey) -> bool {
        self.changes.quiet_since(stamp) || self.changes.joins(&source_tags(&key.sources))(&stamp)
    }

    /// Now on the changes' counter, for a walk that begins now.
    pub fn stamp(&self) -> Stamp {
        self.changes.stamp()
    }

    /// The walk kept for `key`, or why there is none; not counted, as a
    /// miss may turn out joined ([`super::lookups::after_flight`]). One
    /// whose sources changed since it began is expired, not stale.
    pub fn find(&self, key: &WalkKey) -> Lookup<Arc<Walk>> {
        // Before the lock: no other caller waits on the tags' parsing.
        let tags = source_tags(&key.sources);
        match self.kept.lock().get(key) {
            None => Lookup::Miss,
            Some(kept) if !self.changes.fresh(kept.stamp, &tags) => Lookup::Expired,
            Some(kept) if fresh(kept) => Lookup::Hit(kept.value.clone()),
            Some(kept) if stale(kept) => Lookup::Stale(kept.value.clone()),
            Some(_) => Lookup::Expired,
        }
    }

    /// Keep `walk`, begun now.
    pub fn keep(&self, key: WalkKey, walk: Arc<Walk>) {
        self.keep_at(key, walk, Instant::now(), self.stamp());
    }

    /// Keep `walk`, begun `at` and at `stamp`: its age counts from its
    /// start, as its stamp does, so it is never kept past what a change
    /// is remembered ([`spoolframe_plex::changes::FORGOTTEN_AFTER`]).
    pub fn keep_at(&self, key: WalkKey, walk: Arc<Walk>, at: Instant, stamp: Stamp) {
        let mut kept = self.kept.lock();
        kept.retain(|_, k| fresh(k) || stale(k));
        // The walk it replaces is not answered with either.
        kept.remove(&key);
        let size = walk.items.len();
        if size > self.hold {
            return;
        }
        let mut held: usize = kept.values().map(|k| k.value.items.len()).sum();
        while kept.len() >= WALKS_KEPT || held + size > self.hold {
            let Some(oldest) = kept
                .iter()
                .min_by_key(|(_, k)| k.at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(gone) = kept.remove(&oldest) {
                held -= gone.value.items.len();
            }
        }
        kept.insert(key, Stamped::new(at, stamp, walk));
    }
}

/// Each source's walk, in source order, and the sources left out
/// because their server cannot be reached. Any other error is the
/// answer: a source is never dropped silently. When none answers, the
/// first error is.
pub fn walked(
    answers: Vec<(LibraryId, Result<Walk, CatalogError>)>,
) -> Result<(Vec<Vec<Listed>>, Vec<LibraryId>), CatalogError> {
    let mut walks = Vec::new();
    let mut left_out = Vec::new();
    let mut first = None;
    for (source, answer) in answers {
        match answer {
            Ok(walk) => walks.push(walk.items),
            Err(e @ CatalogError::Unreachable { .. }) => {
                tracing::warn!(%source, error = %e, "a meta library's source cannot be reached: left out");
                left_out.push(source);
                first.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    match first {
        Some(e) if walks.is_empty() => Err(e),
        _ => Ok((walks, left_out)),
    }
}

/// Walks, each in `sort`'s order, as one.
pub fn merge_walks(walks: Vec<Vec<Listed>>, sort: ItemSort) -> Vec<Listed> {
    merge_sorted(walks, sort, |listed: &Listed| listed.sort.clone())
}

/// What every source can be sorted and filtered by: the sorts, parts and
/// ranges each has; the watch state in the catalog only when every
/// source keeps it there. Never by size (review of P9-12): a walk has no
/// size to merge sources by, so a meta library would list them one
/// after another.
pub fn common_browsing(all: Vec<Browsing>) -> Browsing {
    let mut all = all.into_iter();
    let Some(first) = all.next() else {
        return Browsing::plain();
    };
    let mut first = first;
    first.sorts.retain(|s| *s != SortKey::Size);
    all.fold(first, |mut common, next| {
        common.sorts.retain(|s| next.sorts.contains(s));
        common.filters.retain(|f| next.filters.contains(f));
        common
            .dynamic_ranges
            .retain(|r| next.dynamic_ranges.contains(r));
        if next.watch != WatchParts::InCatalog {
            common.watch = next.watch;
        }
        common
    })
}

/// Whether a meta library's only source, browsed as `browsing` says,
/// answers `query` page by page itself, rather than being walked: it
/// sorts by `query`'s key and has every filter part asked (the Source part
/// aside, which is the meta library's), and the query needs no watch
/// state, or the source applies it given the viewer
/// ([`WatchParts::InCatalog`]). A function of the query and the source
/// alone, so every page of one query is answered the same way.
pub fn answers_alone(browsing: &Browsing, query: &ItemQuery) -> bool {
    let watch_state = !query.needs_viewer()
        || (browsing.watch == WatchParts::InCatalog && query.viewer.is_some());
    watch_state
        && browsing
            .refuses(Some(&query.sort), Some(&of_source(query).filter))
            .is_none()
}

/// `query` as one of a meta library's sources is asked it: without the
/// Source part, which is the meta library's and no source has.
pub fn of_source(query: &ItemQuery) -> ItemQuery {
    let mut each = query.clone();
    each.filter.sources.clear();
    each
}

/// The values every source's items have, each counted across them all;
/// the sorts and parts every source has.
pub fn union_values(all: Vec<ItemFilterValues>) -> ItemFilterValues {
    fn add<K: Ord, T: Clone>(
        into: &mut BTreeMap<K, Counted<T>>,
        values: &[Counted<T>],
        key: impl Fn(&T) -> K,
    ) {
        for value in values {
            into.entry(key(&value.value))
                .and_modify(|kept| {
                    kept.count = match (kept.count, value.count) {
                        (Some(a), Some(b)) => Some(a.saturating_add(b)),
                        (a, b) => a.or(b),
                    }
                })
                .or_insert_with(|| value.clone());
        }
    }
    let mut genres = BTreeMap::new();
    let mut years = BTreeMap::new();
    let mut ratings = BTreeMap::new();
    let mut resolutions = Vec::<Counted<_>>::new();
    let mut ranges = Vec::<Counted<_>>::new();
    let mut sorts: Option<Vec<SortKey>> = None;
    let mut filters: Option<Vec<spoolframe_types::FilterPart>> = None;
    for values in &all {
        add(&mut genres, &values.genres, |g: &String| g.to_lowercase());
        add(&mut years, &values.years, |y: &u16| std::cmp::Reverse(*y));
        add(&mut ratings, &values.content_ratings, Clone::clone);
        for value in &values.resolutions {
            match resolutions
                .iter_mut()
                .find(|kept| kept.value == value.value)
            {
                Some(kept) => kept.count = sum(kept.count, value.count),
                None => resolutions.push(value.clone()),
            }
        }
        for value in &values.dynamic_ranges {
            match ranges.iter_mut().find(|kept| kept.value == value.value) {
                Some(kept) => kept.count = sum(kept.count, value.count),
                None => ranges.push(value.clone()),
            }
        }
        sorts = Some(match sorts {
            None => values.sorts.clone(),
            Some(mut kept) => {
                kept.retain(|s| values.sorts.contains(s));
                kept
            }
        });
        filters = Some(match filters {
            None => values.filters.clone(),
            Some(mut kept) => {
                kept.retain(|f| values.filters.contains(f));
                kept
            }
        });
    }
    ItemFilterValues {
        genres: genres.into_values().collect(),
        years: years.into_values().collect(),
        content_ratings: ratings.into_values().collect(),
        resolutions,
        dynamic_ranges: ranges,
        // Never by size, as [`common_browsing`] says.
        sorts: sorts
            .unwrap_or_default()
            .into_iter()
            .filter(|s| *s != SortKey::Size)
            .collect(),
        filters: filters.unwrap_or_default(),
        sources: Vec::new(),
    }
}

fn sum(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (a, b) => a.or(b),
    }
}

/// The sources of the meta library of `kind` among `libraries`: this
/// server's own of that kind, in order; never a paired server's.
pub fn sources(libraries: &[Library], kind: LibraryKind) -> Vec<Library> {
    libraries
        .iter()
        .filter(|l| l.kind == kind && l.id.remote().is_none())
        .cloned()
        .collect()
}

/// Which of a meta library's sources a call takes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceSel {
    /// This server's own the view sees: Home, with no Source filter.
    All,
    /// These, in the order given; none at all is an empty library.
    Only(Vec<LibraryId>),
}

impl SourceSel {
    /// As a filter's `sources` carry it to the catalog: none named is
    /// [`SourceSel::All`]. A selection of none never gets this far: the
    /// client handler answers it with an empty page
    /// ([`resolve_sources`]).
    pub fn of(named: &[LibraryId]) -> Self {
        if named.is_empty() {
            SourceSel::All
        } else {
            SourceSel::Only(named.to_vec())
        }
    }
}

/// The sources a person's request takes in, resolved once: of `listed`
/// (the meta library's sources in their scope, as listed to them), those
/// `named`; every one of them when none is named and the scope is not
/// Home (`scoped`); else Home's, [`SourceSel::All`]. A name not listed
/// (unknown, hidden from them, or a paired library outside the scope)
/// keeps nothing.
pub fn resolve_sources(
    listed: &[spoolframe_types::LibrarySource],
    scoped: bool,
    named: &[LibraryId],
) -> SourceSel {
    let is_listed = |id: &LibraryId| listed.iter().any(|s| s.id == *id);
    if !named.is_empty() {
        return SourceSel::Only(named.iter().filter(|id| is_listed(id)).cloned().collect());
    }
    if scoped {
        return SourceSel::Only(listed.iter().map(|s| s.id.clone()).collect());
    }
    SourceSel::All
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk_key(library: &str) -> WalkKey {
        WalkKey {
            library: library.into(),
            sources: vec!["plex:1".into()],
            query: ItemQuery::plain(),
        }
    }

    fn empty_walk() -> Arc<Walk> {
        Arc::new(Walk {
            items: Vec::new(),
            left_out: Vec::new(),
        })
    }

    /// A merged walk never kept is a miss; one kept this minute, a hit.
    #[test]
    fn a_walk_is_missed_until_kept_then_hit() {
        let walks = Walks::default();
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "miss");
        walks.keep(walk_key("meta:movies"), empty_walk());
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "hit");
    }

    /// A merged walk past its stale time is found expired, not missed:
    /// the two cost the same walk, but only one says the time is short.
    #[test]
    fn a_walk_past_its_stale_time_is_expired() {
        let walks = Walks::default();
        let long_ago = Instant::now() - WALK_STALE_FOR - Duration::from_secs(1);
        walks.keep_at(
            walk_key("meta:movies"),
            empty_walk(),
            long_ago,
            walks.stamp(),
        );
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "expired");
    }

    /// A whole walk past its minute, under its stale time, is answered
    /// stale; and kept as another walk is kept.
    #[test]
    fn a_whole_walk_past_its_minute_is_stale() {
        let walks = Walks::default();
        let a_while_ago = Instant::now() - WALK_KEPT_FOR - Duration::from_secs(1);
        walks.keep_at(
            walk_key("meta:movies"),
            empty_walk(),
            a_while_ago,
            walks.stamp(),
        );
        walks.keep(walk_key("meta:shows"), empty_walk());
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "stale");
    }

    /// A partial walk is never answered stale: past its few seconds it is
    /// expired, so the source left out is asked again.
    #[test]
    fn a_partial_walk_is_never_stale() {
        let walks = Walks::default();
        let partial = Arc::new(Walk {
            items: Vec::new(),
            left_out: vec!["plex:cabin:1".parse().unwrap()],
        });
        let a_while_ago =
            Instant::now() - spoolframe_catalog::PARTIAL_KEPT_FOR - Duration::from_secs(1);
        walks.keep_at(walk_key("meta:movies"), partial, a_while_ago, walks.stamp());
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "expired");
    }

    /// A whole walk of `size` films.
    fn walk_of(size: usize) -> Arc<Walk> {
        Arc::new(Walk {
            items: (0..size)
                .map(|n| Listed {
                    id: format!("plex:movie:{n}").parse().unwrap(),
                    leaves: None,
                    sort: None,
                })
                .collect(),
            left_out: Vec::new(),
        })
    }

    /// The walks kept list no more items together than their hold: the
    /// oldest go to make room, and a walk larger than the hold is not
    /// kept at all.
    #[test]
    fn the_walks_kept_stay_within_their_hold_the_oldest_going_first() {
        let walks = Walks {
            hold: 10,
            ..Walks::default()
        };
        let ago = |secs| Instant::now() - Duration::from_secs(secs);
        walks.keep_at(walk_key("meta:a"), walk_of(4), ago(3), walks.stamp());
        walks.keep_at(walk_key("meta:b"), walk_of(4), ago(2), walks.stamp());
        walks.keep_at(walk_key("meta:c"), walk_of(4), ago(1), walks.stamp());
        assert_eq!(walks.find(&walk_key("meta:a")).outcome(), "miss");
        assert_eq!(walks.find(&walk_key("meta:b")).outcome(), "hit");
        assert_eq!(walks.find(&walk_key("meta:c")).outcome(), "hit");
        walks.keep(walk_key("meta:d"), walk_of(11));
        assert_eq!(walks.find(&walk_key("meta:d")).outcome(), "miss");
        assert_eq!(walks.find(&walk_key("meta:b")).outcome(), "hit");
    }

    /// Walks merge by what each item was sorted by; one with no value
    /// comes last, descending too.
    #[test]
    fn walks_merge_by_their_sort_values() {
        use spoolframe_catalog::SortValue;
        let listed = |key: &str, at: Option<i64>| Listed {
            id: format!("plex:movie:{key}").parse().unwrap(),
            leaves: None,
            sort: at.map(SortValue::Number),
        };
        let newest = ItemSort {
            key: SortKey::Added,
            descending: true,
        };
        let merged = merge_walks(
            vec![
                vec![listed("a", Some(30)), listed("b", None)],
                vec![listed("c", Some(40)), listed("d", Some(10))],
            ],
            newest,
        );
        let order: Vec<&str> = merged.iter().map(|l| l.id.key()).collect();
        assert_eq!(order, ["c", "a", "d", "b"]);
    }

    #[test]
    fn values_are_counted_across_sources_and_sorts_are_those_all_have() {
        let one = ItemFilterValues {
            genres: vec![Counted {
                value: "Drama".into(),
                count: Some(2),
            }],
            sorts: vec![SortKey::Title, SortKey::Added, SortKey::Rating],
            ..Default::default()
        };
        let two = ItemFilterValues {
            genres: vec![
                Counted {
                    value: "drama".into(),
                    count: Some(3),
                },
                Counted {
                    value: "Action".into(),
                    count: Some(1),
                },
            ],
            sorts: vec![SortKey::Title, SortKey::Added],
            ..Default::default()
        };
        let all = union_values(vec![one, two]);
        let genres: Vec<(&str, Option<u32>)> = all
            .genres
            .iter()
            .map(|g| (g.value.as_str(), g.count))
            .collect();
        assert_eq!(genres, [("Action", Some(1)), ("Drama", Some(5))]);
        assert_eq!(all.sorts, [SortKey::Title, SortKey::Added]);
    }

    /// Review of P9-12: a meta library is never sorted by size, which a
    /// walk cannot merge its sources by.
    #[test]
    fn a_meta_library_is_not_sorted_by_size() {
        let movies = Browsing::cached(LibraryKind::Movies);
        assert!(movies.sorts.contains(&SortKey::Size));
        let common = common_browsing(vec![movies.clone(), movies]);
        assert!(!common.sorts.contains(&SortKey::Size), "{:?}", common.sorts);
        assert!(common.sorts.contains(&SortKey::Title));
        let values = ItemFilterValues {
            sorts: vec![SortKey::Title, SortKey::Size],
            ..ItemFilterValues::default()
        };
        assert_eq!(union_values(vec![values]).sorts, [SortKey::Title]);
    }

    /// A one-source page is asked of the source when it sorts and filters
    /// so itself; a watch-state part the server applies, a sort or a part
    /// it lacks, are walked.
    #[test]
    fn a_source_answers_alone_only_what_it_sorts_and_filters_itself() {
        use spoolframe_catalog::Viewer;
        use spoolframe_types::{FilterPart, ItemFilter, WatchedState};
        let plex = Browsing {
            sorts: vec![SortKey::Title, SortKey::Added, SortKey::LastPlayed],
            filters: vec![FilterPart::Watched, FilterPart::Genres],
            dynamic_ranges: Vec::new(),
            watch: WatchParts::ByServer,
        };
        let by = |key: SortKey, filter: ItemFilter| ItemQuery {
            sort: ItemSort {
                key,
                descending: true,
            },
            filter,
            viewer: None,
        };
        let genres = ItemFilter {
            genres: vec!["Drama".into()],
            sources: vec!["plex:1".parse().unwrap()],
            ..ItemFilter::default()
        };
        let watched = ItemFilter {
            watched: vec![WatchedState::Unwatched],
            ..ItemFilter::default()
        };
        assert!(answers_alone(&plex, &ItemQuery::plain()));
        assert!(answers_alone(&plex, &by(SortKey::Added, genres.clone())));
        assert!(!answers_alone(
            &plex,
            &by(SortKey::Rating, ItemFilter::default())
        ));
        let years = ItemFilter {
            year_from: Some(1990),
            ..ItemFilter::default()
        };
        assert!(!answers_alone(&plex, &by(SortKey::Title, years)));
        assert!(!answers_alone(
            &plex,
            &by(SortKey::LastPlayed, ItemFilter::default())
        ));
        assert!(!answers_alone(&plex, &by(SortKey::Title, watched.clone())));
        let cache = Browsing {
            watch: WatchParts::InCatalog,
            ..plex
        };
        let mut theirs = by(SortKey::LastPlayed, watched);
        assert!(!answers_alone(&cache, &theirs), "no viewer to apply it for");
        theirs.viewer = Some(Viewer {
            principal: "local:1".into(),
            started_after_ms: 0,
        });
        assert!(answers_alone(&cache, &theirs));
    }

    /// A request's sources, resolved once: what it names of those listed,
    /// all of a scope's when it names none, Home's otherwise; a name not
    /// listed keeps nothing.
    #[test]
    fn a_request_s_sources_are_resolved_against_those_listed() {
        let listed = |ids: &[&str]| -> Vec<spoolframe_types::LibrarySource> {
            ids.iter()
                .map(|id| spoolframe_types::LibrarySource {
                    id: id.parse().unwrap(),
                    title: String::new(),
                    server: String::new(),
                })
                .collect()
        };
        let ids =
            |ids: &[&str]| -> Vec<LibraryId> { ids.iter().map(|i| i.parse().unwrap()).collect() };
        let ours = listed(&["plex:1", "plex:2"]);
        assert_eq!(resolve_sources(&ours, false, &[]), SourceSel::All);
        assert_eq!(
            resolve_sources(&ours, true, &[]),
            SourceSel::Only(ids(&["plex:1", "plex:2"]))
        );
        assert_eq!(
            resolve_sources(&ours, false, &ids(&["plex:2", "plex:9"])),
            SourceSel::Only(ids(&["plex:2"]))
        );
        assert_eq!(
            resolve_sources(&ours, false, &ids(&["plex:9"])),
            SourceSel::Only(Vec::new())
        );
        assert_eq!(resolve_sources(&[], true, &[]), SourceSel::Only(Vec::new()));
    }

    /// RFC-007: a merged walk whose source section changed in Plex is
    /// walked again, neither hit nor stale; one of other sources stays.
    #[test]
    fn a_walk_whose_source_changed_is_not_used() {
        let changes = Changes::new();
        let walks = Walks::following(changes.clone());
        let other = WalkKey {
            library: "meta:shows".into(),
            sources: vec!["plex:cabin:3".into()],
            query: ItemQuery::plain(),
        };
        walks.keep(walk_key("meta:movies"), empty_walk());
        walks.keep(other.clone(), empty_walk());
        changes.touch([Tag::section("plex", "1")]);
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "expired");
        assert_eq!(walks.find(&other).outcome(), "hit");
    }

    /// RFC-007: a walk begun before its source changed is not used, though
    /// it was kept after.
    #[test]
    fn a_walk_begun_before_a_change_is_not_used() {
        let changes = Changes::new();
        let walks = Walks::following(changes.clone());
        let began = walks.stamp();
        changes.touch([Tag::section("plex", "1")]);
        walks.keep_at(walk_key("meta:movies"), empty_walk(), Instant::now(), began);
        assert_eq!(walks.find(&walk_key("meta:movies")).outcome(), "expired");
    }
}
