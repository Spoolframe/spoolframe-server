//! What one PMS's requests did (P3-14): how many, how many failed, and how
//! long they took, for the server's metrics. Plain atomics: this crate
//! knows nothing of how they are reported.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The upper bounds of the latency buckets, in seconds: a LAN PMS answers
/// in milliseconds, a busy or sleeping one in seconds, and
/// `REQUEST_TIMEOUT` ends the rest.
pub const LATENCY_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// What a request to a PMS was for: the `call` label of its count, one
/// of a few fixed names, never an id, a title or a path. Most are told by
/// the request's route ([`Called::of_route`]); the few that share one
/// route with another are named where they are made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Called {
    /// One item by key, with its children: `/library/metadata/<key>`.
    Item,
    /// A film's own record, for its genres and range, read with its
    /// external ids by a sync walk.
    Details,
    /// An item's agents' ids (`imdb://…`).
    ExternalIds,
    /// Several items by key in one request.
    ItemsById,
    /// An item's children: `/library/metadata/<key>/children`.
    Children,
    /// A show's episodes at once: `/library/metadata/<key>/allLeaves`.
    Episodes,
    /// A page of a library, recently added, or a section's other lists.
    Listing,
    /// A search of a library or of the whole server.
    Search,
    /// An item looked for by an agent's id, across the libraries.
    Find,
    /// The libraries, or one library's own record.
    Sections,
    /// The playlists, or one playlist's items.
    Playlists,
    /// An image: a poster, a background, a person's photo.
    Image,
    /// Which library an image's item is in, before the image is fetched.
    ArtworkCheck,
    /// A watched mark or a position set for an account.
    Watch,
    /// A film's preview thumbnails.
    PreviewIndex,
    /// What the PMS calls itself.
    Identity,
    /// The parents of items a Plex event named, at one go
    /// ([`crate::listen`]).
    Parents,
    /// Any other.
    Other,
}

impl Called {
    /// Every one, in the order they are counted in.
    pub const ALL: [Called; 18] = [
        Called::Item,
        Called::Details,
        Called::ExternalIds,
        Called::ItemsById,
        Called::Children,
        Called::Episodes,
        Called::Listing,
        Called::Search,
        Called::Find,
        Called::Sections,
        Called::Playlists,
        Called::Image,
        Called::ArtworkCheck,
        Called::Watch,
        Called::PreviewIndex,
        Called::Identity,
        Called::Parents,
        Called::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Called::Item => "item",
            Called::Details => "details",
            Called::ExternalIds => "external_ids",
            Called::ItemsById => "items_by_id",
            Called::Children => "children",
            Called::Episodes => "episodes",
            Called::Listing => "listing",
            Called::Search => "search",
            Called::Find => "find",
            Called::Sections => "sections",
            Called::Playlists => "playlists",
            Called::Image => "image",
            Called::ArtworkCheck => "artwork_check",
            Called::Watch => "watch",
            Called::PreviewIndex => "preview_index",
            Called::Identity => "identity",
            Called::Parents => "parents",
            Called::Other => "other",
        }
    }

    /// What a request to `route` is for, with its `ids` keys in it, as
    /// [`crate::route`] makes them: keys replaced by `{id}`.
    pub(crate) fn of_route(route: &str, ids: usize) -> Self {
        let segments: Vec<&str> = route.trim_start_matches('/').split('/').collect();
        match segments.as_slice() {
            [""] | ["identity"] => Called::Identity,
            ["library", "metadata", "{id}"] if ids > 1 => Called::ItemsById,
            ["library", "metadata", "{id}"] => Called::Item,
            ["library", "metadata", "{id}", "children"] => Called::Children,
            ["library", "metadata", "{id}", "allLeaves"] => Called::Episodes,
            ["library", "metadata", "{id}", _, "{id}"] | ["photo", ":", "transcode"] => {
                Called::Image
            }
            ["library", "sections"] | ["library", "sections", "{id}"] => Called::Sections,
            ["library", "sections", "{id}", "search"] | ["hubs", "search"] => Called::Search,
            ["library", "sections", "{id}", _] | ["library", "all" | "recentlyAdded"] => {
                Called::Listing
            }
            ["playlists", ..] => Called::Playlists,
            [":", "scrobble" | "unscrobble" | "progress" | "timeline"] => Called::Watch,
            ["library", "parts", "{id}", "indexes", _] => Called::PreviewIndex,
            _ => Called::Other,
        }
    }

    /// Its place in [`Self::ALL`], which lists the calls in their order.
    fn index(self) -> usize {
        self as usize
    }
}

/// Told how long each request took, as it ends: for a histogram recorded
/// value by value (the OTLP export's) rather than read as buckets.
pub type Observer = Arc<dyn Fn(Duration) + Send + Sync>;

/// Counted for every request to one PMS, whichever view of its catalog
/// made it.
#[derive(Default)]
pub struct RequestStats {
    requests: AtomicU64,
    /// Requests by what they were for, in [`Called::ALL`]'s order.
    by_call: [AtomicU64; Called::ALL.len()],
    errors: AtomicU64,
    /// Requests in each bucket alone, not cumulative.
    buckets: [AtomicU64; LATENCY_BUCKETS.len()],
    sum_micros: AtomicU64,
    observer: OnceLock<Observer>,
}

impl std::fmt::Debug for RequestStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestStats")
            .field("counts", &self.counts())
            .finish_non_exhaustive()
    }
}

