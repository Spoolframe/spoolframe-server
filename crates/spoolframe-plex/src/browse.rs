//! Sorting and filtering a section, by the
//! PMS itself: its own `sort` and filter parameters on
//! `/library/sections/{key}/all`, so a listing is as live as Plex is and
//! nothing of the section is copied.
//!
//! What a section can be sorted and filtered by is what the PMS lists for
//! it (`/library/sections/{key}/sorts` and `/filters`): a PMS ignores a
//! filter it does not know and answers every item, so one not listed is
//! never sent. No PMS sorts by file size. The user's watch state is the
//! server's: it walks the order asked here ([`PlexCatalog::walk`]) and
//! applies it.
//!
//! What a PMS's parameters mean, as checked against one (1.42):
//!
//! - `year>>=1990` is "after 1990" and `year<<=1999` "before 1999": both
//!   strict, so a range from `from` to `to` is sent as `from - 1` and
//!   `to + 1`.
//! - Values of one filter joined by commas are any of them
//!   (`genre=138,139`); the same filter twice is both.
//! - `push=1`, `or=1` and `pop=1` group filters: `push=1&hdr=1&or=1&dovi=1&pop=1`
//!   is HDR or Dolby Vision.
//! - An ascending sort lists the items with no value first, a descending
//!   one last. Without a value comes last both ways here, so an ascending
//!   listing is read as those with one (`rating>>=-1`) and then the rest.
//! - `/library/metadata/1,2,3` answers those items, in any order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use spoolframe_catalog::flight::{Flights, Role};
use spoolframe_catalog::{
    Browsing, CatalogError, Facts, ItemPage, ItemQuery, Listed, Page, SortValue, WatchParts,
};
use spoolframe_types::{
    Counted, DynamicRange, FilterPart, Item, ItemFilterValues, Library, LibraryId, LibraryKind,
    MediaId, RatingSource, Resolution, SortKey,
};
use std::sync::Mutex;

use futures_util::{StreamExt as _, TryStreamExt as _, stream};

use crate::changes::{Stamp, Stamped, Tag};
use crate::wire::{Directory, MediaContainer, Metadata, SectionKey};
use crate::{Call, Called, PlexCatalog, Source, convert, kept, plex_key};

/// How long what a section sorts and filters by is kept: it changes only
/// with the PMS's version.
pub(crate) const KNOWN_FOR: Duration = Duration::from_secs(600);

/// Items per request of a walk.
const WALK_PAGE: u32 = 1_000;

/// Items per request of [`PlexCatalog::by_id`].
pub(crate) const BY_ID: usize = 100;

/// How many of one read's [`BY_ID`] requests are in flight at once, as
/// many as a listing's ([`crate::ITEM_REQUESTS`]). A page of up to 500
/// items is then one or two requests' time, not five.
const BY_ID_AT_ONCE: usize = 4;

/// What a walk leaves out of each item: it reads only the key, the kind
/// and a show's episode count, and these are most of each item's bytes.
const WALK_EXCLUDE_ELEMENTS: &str = "Media,Genre,Country,Director,Role,Writer,Producer,Guid,Rating,Collection,Label,Image,UltraBlurColors";
const WALK_EXCLUDE_FIELDS: &str = "summary,tagline,thumb,art,theme,studio";

/// The earliest release date sent as "has one": nothing in a library
/// came out before it.
const EARLIEST: &str = "1800-01-01";

/// One query parameter, as sent.
type Param = (String, String);

/// One query parameter this module always sends the same.
type Fixed = (&'static str, &'static str);

/// How many of a PMS's filter-value requests are in flight at once
/// ([`PlexCatalog::values`]), across every caller.
pub(crate) const FACETS_AT_ONCE: usize = 4;

/// How long a section's filter values are kept. A film added shows in
/// them within this, or at once when Plex's events say the section
/// changed (RFC-007). Five
/// minutes: they change only as a section does, and each library screen
/// asks for them.
pub(crate) const VALUES_KEPT_FOR: Duration = Duration::from_secs(300);

/// How many sections' filter values are kept at most; the oldest goes
/// first.
const VALUES_KEPT: usize = 64;

/// A section's filter values are kept by its key and the kind it is
/// browsed as, which says which parts it offers.
type ValuesKey = (String, LibraryKind);

/// What each section sorts and filters by, as the PMS last said, and the
/// values it has to filter by.
#[derive(Default)]
pub(crate) struct Sorting {
    sections: Mutex<HashMap<String, KnownSection>>,
    /// Each section's values, as Plex said them: never narrowed to a
    /// person, so they are the same for every caller whose view serves
    /// the section. A meta library still unions its sources per request.
    values: Mutex<HashMap<ValuesKey, KeptValues>>,
    /// The values being asked for, so callers that miss together ask
    /// Plex once.
    /// Each with its read's stamp: a caller after its section changed
    /// asks again rather than join it.
    filling: Flights<ValuesKey, ItemFilterValues, CatalogError, Stamp>,
    /// Which items [`PlexCatalog::by_id`] read lately.
    recent: Recent,
}

/// What a section sorts and filters by: when it was asked for, on the
/// clock and on the changes' counter.
type KnownSection = (Instant, Stamp, Arc<Section>);

/// A section's filter values: when they were asked for, on the clock and
/// on the changes' counter.
type KeptValues = Stamped<Arc<ItemFilterValues>>;

/// How long an item read by id counts as read lately ([`Recent`]).
const RECENT_FOR: Duration = Duration::from_secs(60);

/// The most items [`Recent`] remembers; the oldest go first.
const RECENT_KEPT: usize = 50_000;

/// The newest read of each hash, and every read oldest first.
type Reads = (HashMap<u64, Instant>, VecDeque<(u64, Instant)>);

/// The items [`PlexCatalog::by_id`] read in the last [`RECENT_FOR`], by a
/// hash of their rating key: only to count how many of a read were read
/// a moment ago (`plex.by_id`'s `recent`), which says whether keeping
/// read items would pay. Never a key itself, never exported.
pub(crate) struct Recent {
    hashes: std::collections::hash_map::RandomState,
    /// The newest read of each, and every read oldest first. A hash read
    /// again is in `order` twice; its older place goes without effect.
    held: Mutex<Reads>,
    kept: usize,
}

impl Default for Recent {
    fn default() -> Self {
        Self::keeping(RECENT_KEPT)
    }
}

impl Recent {
    fn keeping(kept: usize) -> Self {
        Self {
            hashes: Default::default(),
            held: Mutex::default(),
            kept,
        }
    }

