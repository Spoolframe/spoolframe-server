//! Sorting and filtering a library's items:
//! what a catalog is asked, and what it says it can do.
//!
//! A catalog sorts and filters by what it has of the items themselves. The
//! session user's watch state is the server's, not the catalog's: a
//! catalog that keeps its items beside it (the paired servers' cache, in
//! the server's own database) applies it too, and says so
//! ([`WatchParts::InCatalog`]); one that does not (Plex) leaves the
//! `watched` filter and the `last_played` sort to the server, which walks
//! the catalog's order ([`crate::Catalog::walk_items`]) and applies them.

use spoolframe_types::{
    Counted, DynamicRange, FilterPart, Item, ItemFilter, ItemFilterValues, ItemSort, LibraryKind,
    MediaId, SortKey,
};

/// What [`crate::Catalog::query_items`] is asked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ItemQuery {
    pub sort: ItemSort,
    pub filter: ItemFilter,
    /// Whose watch state the `watched` filter and the `last_played` sort
    /// go by, for a catalog that applies them itself; `None` when the
    /// query has neither.
    pub viewer: Option<Viewer>,
}

impl ItemQuery {
    /// Every item, by title: the order `Items` gives without a sort.
    pub fn plain() -> Self {
        Self {
            sort: ItemSort::DEFAULT,
            filter: ItemFilter::default(),
            viewer: None,
        }
    }

    /// Whether it asks for the user's watch state.
    pub fn needs_viewer(&self) -> bool {
        self.sort.key == SortKey::LastPlayed || !self.filter.watched.is_empty()
    }

    /// This query without the parts that need the user's watch state:
    /// ordered by title instead of last played, and without the
    /// `watched` filter. What the server asks a catalog that leaves those
    /// to it, and orders the answer itself.
    pub fn without_watch_state(&self) -> Self {
        let sort = match self.sort.key {
            SortKey::LastPlayed => ItemSort::DEFAULT,
            _ => self.sort,
        };
        Self {
            sort,
            filter: ItemFilter {
                watched: Vec::new(),
                ..self.filter.clone()
            },
            viewer: None,
        }
    }
}

/// The session user, as their watch state is kept.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Viewer {
    /// As the watch state is kept: `local:<uuid>`.
    pub principal: String,
    /// The least position, in milliseconds, that counts as started: an
    /// item played less than this and not watched is unwatched.
    pub started_after_ms: u64,
}

/// Who applies the `watched` filter and the `last_played` sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchParts {
    /// The catalog, given a [`Viewer`].
    InCatalog,
    /// The server, over [`crate::Catalog::walk_items`].
    ByServer,
}

/// What a library can be sorted and filtered by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browsing {
    /// In [`SortKey::ALL`]'s order.
    pub sorts: Vec<SortKey>,
    pub filters: Vec<FilterPart>,
    pub dynamic_ranges: Vec<DynamicRange>,
    pub watch: WatchParts,
}

impl Browsing {
    /// Only by title, and no filter: a catalog that cannot do more.
    pub fn plain() -> Self {
        Self {
            sorts: vec![SortKey::Title],
            filters: Vec::new(),
            dynamic_ranges: Vec::new(),
            watch: WatchParts::ByServer,
        }
    }

    /// What a paired server's library of `kind`, in the cache, is sorted
    /// and filtered by: whatever its items carry (a movie every key, part
    /// and range; a show no duration, size or quality; music its title,
    /// when it was added and its genres), and the user's watch state,
    /// joined in the cache's own database.
    pub fn cached(kind: LibraryKind) -> Self {
        use FilterPart::*;
        use SortKey::*;
        let (sorts, filters, dynamic_ranges) = match kind {
            LibraryKind::Movies => (
                SortKey::ALL.to_vec(),
                vec![
                    Watched,
                    Genres,
                    Years,
                    ContentRatings,
                    Resolutions,
                    DynamicRanges,
                ],
                vec![
                    DynamicRange::Sdr,
                    DynamicRange::Hdr,
                    DynamicRange::DolbyVision,
                ],
            ),
            LibraryKind::Shows => (
                vec![Title, Released, Added, LastPlayed, Rating, AudienceRating],
                vec![Watched, Genres, Years, ContentRatings],
                Vec::new(),
            ),
            LibraryKind::Music => (vec![Title, Added], vec![Genres], Vec::new()),
        };
        Self {
            sorts,
            filters,
            dynamic_ranges,
            watch: WatchParts::InCatalog,
        }
    }

    /// Why `query` cannot be asked of this library, if it cannot.
    pub fn refuses(&self, sort: Option<&ItemSort>, filter: Option<&ItemFilter>) -> Option<String> {
        self.values().refuses(sort, filter)
    }