/// [`RequestStats`] as they are now.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestCounts {
    pub requests: u64,
    /// Requests by what they were for: every one of [`Called::ALL`],
    /// none left out for having none.
    pub by_call: Vec<(&'static str, u64)>,
    /// Requests that failed: unreachable, refused, or an unexpected
    /// status. A 404 is an answer, not a failure.
    pub errors: u64,
    /// Cumulative: requests that took at most each bound, in seconds.
    pub buckets: Vec<(f64, u64)>,
    pub sum_seconds: f64,
}

impl RequestStats {
    pub(crate) fn record(&self, called: Called, took: Duration, failed: bool) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.by_call[called.index()].fetch_add(1, Ordering::Relaxed);
        if failed {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        let secs = took.as_secs_f64();
        if let Some(i) = LATENCY_BUCKETS.iter().position(|&le| secs <= le) {
            self.buckets[i].fetch_add(1, Ordering::Relaxed);
        }
        self.sum_micros
            .fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        if let Some(observer) = self.observer.get() {
            observer(took);
        }
    }

    /// Tell `observer` of every request from now on. Only the first is
    /// kept: the stats are one PMS's, and so is whoever watches them.
    pub fn observe(&self, observer: Observer) {
        let _ = self.observer.set(observer);
    }

    pub fn counts(&self) -> RequestCounts {
        let mut cumulative = 0;
        let buckets = LATENCY_BUCKETS
            .iter()
            .zip(&self.buckets)
            .map(|(&le, n)| {
                cumulative += n.load(Ordering::Relaxed);
                (le, cumulative)
            })
            .collect();
        RequestCounts {
            requests: self.requests.load(Ordering::Relaxed),
            by_call: Called::ALL
                .iter()
                .zip(&self.by_call)
                .map(|(called, n)| (called.as_str(), n.load(Ordering::Relaxed)))
                .collect(),
            errors: self.errors.load(Ordering::Relaxed),
            buckets,
            sum_seconds: self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call's index is its place in `ALL`, as the counts are kept.
    #[test]
    fn every_call_is_at_its_index_in_all() {
        for (at, called) in Called::ALL.iter().enumerate() {
            assert_eq!(called.index(), at, "{called:?}");
        }
    }

    #[test]
    fn buckets_are_cumulative_and_failures_counted_apart() {
        let stats = RequestStats::default();
        stats.record(Called::Item, Duration::from_millis(3), false);
        stats.record(Called::Item, Duration::from_millis(300), true);
        stats.record(Called::Listing, Duration::from_secs(20), true);
        let counts = stats.counts();
        assert_eq!(counts.requests, 3);
        assert_eq!(counts.errors, 2);
        assert_eq!(counts.buckets[0], (0.005, 1));
        assert_eq!(counts.buckets[6], (0.5, 2));
        // Over the last bound: only in +Inf, which is `requests`.
        assert_eq!(counts.buckets.last(), Some(&(10.0, 2)));
        assert!((counts.sum_seconds - 20.303).abs() < 1e-9);
    }

    /// Each request is counted under what it was for, and every call is
    /// there, with none too.
    #[test]
    fn requests_are_counted_by_call() {
        let stats = RequestStats::default();
        stats.record(Called::Item, Duration::from_millis(3), false);
        stats.record(Called::Item, Duration::from_millis(3), false);
        stats.record(Called::Episodes, Duration::from_millis(3), true);
        let by_call = stats.counts().by_call;
        assert_eq!(by_call.len(), Called::ALL.len());
        let of = |name: &str| by_call.iter().find(|(n, _)| *n == name).map(|(_, n)| *n);
        assert_eq!(
            (of("item"), of("episodes"), of("details")),
            (Some(2), Some(1), Some(0))
        );
    }

    /// A request's route tells what it was for; ids, titles and paths
    /// never reach the label.
    #[test]
    fn a_route_tells_the_call() {
        let of = |path: &str| {
            let (route, ids) = crate::route(path);
            Called::of_route(&route, ids).as_str()
        };
        assert_eq!(of("/library/metadata/10"), "item");
        assert_eq!(of("/library/metadata/1,2,3"), "items_by_id");
        assert_eq!(of("/library/metadata/10/children"), "children");
        assert_eq!(of("/library/metadata/10/allLeaves"), "episodes");
        assert_eq!(of("/library/metadata/1/thumb/1786645049"), "image");
        assert_eq!(of("/photo/:/transcode"), "image");
        assert_eq!(of("/library/sections"), "sections");
        assert_eq!(of("/library/sections/3"), "sections");
        assert_eq!(of("/library/sections/3/all?type=1"), "listing");
        assert_eq!(of("/library/sections/3/genre"), "listing");
        assert_eq!(of("/library/recentlyAdded"), "listing");
        assert_eq!(of("/library/sections/3/search"), "search");
        assert_eq!(of("/hubs/search"), "search");
        assert_eq!(of("/playlists/7/items"), "playlists");
        assert_eq!(of("/:/scrobble"), "watch");
        assert_eq!(of("/library/parts/5/indexes/sd"), "preview_index");
        assert_eq!(of("/"), "identity");
        assert_eq!(of("/some/thing/new"), "other");
    }

    #[test]
    fn an_observer_is_told_each_request_s_time() {
        let stats = RequestStats::default();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let told = seen.clone();
        stats.observe(Arc::new(move |took| told.lock().unwrap().push(took)));
        stats.record(Called::Item, Duration::from_millis(3), false);
        stats.record(Called::Item, Duration::from_millis(300), true);
        assert_eq!(
            *seen.lock().unwrap(),
            [Duration::from_millis(3), Duration::from_millis(300)]
        );
    }
}