    fn hash(&self, id: &MediaId) -> u64 {
        use std::hash::BuildHasher as _;
        self.hashes.hash_one(id.key())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Reads> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many of `ids` were read within [`RECENT_FOR`] of `now`.
    fn count(&self, ids: &[MediaId], now: Instant) -> usize {
        let held = self.lock();
        ids.iter()
            .filter(|id| {
                held.0
                    .get(&self.hash(id))
                    .is_some_and(|at| now.saturating_duration_since(*at) < RECENT_FOR)
            })
            .count()
    }

    /// `ids` were read at `now`. The expired go, and the oldest past
    /// what is kept.
    fn note<'a>(&self, ids: impl IntoIterator<Item = &'a MediaId>, now: Instant) {
        let hashed: Vec<u64> = ids.into_iter().map(|id| self.hash(id)).collect();
        let mut held = self.lock();
        let (newest, order) = &mut *held;
        for hash in hashed {
            newest.insert(hash, now);
            order.push_back((hash, now));
        }
        while let Some(&(hash, at)) = order.front() {
            if order.len() <= self.kept && now.saturating_duration_since(at) < RECENT_FOR {
                break;
            }
            order.pop_front();
            if newest.get(&hash) == Some(&at) {
                newest.remove(&hash);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().0.len()
    }
}

impl Sorting {
    /// The sections known. A lock poisoned by a panic elsewhere still
    /// holds a whole map: each entry is inserted at once.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, KnownSection>> {
        self.sections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The values kept, as [`Self::lock`] is.
    fn values(&self) -> std::sync::MutexGuard<'_, HashMap<ValuesKey, KeptValues>> {
        self.values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The values kept for `key`, unless past their time or their
    /// section changed in Plex since they were asked for.
    fn kept_values(&self, key: &ValuesKey, source: &Source) -> Option<Arc<ItemFilterValues>> {
        let tags = source.with_server(source.section(&key.0));
        self.values()
            .get(key)
            .filter(|kept| kept.usable(&source.changes, &tags, VALUES_KEPT_FOR))
            .map(|kept| kept.value.clone())
    }

    fn keep_values(&self, key: ValuesKey, values: Arc<ItemFilterValues>, stamp: Stamp) {
        self.keep_values_at(key, values, Instant::now(), stamp);
    }

    /// Keep `values` as if asked for `at`: a test's way to old ones.
    fn keep_values_at(
        &self,
        key: ValuesKey,
        values: Arc<ItemFilterValues>,
        at: Instant,
        stamp: Stamp,
    ) {
        let mut kept = self.values();
        kept.retain(|_, kept| kept.at.elapsed() < VALUES_KEPT_FOR);
        if kept.len() >= VALUES_KEPT
            && let Some(oldest) = kept
                .iter()
                .min_by_key(|(_, kept)| kept.at)
                .map(|(k, _)| k.clone())
        {
            kept.remove(&oldest);
        }
        kept.insert(key, Stamped::new(at, stamp, values));
    }
}

impl std::fmt::Debug for Sorting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sorting")
            .field("sections", &self.lock().len())
            .finish()
    }
}

/// One section's sort fields and filter fields, by Plex's names.
#[derive(Debug, Default)]
struct Section {
    sorts: HashSet<String>,
    filters: HashSet<String>,
}

/// The Plex field a key sorts by in a section that lists `sorts`; `None`
/// when the section cannot be sorted by it. A show is added when its
/// latest episode is: Plex sorts shows by that, not by the show's own.
fn sort_field(key: SortKey, sorts: &HashSet<String>) -> Option<&'static str> {
    let wanted: &[&'static str] = match key {
        SortKey::Title => &["titleSort"],
        SortKey::Released => &["originallyAvailableAt"],
        SortKey::Added => &["addedAt", "episode.addedAt"],
        SortKey::Rating => &["rating"],
        SortKey::AudienceRating => &["audienceRating"],
        SortKey::Duration => &["duration"],
        SortKey::LastPlayed | SortKey::Size | SortKey::Unknown => &[],
    };
    wanted.iter().copied().find(|f| sorts.contains(*f))
}

/// The filter that keeps only the items that have a value for `field`,
/// for the ones Plex lists first when ascending.
fn has_value(field: &str) -> Option<Fixed> {
    match field {
        "originallyAvailableAt" => Some(("originallyAvailableAt>>", EARLIEST)),
        "rating" => Some(("rating>>", "-1")),
        "audienceRating" => Some(("audienceRating>>", "-1")),
        "duration" => Some(("duration>>", "-1")),
        _ => None,
    }
}

/// What the server applies itself, for a library of `kind`: the user's
/// watch state, which only movies and shows have.
fn watched(kind: LibraryKind) -> bool {
    matches!(kind, LibraryKind::Movies | LibraryKind::Shows)
}

impl Section {
    fn browsing(&self, kind: LibraryKind) -> Browsing {
        let sorts = SortKey::ALL
            .iter()
            .copied()
            .filter(|&key| match key {
                SortKey::LastPlayed => watched(kind),
                key => sort_field(key, &self.sorts).is_some(),
            })
            .collect();
        let has = |field: &str| self.filters.contains(field);
        let mut filters = Vec::new();
        if watched(kind) {
            filters.push(FilterPart::Watched);
        }
        for (part, field) in [
            (FilterPart::Genres, "genre"),
            (FilterPart::Years, "year"),
            (FilterPart::ContentRatings, "contentRating"),
            (FilterPart::Resolutions, "resolution"),
        ] {
            if has(field) {
                filters.push(part);
            }
        }
        let mut dynamic_ranges = Vec::new();
        if has("hdr") {
            dynamic_ranges.extend([DynamicRange::Sdr, DynamicRange::Hdr]);
        }
        if has("dovi") {
            dynamic_ranges.push(DynamicRange::DolbyVision);
        }
        if !dynamic_ranges.is_empty() {
            filters.push(FilterPart::DynamicRanges);
        }
        Browsing {
            sorts,
            filters,
            dynamic_ranges,
            watch: WatchParts::ByServer,
        }
    }
}