    /// What a client is told of it, with no values listed yet.
    pub fn values(&self) -> ItemFilterValues {
        ItemFilterValues {
            dynamic_ranges: self
                .dynamic_ranges
                .iter()
                .map(|&value| Counted { value, count: None })
                .collect(),
            sorts: self.sorts.clone(),
            filters: self.filters.clone(),
            ..ItemFilterValues::default()
        }
    }
}

/// What a library is sorted and filtered by, of one item, beyond what
/// [`spoolframe_types::Item`] carries: what a catalog's listing has of it
/// ([`crate::Catalog::items_with_facts`]), or its own record
/// ([`crate::Catalog::details`]). What a paired server is sent of an item
/// for its cache to sort and filter by. Each is `None` or empty where the
/// catalog does not say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// The catalog's own sort title, when it has one.
    pub sort_title: Option<String>,
    /// The day it first came out, `YYYY-MM-DD`: a show's first airing.
    pub released: Option<String>,
    /// Unix seconds.
    pub added_at: Option<i64>,
    /// 0 to 100: tenths of the 0 to 10 rating.
    pub rating_tenths: Option<u16>,
    pub audience_rating_tenths: Option<u16>,
    /// Whose each rating is, from the catalog's rating image.
    pub rating_source: Option<spoolframe_types::RatingSource>,
    pub audience_rating_source: Option<spoolframe_types::RatingSource>,
    /// A film's first version's file size, in bytes.
    pub size: Option<u64>,
    pub resolution: Option<spoolframe_types::Resolution>,
    /// `Sdr`, `Hdr` (HDR without Dolby Vision) or `DolbyVision`.
    pub dynamic_range: Option<DynamicRange>,
    /// Every genre, in the catalog's order; a listing may have only the
    /// first few, its own record all of them.
    pub genres: Vec<String>,
    /// When the catalog last changed it, Unix seconds. Not sent to a
    /// paired server: a sync walk reads it, with [`Facts::leaves`], to
    /// tell whether a show or an artist must be walked again.
    pub updated_at: Option<i64>,
    /// A show's episodes, an album's tracks: how many its listing says.
    /// Not sent to a paired server either.
    pub leaves: Option<u32>,
}

impl Facts {
    /// A rating of 0 to 10 in tenths; `None` for one out of range.
    pub fn tenths(rating: f64) -> Option<u16> {
        let tenths = (rating * 10.0).round();
        (0.0..=100.0).contains(&tenths).then_some(tenths as u16)
    }
}

/// One item of a walk: its id, and for a show how many episodes it has,
/// what its watched state is judged by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: MediaId,
    pub leaves: Option<u32>,
    /// What it was sorted by in the walk, as [`sort_value`] reads it:
    /// how walks of several libraries are merged into one (P9-12).
    /// `None` where the catalog does not say.
    pub sort: Option<SortValue>,
}

/// A value an item is sorted by, as [`sort_value`] reads it: what lists
/// sorted alike, from several libraries, are merged by (P9-12).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SortValue {
    Number(i64),
    Text(String),
}

/// What `item` is sorted by under `key`: its sort title, case aside; its
/// release (a movie's day, else its year); when it was added; its
/// ratings, running time or size. `None` where it has none, and for the
/// watch state's `last_played`, which only the server knows.
pub fn sort_value(item: &Item, key: SortKey) -> Option<SortValue> {
    use std::time::UNIX_EPOCH;
    let number = |n: Option<i64>| n.map(SortValue::Number);
    let merge = item.merge();
    match key {
        SortKey::Title => Some(SortValue::Text(
            spoolframe_types::browse::sort_title(item.title()).to_lowercase(),
        )),
        SortKey::Released => {
            let day =
                |y: u16, m: u8, d: u8| i64::from(y) * 10_000 + i64::from(m) * 100 + i64::from(d);
            let year = |y: Option<u16>| y.map(|y| day(y, 0, 0));
            number(match item {
                Item::Movie(m) => m
                    .release_date
                    .map(|d| day(d.year(), d.month(), d.day()))
                    .or_else(|| year(m.year)),
                Item::Show(s) => year(s.year),
                Item::Album(a) => year(a.year),
                _ => None,
            })
        }
        SortKey::Added => number(
            merge
                .and_then(|m| m.added_at)
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
        ),
        SortKey::Rating => number(merge.and_then(|m| m.rating_tenths).map(i64::from)),
        SortKey::AudienceRating => {
            number(merge.and_then(|m| m.audience_rating_tenths).map(i64::from))
        }
        SortKey::Duration => number(
            item.duration()
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
        ),
        SortKey::Size => number(
            merge
                .and_then(|m| m.size)
                .map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
        ),
        SortKey::LastPlayed | SortKey::Unknown => None,
    }
}