/// What `m` says of itself to sort and filter by: a listing's item, or one
/// asked for by key, which alone has its streams, so its dynamic range,
/// and every genre (a listing has the first few).
pub(crate) fn facts(m: &Metadata) -> Facts {
    let media = m.media.first();
    let part = media.and_then(|media| media.parts.first());
    let video = part.and_then(|p| p.streams.iter().find(|s| s.stream_type == Some(1)));
    Facts {
        sort_title: m.title_sort.clone().filter(|t| !t.is_empty()),
        released: m.originally_available_at.map(|d| d.to_string()),
        added_at: m.added_at,
        rating_tenths: m.rating.and_then(Facts::tenths),
        audience_rating_tenths: m.audience_rating.and_then(Facts::tenths),
        rating_source: m.rating_image.as_deref().and_then(RatingSource::from_image),
        audience_rating_source: m
            .audience_rating_image
            .as_deref()
            .and_then(RatingSource::from_image),
        size: part.and_then(|p| p.size),
        // Plex's own class first: what this server's filter goes by.
        resolution: media.and_then(|media| {
            media
                .video_resolution
                .as_deref()
                .and_then(Resolution::of_plex)
                .or_else(|| Resolution::of(media.width, media.height))
        }),
        dynamic_range: video.map(|v| {
            if v.dovi_present == Some(true) {
                DynamicRange::DolbyVision
            } else if matches!(v.color_trc.as_deref(), Some("smpte2084" | "arib-std-b67")) {
                DynamicRange::Hdr
            } else {
                DynamicRange::Sdr
            }
        }),
        genres: m.genres.iter().map(|g| g.tag.clone()).collect(),
        updated_at: m.updated_at,
        leaves: m.leaf_count,
    }
}

/// A filter's parameters, or that it keeps nothing: a genre or a rating
/// the section does not have.
enum Params {
    Some(Vec<(String, String)>),
    Nothing,
}

/// The dynamic ranges in `asked` as Plex filters, given whether the
/// section filters by Dolby Vision. SDR is neither HDR nor Dolby Vision;
/// HDR is either.
fn ranges(asked: &[DynamicRange], dovi: bool) -> Vec<(String, String)> {
    let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    let sdr = asked.contains(&DynamicRange::Sdr);
    let hdr = asked.contains(&DynamicRange::Hdr);
    let dv = asked.contains(&DynamicRange::DolbyVision);
    let hdr_or_dv = || {
        if dovi {
            vec![
                pair("push", "1"),
                pair("hdr", "1"),
                pair("or", "1"),
                pair("dovi", "1"),
                pair("pop", "1"),
            ]
        } else {
            vec![pair("hdr", "1")]
        }
    };
    match (sdr, hdr, dv) {
        // Every item, as far as its range goes.
        (true, true, _) => Vec::new(),
        (false, false, false) => Vec::new(),
        (true, false, false) if dovi => vec![pair("hdr", "0"), pair("dovi", "0")],
        (true, false, false) => vec![pair("hdr", "0")],
        // SDR or Dolby Vision: not HDR10 without Dolby Vision.
        (true, false, true) => vec![
            pair("push", "1"),
            pair("hdr", "0"),
            pair("or", "1"),
            pair("dovi", "1"),
            pair("pop", "1"),
        ],
        (false, true, _) => hdr_or_dv(),
        (false, false, true) => vec![pair("dovi", "1")],
    }
}

/// Plex's `videoResolution` values of `class`, of those the section has
/// (`present`): SD is every one below 720.
fn resolution_values(class: Resolution, present: &[String]) -> Vec<String> {
    present
        .iter()
        .filter(|v| Resolution::of_plex(v) == Some(class))
        .cloned()
        .collect()
}

/// A directory entry's key as a filter value: Plex hands them out
/// percent-encoded (`16%2B`).
fn decoded(key: &str) -> String {
    url::form_urlencoded::parse(key.as_bytes())
        .next()
        .map(|(k, _)| k.into_owned())
        .unwrap_or_default()
}

impl PlexCatalog {
    /// The section `library` names, if served.
    fn browsed_section(&self, library: &LibraryId) -> Result<String, CatalogError> {
        let key = plex_key(library.namespace(), library.key(), library)?;
        if !self.serves(Some(&SectionKey(key.to_owned()))) {
            return Err(CatalogError::NotServed(library.to_string()));
        }
        Ok(key.to_owned())
    }

    /// One of a section's directories (`genre`, `year`, `sorts`): its
    /// entries.
    #[tracing::instrument(target = "spoolframe_perf", name = "plex.directory", skip(self, key))]
    async fn directory(&self, key: &str, which: &str) -> Result<Vec<Directory>, CatalogError> {
        let call = Call::get(format!("/library/sections/{key}/{which}"))
            .about(format!("library section {key}"));
        Ok(self.fetch(&call).await?.directories)
    }

    /// What section `key` sorts and filters by, as the PMS lists it.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "plex.section_sorting",
        skip_all,
        fields(cache = tracing::field::Empty)
    )]
    async fn section_sorting(&self, key: &str) -> Result<Arc<Section>, CatalogError> {
        if let Some((at, stamp, known)) = self.sorting.lock().get(key)
            && at.elapsed() < KNOWN_FOR
            && self.source.whole_fresh(*stamp)
        {
            tracing::Span::current().record("cache", "hit");
            return Ok(known.clone());
        }
        tracing::Span::current().record("cache", "miss");
        let stamp = self.source.changes.stamp();
        let (sorts, filters) = futures_util::future::try_join(
            self.directory(key, "sorts"),
            self.directory(key, "filters"),
        )
        .await?;
        let section = Arc::new(Section {
            sorts: sorts.into_iter().map(|d| d.key).collect(),
            filters: filters.into_iter().filter_map(|d| d.filter).collect(),
        });
        self.sorting
            .lock()
            .insert(key.to_owned(), (Instant::now(), stamp, section.clone()));
        Ok(section)
    }

    pub(crate) async fn browsing_of(&self, library: &Library) -> Result<Browsing, CatalogError> {
        let key = self.browsed_section(&library.id)?;
        Ok(self.section_sorting(&key).await?.browsing(library.kind))
    }

    /// `names`, matched to the section's `which` directory by title, case
    /// aside, as the values Plex filters `which` by.
    async fn matched(
        &self,
        key: &str,
        which: &str,
        names: &[String],
    ) -> Result<Vec<String>, CatalogError> {
        let entries = self.directory(key, which).await?;
        Ok(entries
            .into_iter()
            .filter(|d| names.iter().any(|n| n.eq_ignore_ascii_case(d.title.trim())))
            .map(|d| decoded(&d.key))
            .collect())
    }

    /// `query`'s filter as Plex's parameters, checked against what the
    /// section lists.
    async fn params(
        &self,
        key: &str,
        section: &Section,
        query: &ItemQuery,
    ) -> Result<Params, CatalogError> {
        let filter = &query.filter;
        let has = |field: &str| section.filters.contains(field);
        let refuse = |what: &str| {
            Err(CatalogError::CannotBrowse(format!(
                "this library cannot be filtered by {what}"
            )))
        };
        if !filter.watched.is_empty() {
            return refuse("watch state here");
        }
        let mut params = Vec::new();
        for (names, field, part) in [
            (&filter.genres, "genre", "genres"),
            (&filter.content_ratings, "contentRating", "content ratings"),
        ] {
            if names.is_empty() {
                continue;
            }
            if !has(field) {
                return refuse(part);
            }
            let values = self.matched(key, field, names).await?;
            if values.is_empty() {
                return Ok(Params::Nothing);
            }
            params.push((field.to_owned(), values.join(",")));
        }
        if filter.year_from.is_some() || filter.year_to.is_some() {
            if !has("year") {
                return refuse("years");
            }
            if let Some(from) = filter.year_from.filter(|&f| f > 0) {
                params.push(("year>>".into(), (u32::from(from) - 1).to_string()));
            }
            if let Some(to) = filter.year_to.filter(|&t| t < u16::MAX) {
                params.push(("year<<".into(), (u32::from(to) + 1).to_string()));
            }
        }
        if !filter.resolutions.is_empty() {
            if !has("resolution") {
                return refuse("resolution");
            }
            let present: Vec<String> = self
                .directory(key, "resolution")
                .await?
                .into_iter()
                .map(|d| decoded(&d.key))
                .collect();
            let values: Vec<String> = filter
                .resolutions
                .iter()
                .flat_map(|&class| resolution_values(class, &present))
                .collect();
            if values.is_empty() {
                return Ok(Params::Nothing);
            }
            params.push(("resolution".into(), values.join(",")));
        }
        if !filter.dynamic_ranges.is_empty() {
            let dv = filter.dynamic_ranges.contains(&DynamicRange::DolbyVision);
            let sdr_or_hdr = filter
                .dynamic_ranges
                .iter()
                .any(|r| matches!(r, DynamicRange::Sdr | DynamicRange::Hdr));
            if (dv && !has("dovi")) || (sdr_or_hdr && !has("hdr")) {
                return refuse("this range");
            }
            params.extend(ranges(&filter.dynamic_ranges, has("dovi")));
        }
        Ok(Params::Some(params))
    }

    /// The sort parameter for `query`, and the filter that keeps the
    /// items with a value for it when Plex would list those without one
    /// first.
    fn sort_param(
        section: &Section,
        query: &ItemQuery,
    ) -> Result<(String, Option<Fixed>), CatalogError> {
        let field = sort_field(query.sort.key, &section.sorts).ok_or_else(|| {
            CatalogError::CannotBrowse(format!(
                "this library cannot be sorted by {}",
                query.sort.key.as_str()
            ))
        })?;
        let direction = if query.sort.descending { ":desc" } else { "" };
        let sort = if field == "titleSort" {
            format!("{field}{direction}")
        } else {
            // Ties by sort title, A to Z both ways.
            format!("{field}{direction},titleSort")
        };
        let valued = if query.sort.descending {
            None
        } else {
            has_value(field)
        };
        Ok((sort, valued))
    }

    /// One request of section `key`'s listing with `params`, from `start`,
    /// at most `size` items: its items as Plex sent them, and how many the
    /// listing has.
    ///
    /// Every listing and count asked of Plex comes through here: a span
    /// each (a count is a listing of `size` 0).
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "plex.listing",
        skip(self, library, key, params),
        fields(returned = tracing::field::Empty, total = tracing::field::Empty)
    )]
    async fn sorted_listing(
        &self,
        library: &LibraryId,
        key: &str,
        params: &[(String, String)],
        start: u32,
        size: u32,
        slim: bool,
    ) -> Result<(Call<'static>, Vec<Metadata>, u32), CatalogError> {
        // What errors name: the path, never the parameters.
        let named = Call::get(format!("/library/sections/{key}/all")).about(library);
        let mut call = Call::get(named.path.clone()).about(library);
        call.query = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if slim {
            call.query.push(("excludeElements", WALK_EXCLUDE_ELEMENTS));
            call.query.push(("excludeFields", WALK_EXCLUDE_FIELDS));
        } else {
            call = call.with_guids();
        }
        call.headers = vec![
            ("X-Plex-Container-Start", start.to_string()),
            ("X-Plex-Container-Size", size.to_string()),
        ];
        let container = self.fetch(&call).await?;
        let total = container
            .total_size
            .ok_or_else(|| self.backend(&named, None, "listing has no totalSize".into()))?;
        let span = tracing::Span::current();
        span.record("returned", container.metadata.len());
        span.record("total", total);
        Ok((named, container.metadata, total))
    }

    /// How many items of section `key` pass `params`.
    async fn count(
        &self,
        library: &LibraryId,
        key: &str,
        params: &[(String, String)],
    ) -> Result<u32, CatalogError> {
        Ok(self
            .sorted_listing(library, key, params, 0, 0, false)
            .await?
            .2)
    }

    /// The parameters of `query` for section `key`, the sort's first, and
    /// the filter that keeps those with a value; `None` when it keeps
    /// nothing.
    async fn asked(
        &self,
        key: &str,
        query: &ItemQuery,
    ) -> Result<Option<(Vec<Param>, Option<Param>)>, CatalogError> {
        let section = self.section_sorting(key).await?;
        let (sort, valued) = Self::sort_param(&section, query)?;
        let Params::Some(filters) = self.params(key, &section, query).await? else {
            return Ok(None);
        };
        let mut params = vec![("sort".to_owned(), sort)];
        params.extend(filters);
        Ok(Some((
            params,
            valued.map(|(k, v)| (k.to_owned(), v.to_owned())),
        )))
    }

    #[tracing::instrument(target = "spoolframe_perf", name = "plex.query", skip_all)]
    pub(crate) async fn query(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        let key = self.browsed_section(library)?;
        let began = self.listing_began();
        let Some((params, valued)) = self.asked(&key, query).await? else {
            return Ok(ItemPage {
                items: Vec::new(),
                total: 0,
                left_out: Vec::new(),
            });
        };
        let Some(valued) = valued else {
            let (call, metadata, total) = self
                .sorted_listing(library, &key, &params, page.offset, page.limit, false)
                .await?;
            return Ok(ItemPage {
                items: self.items_listed(&call, &key, &metadata, began)?,
                total,
                left_out: Vec::new(),
            });
        };
        // Those with a value, in order, then those without: the first
        // `total - with` of the plain listing.
        let mut with_value = params.clone();
        with_value.push(valued);
        let (total, with) = futures_util::future::try_join(
            self.count(library, &key, &params),
            self.count(library, &key, &with_value),
        )
        .await?;
        // The page is [offset, end) of: those with a value, [0, with), then
        // those without, [with, total), which the plain listing has at
        // [0, total - with).
        let with = with.min(total);
        let end = page.offset.saturating_add(page.limit).min(total);
        let mut items = Vec::new();
        if page.offset < end.min(with) {
            let size = end.min(with) - page.offset;
            let (call, metadata, _) = self
                .sorted_listing(library, &key, &with_value, page.offset, size, false)
                .await?;
            items.extend(self.items_listed(&call, &key, &metadata, began)?);
        }
        let from = page.offset.max(with);
        if from < end {
            let (call, metadata, _) = self
                .sorted_listing(library, &key, &params, from - with, end - from, false)
                .await?;
            items.extend(self.items_listed(&call, &key, &metadata, began)?);
        }
        Ok(ItemPage::whole(items, total))
    }

    /// Every item `query` keeps, in its order, as ids: read
    /// [`WALK_PAGE`] at a time, each item without the parts the walk does
    /// not read.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "plex.walk",
        skip_all,
        fields(pages = tracing::field::Empty, entries = tracing::field::Empty)
    )]
    pub(crate) async fn walk(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<Vec<Listed>, CatalogError> {
        let key = self.browsed_section(library)?;
        let Some((params, valued)) = self.asked(&key, query).await? else {
            return Ok(Vec::new());
        };
        let mut walked: Vec<Listed> = Vec::new();
        let mut pages = 0_u32;
        loop {
            pages += 1;
            let start = u32::try_from(walked.len()).unwrap_or(u32::MAX);
            let (call, metadata, total) = self
                .sorted_listing(library, &key, &params, start, WALK_PAGE, true)
                .await?;
            let got = metadata.len();
            for m in &metadata {
                let Some(kind) = convert::media_kind(&m.kind) else {
                    continue;
                };
                let id =
                    convert::media_id(kind, &m.rating_key).map_err(|e| self.converted(&call, e))?;
                walked.push(Listed {
                    id,
                    leaves: m.leaf_count,
                    sort: walk_sort(m, query.sort.key),
                });
            }
            if got == 0 || start as usize + got >= total as usize {
                break;
            }
        }
        if let Some(valued) = valued {
            // Plex listed those without a value first: they go last.
            let mut with_value = params.clone();
            with_value.push(valued);
            let with = self.count(library, &key, &with_value).await? as usize;
            let without = walked.len().saturating_sub(with);
            walked.rotate_left(without);
        }
        let span = tracing::Span::current();
        span.record("pages", pages);
        span.record("entries", walked.len());
        Ok(walked)
    }

    /// What Plex has of `ids`, [`BY_ID`] a request and [`BY_ID_AT_ONCE`]
    /// requests at once, in the order of `ids`' chunks: each request's
    /// call and answer. A request Plex has none of (404) is left out; any
    /// other failure fails them all, and the requests still in flight are
    /// dropped. Also how many requests there were.
    ///
    /// One after another, a 269-item page waited 894 ms of its 995 on
    /// three of these (trace 6ccf9b181fd4d593b97e61a145c3d908).
    pub(crate) async fn metadata_batches(
        &self,
        ids: &[MediaId],
    ) -> Result<(Vec<(Call<'static>, MediaContainer)>, usize), CatalogError> {
        let calls: Vec<Call<'static>> = ids
            .chunks(BY_ID)
            .filter_map(|chunk| {
                let keys: Vec<&str> = chunk
                    .iter()
                    .filter_map(|id| plex_key(id.namespace(), id.key(), id).ok())
                    .collect();
                (!keys.is_empty()).then(|| {
                    Call::get(format!("/library/metadata/{}", keys.join(",")))
                        .with_guids()
                        .named(Called::ItemsById)
                })
            })
            .collect();
        let requests = calls.len();
        // The futures made first, outside the stream: a closure making
        // them inside it is not `Send` enough for `async_trait`.
        let asking: Vec<_> = calls.into_iter().map(|call| self.batch(call)).collect();
        let answered: Vec<Option<(Call<'static>, MediaContainer)>> = stream::iter(asking)
            // In order, so merging them keeps one order however they end.
            .buffered(BY_ID_AT_ONCE)
            .try_collect()
            .await?;
        Ok((answered.into_iter().flatten().collect(), requests))
    }

    /// One request of [`Self::metadata_batches`]; `None` when Plex has
    /// none of it.
    async fn batch(
        &self,
        call: Call<'static>,
    ) -> Result<Option<(Call<'static>, MediaContainer)>, CatalogError> {
        match self.fetch(&call).await {
            Ok(container) => Ok(Some((call, container))),
            Err(CatalogError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The items `ids` name, in that order; one gone, or in a section not
    /// served, is left out. Those read in the last [`kept::KEPT_FOR`] come
    /// from [`crate::KeptItems`]; the rest are read
    /// ([`Self::metadata_batches`]) and kept.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "plex.by_id",
        skip_all,
        fields(
            wanted = ids.len(),
            recent = tracing::field::Empty,
            cached = tracing::field::Empty,
            flight = tracing::field::Empty,
            requests = tracing::field::Empty,
            found = tracing::field::Empty,
        )
    )]
    pub(crate) async fn by_id(&self, ids: &[MediaId]) -> Result<Vec<Item>, CatalogError> {
        // How many were read a minute ago: what keeping read items would
        // have saved (sum(recent) / sum(wanted)). Hashing a page's ids
        // under the lock is skipped when no one records it.
        let span = tracing::Span::current();
        if !span.is_disabled() {
            span.record("recent", self.sorting.recent.count(ids, Instant::now()));
        }
        let now = self.items.now();
        let mut found: HashMap<MediaId, Item> = HashMap::with_capacity(ids.len());
        let mut missed: Vec<MediaId> = Vec::new();
        let mut cached = 0_usize;
        for id in ids {
            match self.items.get(id, now) {
                Some((section, item)) => {
                    cached += 1;
                    // Kept for every view: this one may not serve it.
                    if self.serves(section.as_ref()) {
                        found.insert(id.clone(), item);
                    }
                }
                None => missed.push(id.clone()),
            }
        }
        span.record("cached", cached);
        let mut requests = 0;
        if !missed.is_empty() {
            let (filled, role) = self.read_missed(missed).await?;
            span.record("flight", role.as_str());
            let (read, asked) = &*filled;
            if role != Role::Joined {
                requests = *asked;
            }
            for (section, item) in read {
                if !self.serves(section.as_ref()) {
                    continue;
                }
                let item = item.as_ref().map_err(CatalogError::copied)?;
                found.insert(item.id().clone(), item.clone());
            }
        }
        let items: Vec<Item> = ids.iter().filter_map(|id| found.remove(id)).collect();
        self.sorting
            .recent
            .note(items.iter().map(Item::id), Instant::now());
        span.record("requests", requests);
        span.record("found", items.len());
        Ok(items)
    }

    /// Every item of `missed` Plex has, served by this view or not, each
    /// kept as it is read: one read for every caller that misses the same
    /// ids together, whichever view each is. Each caller checks what its
    /// own view serves.
    async fn read_missed(
        &self,
        missed: Vec<MediaId>,
    ) -> Result<(Arc<kept::Filled>, Role), CatalogError> {
        // Asked in the order wanted, so the batches are as they were
        // without the cache; the same ids in another order are one read.
        let mut key: Vec<String> = missed.iter().map(ToString::to_string).collect();
        key.sort_unstable();
        key.dedup();
        let generation = self.items.generation();
        // A read under way is joined only if none of its items changed
        // since it began: its answer would be from before the change.
        let stamp = self.source.changes.stamp();
        let tags: Vec<Tag> = missed
            .iter()
            .map(|id| self.source.item(id.key()))
            .chain([Tag::server(&self.source.server)])
            .collect();
        // The fill owns what it reads with: it runs while any caller
        // waits, the first one gone or not.
        let reader = self.trying_paths(self.paths.clone());
        let fill = async move {
            let began = reader.items.began();
            let (answered, requests) = reader.metadata_batches(&missed).await?;
            let mut read = Vec::new();
            for (call, container) in answered {
                let listed = container.library_section_id.clone();
                for m in &container.metadata {
                    let section = m.library_section_id.as_ref().or(listed.as_ref()).cloned();
                    let item = convert::item(m).map_err(|e| reader.converted(&call, e));
                    if let Ok(item) = &item {
                        reader.items.keep(began, section.clone(), item);
                    }
                    read.push((section, item));
                }
            }
            Ok(Arc::new((read, requests)))
        };
        let joins = self.source.changes.joins(&tags);
        let (answer, role) = self
            .items
            .filling
            .run_from(key, generation, stamp, joins, fill)
            .await;
        Ok((answer.map_err(CatalogError::from_shared)?, role))
    }

    /// `metadata`, a full listing of section `key`, converted, each item
    /// kept ([`crate::KeptItems`]) unless the catalog was replaced since
    /// the listing `began`: a page read by its sort is then read by id
    /// without asking Plex.
    pub(crate) fn items_listed(
        &self,
        call: &Call<'_>,
        key: &str,
        metadata: &[Metadata],
        began: kept::Began,
    ) -> Result<Vec<Item>, CatalogError> {
        let items = self.items_of(call, metadata)?;
        for (m, item) in metadata.iter().zip(&items) {
            let section = m
                .library_section_id
                .clone()
                .unwrap_or_else(|| SectionKey(key.to_owned()));
            self.items.keep(began, Some(section), item);
        }
        Ok(items)
    }

    /// When a listing began, for [`Self::items_listed`].
    pub(crate) fn listing_began(&self) -> kept::Began {
        self.items.began()
    }

    /// What `library`'s items have to filter by: genres, years and
    /// content ratings as the PMS lists them (it does not count them),
    /// and resolutions and ranges counted, a request each.
    ///
    /// Kept [`VALUES_KEPT_FOR`] by section, and asked for once by the
    /// callers that miss together ([`Flights`]): every screen that filters
    /// asks for them. An error is never kept.
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "plex.values",
        skip_all,
        fields(cache = tracing::field::Empty, flight = tracing::field::Empty)
    )]
    pub(crate) async fn values(&self, library: &Library) -> Result<ItemFilterValues, CatalogError> {
        let key = self.browsed_section(&library.id)?;
        let kept_by = (key.clone(), library.kind);
        let span = tracing::Span::current();
        if let Some(values) = self.sorting.kept_values(&kept_by, &self.source) {
            span.record("cache", "hit");
            return Ok((*values).clone());
        }
        span.record("cache", "miss");
        // The fill is shared by callers that may each stop waiting, so it
        // owns what it reads with. A section's values are its own,
        // whichever view asks: the view's sections were checked above.
        let plex = self.unrestricted();
        let sorting = self.sorting.clone();
        let (id, kind, keep_as) = (library.id.clone(), library.kind, kept_by.clone());
        let stamp = self.source.changes.stamp();
        let tags = self.source.with_server(self.source.section(&key));
        let fill = async move {
            let values = Arc::new(plex.asked_values(&key, &id, kind).await?);
            sorting.keep_values(keep_as, values.clone(), stamp);
            Ok(values)
        };
        let fill = tracing::Instrument::in_current_span(fill);
        let joins = self.source.changes.joins(&tags);
        let (answer, role) = self
            .sorting
            .filling
            .run_from(kept_by, 0, stamp, joins, fill)
            .await;
        span.record("flight", role.as_str());
        answer
            .map(|values| (*values).clone())
            .map_err(CatalogError::from_shared)
    }

    /// [`Self::values`] as Plex says them now. The section's sorts and
    /// filters first; then its directories and its counts at once, at
    /// most [`FACETS_AT_ONCE`] of this PMS's in flight, a resolution's
    /// counts once its directory says which it has.
    async fn asked_values(
        &self,
        key: &str,
        library: &LibraryId,
        kind: LibraryKind,
    ) -> Result<ItemFilterValues, CatalogError> {
        let browsing = self.section_sorting(key).await?.browsing(kind);
        let mut values = browsing.values();
        let offers = |part| browsing.filters.contains(&part);
        let titles = |entries: Vec<Directory>| -> Vec<Counted<String>> {
            let mut titles: Vec<String> = entries.into_iter().map(|d| d.title).collect();
            titles.sort_by_key(|t| t.to_lowercase());
            titles.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            titles
                .into_iter()
                .map(|value| Counted { value, count: None })
                .collect()
        };
        // The titles of the section's `which` directory, if it offers `part`.
        let listed = |part: FilterPart, which: &'static str| async move {
            if !offers(part) {
                return Ok::<_, CatalogError>(None);
            }
            Ok(Some(titles(self.facet_directory(key, which).await?)))
        };
        let genres = listed(FilterPart::Genres, "genre");
        let content_ratings = listed(FilterPart::ContentRatings, "contentRating");
        let years = async {
            if !offers(FilterPart::Years) {
                return Ok(None);
            }
            let mut years: Vec<u16> = self
                .facet_directory(key, "year")
                .await?
                .iter()
                .filter_map(|d| decoded(&d.key).parse().ok())
                .collect();
            years.sort_unstable_by(|a, b| b.cmp(a));
            years.dedup();
            Ok(Some(
                years
                    .into_iter()
                    .map(|value| Counted { value, count: None })
                    .collect(),
            ))
        };
        let resolutions = async {
            if !offers(FilterPart::Resolutions) {
                return Ok(Vec::new());
            }
            let present: Vec<String> = self
                .facet_directory(key, "resolution")
                .await?
                .into_iter()
                .map(|d| decoded(&d.key))
                .collect();
            let classes: Vec<(Resolution, Vec<Param>)> = [
                Resolution::Uhd,
                Resolution::FullHd,
                Resolution::Hd,
                Resolution::Sd,
            ]
            .into_iter()
            .filter_map(|class| {
                let plex = resolution_values(class, &present);
                (!plex.is_empty()).then(|| (class, vec![("resolution".into(), plex.join(","))]))
            })
            .collect();
            let counting: Vec<_> = classes
                .iter()
                .map(|(_, params)| self.facet_count(library, key, params))
                .collect();
            let counts = futures_util::future::try_join_all(counting).await?;
            Ok(classes
                .iter()
                .zip(counts)
                .filter(|(_, count)| *count > 0)
                .map(|((class, _), count)| Counted {
                    value: *class,
                    count: Some(count),
                })
                .collect())
        };
        let dovi = browsing.dynamic_ranges.contains(&DynamicRange::DolbyVision);
        let range_params: Vec<Vec<Param>> = browsing
            .dynamic_ranges
            .iter()
            .map(|range| ranges(&[*range], dovi))
            .collect();
        let range_counts = futures_util::future::try_join_all(
            range_params
                .iter()
                .map(|params| self.facet_count(library, key, params))
                .collect::<Vec<_>>(),
        );
        let (genres, content_ratings, years, resolutions, range_counts) =
            futures_util::future::try_join5(
                genres,
                content_ratings,
                years,
                resolutions,
                range_counts,
            )
            .await?;
        if let Some(genres) = genres {
            values.genres = genres;
        }
        if let Some(content_ratings) = content_ratings {
            values.content_ratings = content_ratings;
        }
        if let Some(years) = years {
            values.years = years;
        }
        values.resolutions = resolutions;
        values.dynamic_ranges = browsing
            .dynamic_ranges
            .iter()
            .zip(range_counts)
            .map(|(range, count)| Counted {
                value: *range,
                count: Some(count),
            })
            .collect();
        Ok(values)
    }

    /// One of the section's directories for its filter values, under the
    /// PMS's [`FACETS_AT_ONCE`]: the permit is held for this request only.
    async fn facet_directory(
        &self,
        key: &str,
        which: &str,
    ) -> Result<Vec<Directory>, CatalogError> {
        let _permit = self.facets.acquire().await.expect("never closed");
        self.directory(key, which).await
    }

    /// One count for the section's filter values, as
    /// [`Self::facet_directory`].
    async fn facet_count(
        &self,
        library: &LibraryId,
        key: &str,
        params: &[Param],
    ) -> Result<u32, CatalogError> {
        let _permit = self.facets.acquire().await.expect("never closed");
        self.count(library, key, params).await
    }
}