/// `lists`, each already in `sort`'s order, as one list in it (P9-12):
/// a k-way merge that trusts each list's own order and never reorders
/// within one, so the first `n` merged depend only on each list's first
/// `n`. A page cut from merged heads is then the same as one cut from
/// the merged whole, even where a catalog's order (Plex's collation of
/// `titleSort`) and the values read here disagree. At each step the head
/// that sorts first is taken; ties go to the earlier list. An entry with
/// no value comes after those with one, both ways, as each catalog puts
/// it.
pub fn merge_sorted<T>(
    lists: Vec<Vec<T>>,
    sort: ItemSort,
    value: impl Fn(&T) -> Option<SortValue>,
) -> Vec<T> {
    let before = |a: &Option<SortValue>, b: &Option<SortValue>| match (a, b) {
        (Some(a), Some(b)) if sort.descending => b < a,
        (Some(a), Some(b)) => a < b,
        (Some(_), None) => true,
        _ => false,
    };
    let total = lists.iter().map(Vec::len).sum();
    let mut heads: Vec<std::collections::VecDeque<(Option<SortValue>, T)>> = lists
        .into_iter()
        .map(|list| {
            list.into_iter()
                .map(|entry| (value(&entry), entry))
                .collect()
        })
        .collect();
    let mut merged = Vec::with_capacity(total);
    loop {
        let mut best: Option<usize> = None;
        for (i, list) in heads.iter().enumerate() {
            let Some((candidate, _)) = list.front() else {
                continue;
            };
            let take = best.is_none_or(|b| {
                heads[b]
                    .front()
                    .is_some_and(|(current, _)| before(candidate, current))
            });
            if take {
                best = Some(i);
            }
        }
        let Some(i) = best else {
            break;
        };
        if let Some((_, entry)) = heads[i].pop_front() {
            merged.push(entry);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_types::{ItemFilter, WatchedState};

    /// Review of P9-12: Plex orders a source by its `titleSort`, which
    /// the values read here may disagree with ("Zebra" sorted as "aaa").
    /// Pages cut from merged heads, as a meta library's are, then neither
    /// repeat nor skip an entry, and match the merged whole.
    #[test]
    fn pages_cut_from_merged_heads_match_the_merged_whole() {
        let text = |t: &str| Some(SortValue::Text(t.to_owned()));
        let a = vec!["zebra", "b", "c", "d"];
        let b = vec!["m", "n"];
        let value = |t: &&str| text(t);
        let whole = merge_sorted(vec![a.clone(), b.clone()], ItemSort::DEFAULT, value);
        assert_eq!(whole, ["m", "n", "zebra", "b", "c", "d"]);
        let limit = 2;
        let mut paged = Vec::new();
        for offset in (0..whole.len()).step_by(limit) {
            let head = offset + limit;
            let heads = vec![
                a.iter().take(head).copied().collect(),
                b.iter().take(head).copied().collect(),
            ];
            let merged = merge_sorted(heads, ItemSort::DEFAULT, value);
            paged.extend(merged.into_iter().skip(offset).take(limit));
        }
        assert_eq!(paged, whole);
    }

    #[test]
    fn without_the_watch_state_a_query_orders_by_title_and_keeps_its_other_parts() {
        let query = ItemQuery {
            sort: ItemSort {
                key: SortKey::LastPlayed,
                descending: true,
            },
            filter: ItemFilter {
                watched: vec![WatchedState::Watched],
                genres: vec!["Drama".into()],
                ..ItemFilter::default()
            },
            viewer: None,
        };
        assert!(query.needs_viewer());
        let bare = query.without_watch_state();
        assert!(!bare.needs_viewer());
        assert_eq!(bare.sort, ItemSort::DEFAULT);
        assert_eq!(bare.filter.genres, vec!["Drama".to_owned()]);
    }

    #[test]
    fn plain_is_title_only_and_the_cache_has_size_and_dolby_vision() {
        let size = ItemSort {
            key: SortKey::Size,
            descending: false,
        };
        let dv = ItemFilter {
            dynamic_ranges: vec![DynamicRange::DolbyVision],
            ..ItemFilter::default()
        };
        let plain = Browsing::plain();
        assert!(plain.refuses(Some(&size), None).is_some());
        assert!(plain.refuses(None, Some(&dv)).is_some());
        assert_eq!(plain.refuses(Some(&ItemSort::DEFAULT), None), None);
        let cached = Browsing::cached(LibraryKind::Movies);
        assert_eq!(cached.refuses(Some(&size), Some(&dv)), None);
    }

    #[test]
    fn a_tv_library_has_no_resolution_and_music_no_watch_state() {
        let quality = ItemFilter {
            resolutions: vec![spoolframe_types::Resolution::Uhd],
            ..ItemFilter::default()
        };
        let shows = Browsing::cached(LibraryKind::Shows);
        assert!(shows.refuses(None, Some(&quality)).is_some());
        let watched = ItemFilter {
            watched: vec![WatchedState::Unwatched],
            ..ItemFilter::default()
        };
        assert!(
            Browsing::cached(LibraryKind::Music)
                .refuses(None, Some(&watched))
                .is_some()
        );
        assert_eq!(shows.refuses(None, Some(&watched)), None);
    }
}