/// What a walked item was sorted by, as [`spoolframe_catalog::sort_value`]
/// reads an item: from the slim listing's fields, so a walk of several
/// sections merges (P9-12). The size is not in a slim listing: `None`.
fn walk_sort(m: &Metadata, key: SortKey) -> Option<SortValue> {
    let number = |n: Option<i64>| n.map(SortValue::Number);
    let tenths = |r: Option<f64>| r.and_then(spoolframe_catalog::Facts::tenths).map(i64::from);
    match key {
        SortKey::Title => Some(SortValue::Text(
            spoolframe_types::browse::sort_title(m.title_sort.as_deref().unwrap_or(&m.title))
                .to_lowercase(),
        )),
        SortKey::Released => number(
            m.originally_available_at
                .map(|d| {
                    i64::from(d.year()) * 10_000 + i64::from(d.month()) * 100 + i64::from(d.day())
                })
                .or_else(|| m.year.map(|y| i64::from(y) * 10_000)),
        ),
        SortKey::Added => number(m.added_at),
        SortKey::Rating => number(tenths(m.rating)),
        SortKey::AudienceRating => number(tenths(m.audience_rating)),
        SortKey::Duration => number(m.duration.map(|d| i64::try_from(d).unwrap_or(i64::MAX))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// A film's record as the PMS sends it, with one video stream.
    fn film(video: serde_json::Value, media: serde_json::Value) -> Metadata {
        let mut media = media;
        media["Part"] = serde_json::json!([{"id": 1, "size": 1234, "Stream": [video]}]);
        serde_json::from_value(serde_json::json!({
            "ratingKey": "1",
            "type": "movie",
            "title": "Alien",
            "titleSort": "Alien (1979)",
            "originallyAvailableAt": "1979-05-25",
            "addedAt": 1_700_000_000,
            "updatedAt": 1_700_000_100,
            "rating": 9.8,
            "audienceRating": 9.4,
            "Genre": [{"tag": "Horror"}, {"tag": "Science Fiction"}],
            "Media": [media],
        }))
        .unwrap()
    }

    #[test]
    fn a_film_s_facts_are_its_record_s() {
        let facts = super::facts(&film(
            serde_json::json!({"streamType": 1, "colorTrc": "bt709"}),
            serde_json::json!({"videoResolution": "1080"}),
        ));
        assert_eq!(
            facts,
            Facts {
                sort_title: Some("Alien (1979)".into()),
                released: Some("1979-05-25".into()),
                added_at: Some(1_700_000_000),
                rating_tenths: Some(98),
                audience_rating_tenths: Some(94),
                rating_source: None,
                audience_rating_source: None,
                size: Some(1234),
                resolution: Some(Resolution::FullHd),
                dynamic_range: Some(DynamicRange::Sdr),
                genres: vec!["Horror".into(), "Science Fiction".into()],
                updated_at: Some(1_700_000_100),
                leaves: None,
            }
        );
    }

    /// Dolby Vision by its flag, over the transfer that says HDR; HDR10
    /// and HLG by their transfers; the class by the size where Plex has
    /// none.
    #[test]
    fn the_range_is_the_video_stream_s() {
        let range = |video: serde_json::Value| {
            super::facts(&film(video, serde_json::json!({}))).dynamic_range
        };
        assert_eq!(
            range(
                serde_json::json!({"streamType": 1, "DOVIPresent": true, "colorTrc": "smpte2084"})
            ),
            Some(DynamicRange::DolbyVision)
        );
        assert_eq!(
            range(serde_json::json!({"streamType": 1, "colorTrc": "smpte2084"})),
            Some(DynamicRange::Hdr)
        );
        assert_eq!(
            range(serde_json::json!({"streamType": 1, "colorTrc": "arib-std-b67"})),
            Some(DynamicRange::Hdr)
        );
        assert_eq!(range(serde_json::json!({"streamType": 2})), None);
        let sized = super::facts(&film(
            serde_json::json!({"streamType": 1}),
            serde_json::json!({"width": 3840, "height": 1600}),
        ));
        assert_eq!(sized.resolution, Some(Resolution::Uhd));
    }

    #[test]
    fn a_show_is_added_by_its_latest_episode_where_plex_sorts_so() {
        assert_eq!(
            sort_field(SortKey::Added, &set(&["titleSort", "episode.addedAt"])),
            Some("episode.addedAt")
        );
        assert_eq!(
            sort_field(SortKey::Added, &set(&["addedAt", "episode.addedAt"])),
            Some("addedAt")
        );
        assert_eq!(sort_field(SortKey::Size, &set(&["titleSort"])), None);
    }

    #[test]
    fn a_section_offers_what_its_pms_lists_and_the_watch_state_for_video() {
        let movies = Section {
            sorts: set(&["titleSort", "addedAt", "rating", "duration"]),
            filters: set(&["genre", "year", "hdr"]),
        };
        let browsing = movies.browsing(LibraryKind::Movies);
        assert_eq!(
            browsing.sorts,
            vec![
                SortKey::Title,
                SortKey::Added,
                SortKey::LastPlayed,
                SortKey::Rating,
                SortKey::Duration
            ]
        );
        assert_eq!(
            browsing.filters,
            vec![
                FilterPart::Watched,
                FilterPart::Genres,
                FilterPart::Years,
                FilterPart::DynamicRanges
            ]
        );
        assert_eq!(
            browsing.dynamic_ranges,
            vec![DynamicRange::Sdr, DynamicRange::Hdr]
        );
        let music = Section {
            sorts: set(&["titleSort", "addedAt"]),
            filters: set(&["genre"]),
        };
        let browsing = music.browsing(LibraryKind::Music);
        assert_eq!(browsing.sorts, vec![SortKey::Title, SortKey::Added]);
        assert_eq!(browsing.filters, vec![FilterPart::Genres]);
    }

    #[test]
    fn ranges_are_plex_filters_hdr_taking_in_dolby_vision() {
        let pairs = |r: &[DynamicRange], dovi| {
            ranges(r, dovi)
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&")
        };
        use DynamicRange::*;
        assert_eq!(pairs(&[Sdr], true), "hdr=0&dovi=0");
        assert_eq!(pairs(&[Sdr], false), "hdr=0");
        assert_eq!(pairs(&[Hdr], true), "push=1&hdr=1&or=1&dovi=1&pop=1");
        assert_eq!(pairs(&[Hdr], false), "hdr=1");
        assert_eq!(pairs(&[DolbyVision], true), "dovi=1");
        assert_eq!(
            pairs(&[Hdr, DolbyVision], true),
            "push=1&hdr=1&or=1&dovi=1&pop=1"
        );
        assert_eq!(
            pairs(&[Sdr, DolbyVision], true),
            "push=1&hdr=0&or=1&dovi=1&pop=1"
        );
        assert_eq!(pairs(&[Sdr, Hdr], true), "");
    }

    #[test]
    fn sd_is_every_resolution_below_720() {
        let present: Vec<String> = ["4k", "1080", "720", "576", "480", "sd"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            resolution_values(Resolution::Sd, &present),
            vec!["576", "480", "sd"]
        );
        assert_eq!(resolution_values(Resolution::Uhd, &present), vec!["4k"]);
    }

    fn movies(keys: std::ops::RangeInclusive<u32>) -> Vec<MediaId> {
        keys.map(|k| {
            MediaId::new(
                spoolframe_types::Namespace::Plex,
                spoolframe_types::MediaKind::Movie,
                k.to_string(),
            )
            .unwrap()
        })
        .collect()
    }

    #[test]
    fn items_read_again_within_a_minute_are_all_recent() {
        let recent = Recent::default();
        let ids = movies(1..=5);
        let now = Instant::now();
        assert_eq!(recent.count(&ids, now), 0);
        recent.note(&ids, now);
        assert_eq!(recent.count(&ids, now + Duration::from_secs(59)), 5);
        assert_eq!(recent.count(&movies(4..=8), now), 2);
    }

    #[test]
    fn items_read_over_a_minute_ago_are_not_recent() {
        let recent = Recent::default();
        let ids = movies(1..=5);
        let now = Instant::now();
        recent.note(&ids, now);
        let later = now + RECENT_FOR + Duration::from_secs(1);
        assert_eq!(recent.count(&ids, later), 0);
        // And are let go at the next read.
        recent.note(&movies(6..=6), later);
        assert_eq!(recent.len(), 1);
    }

    /// A section's filter values are kept five minutes: still answered
    /// two minutes on, gone past five.
    #[test]
    fn filter_values_are_kept_five_minutes() {
        let sorting = Sorting::default();
        let source = Source::default();
        let stamp = source.changes.stamp();
        let key = |section: &str| (section.to_owned(), LibraryKind::Movies);
        let values = Arc::new(ItemFilterValues::default());
        let two_minutes_ago = Instant::now() - Duration::from_secs(120);
        sorting.keep_values_at(key("1"), values.clone(), two_minutes_ago, stamp);
        assert!(sorting.kept_values(&key("1"), &source).is_some());
        let past_five = Instant::now() - VALUES_KEPT_FOR - Duration::from_secs(1);
        sorting.keep_values_at(key("2"), values, past_five, stamp);
        assert!(sorting.kept_values(&key("2"), &source).is_none());
    }

    /// RFC-007: a section that changed in Plex has its filter values
    /// asked for again; another section's stay.
    #[test]
    fn filter_values_of_a_changed_section_are_not_used() {
        let sorting = Sorting::default();
        let source = Source::default();
        let key = |section: &str| (section.to_owned(), LibraryKind::Movies);
        let values = Arc::new(ItemFilterValues::default());
        let stamp = source.changes.stamp();
        sorting.keep_values(key("1"), values.clone(), stamp);
        sorting.keep_values(key("2"), values, stamp);
        source.changes.touch([source.section("1")]);
        assert!(sorting.kept_values(&key("1"), &source).is_none());
        assert!(sorting.kept_values(&key("2"), &source).is_some());
    }

    #[test]
    fn no_more_than_so_many_are_kept_the_oldest_going_first() {
        let recent = Recent::keeping(3);
        let now = Instant::now();
        recent.note(&movies(1..=2), now);
        recent.note(&movies(3..=4), now + Duration::from_secs(1));
        assert_eq!(recent.len(), 3);
        assert_eq!(recent.count(&movies(1..=1), now), 0, "the oldest went");
        assert_eq!(recent.count(&movies(2..=4), now), 3);
        // A key read again is one entry, its newest read.
        recent.note(&movies(4..=4), now + Duration::from_secs(2));
        recent.note(&movies(4..=4), now + Duration::from_secs(3));
        assert!(recent.len() <= 3);
        assert_eq!(recent.count(&movies(4..=4), now), 1);
    }

    #[test]
    fn a_directory_key_is_decoded() {
        assert_eq!(decoded("16%2B"), "16+");
        assert_eq!(decoded("Not%20Rated"), "Not Rated");
        assert_eq!(decoded("PG-13"), "PG-13");
    }
}
