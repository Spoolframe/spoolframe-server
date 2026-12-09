//! A meta library's pages against a stand-in PMS that sorts, filters and
//! pages as a real one does (as `spoolframe-plex`'s browse tests check):
//! no value first when ascending, ties by sort title, `>>` strict, an
//! unknown parameter ignored.

use std::cmp::Ordering;

use serde_json::{Value, json};
use spoolframe_types::{ItemFilter, ItemSort, SortKey, WatchedState};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;

/// One movie of the stand-in.
#[derive(Clone, Copy)]
struct Film {
    key: u32,
    section: u32,
    title: &'static str,
    title_sort: Option<&'static str>,
    year: Option<u16>,
    date: Option<&'static str>,
    added: i64,
    rating: Option<f64>,
    audience: Option<f64>,
    duration: Option<u64>,
    genres: &'static [u32],
}

const fn film(key: u32, section: u32, title: &'static str) -> Film {
    Film {
        key,
        section,
        title,
        title_sort: None,
        year: None,
        date: None,
        added: 1_000,
        rating: None,
        audience: None,
        duration: None,
        genres: &[],
    }
}

const GENRES: &[(u32, &str)] = &[(138, "Action"), (139, "Comedy"), (140, "Drama")];

/// Section 1: ties and missing values for every key. Section 2: two more.
const FILMS: &[Film] = &[
    Film {
        title_sort: Some("Matrix"),
        year: Some(1999),
        date: Some("1999-03-31"),
        added: 1_100,
        rating: Some(8.7),
        audience: Some(8.5),
        duration: Some(8_160_000),
        genres: &[138],
        ..film(1, 1, "The Matrix")
    },
    Film {
        year: Some(1979),
        date: Some("1979-05-25"),
        added: 1_200,
        rating: Some(9.8),
        audience: Some(9.4),
        duration: Some(7_020_000),
        genres: &[],
        ..film(2, 1, "Alien")
    },
    Film {
        year: Some(1986),
        date: Some("1986-07-18"),
        added: 1_300,
        audience: Some(9.4),
        duration: Some(8_220_000),
        genres: &[138],
        ..film(3, 1, "Aliens")
    },
    Film {
        year: Some(1995),
        date: Some("1995-12-15"),
        added: 1_400,
        rating: Some(8.7),
        audience: Some(9.4),
        duration: Some(10_200_000),
        genres: &[138, 140],
        ..film(4, 1, "Heat")
    },
    Film {
        year: Some(1985),
        added: 1_700,
        duration: Some(8_520_000),
        genres: &[139, 140],
        ..film(7, 1, "Brazil")
    },
    Film {
        title_sort: Some("Hamlet"),
        year: Some(1990),
        date: Some("1990-12-19"),
        added: 1_700,
        rating: Some(7.0),
        duration: Some(8_100_000),
        genres: &[140],
        ..film(8, 1, "Hamlet")
    },
    Film {
        title_sort: Some("Hamlet"),
        year: Some(1996),
        date: Some("1996-12-25"),
        added: 1_800,
        rating: Some(7.0),
        duration: Some(14_520_000),
        genres: &[140],
        ..film(9, 1, "Hamlet")
    },
    Film {
        year: Some(1985),
        date: Some("1985-12-13"),
        added: 1_700,
        rating: Some(6.9),
        genres: &[139],
        ..film(11, 1, "Clue")
    },
    Film {
        title_sort: Some("Quiet Place"),
        year: Some(2018),
        date: Some("2018-04-06"),
        added: 1_900,
        rating: Some(9.6),
        duration: Some(5_400_000),
        ..film(10, 1, "A Quiet Place")
    },
    film(21, 2, "Up"),
    film(22, 2, "Ran"),
];

impl Film {
    fn sort_title(&self) -> &str {
        self.title_sort.unwrap_or(self.title)
    }

    fn json(&self) -> Value {
        let mut m = json!({
            "ratingKey": self.key.to_string(),
            "key": format!("/library/metadata/{}", self.key),
            "type": "movie",
            "title": self.title,
            "titleSort": self.sort_title(),
            "addedAt": self.added,
            "librarySectionID": self.section,
        });
        let o = m.as_object_mut().unwrap();
        if let Some(y) = self.year {
            o.insert("year".into(), json!(y));
        }
        if let Some(d) = self.date {
            o.insert("originallyAvailableAt".into(), json!(d));
        }
        if let Some(r) = self.rating {
            o.insert("rating".into(), json!(r));
        }
        if let Some(r) = self.audience {
            o.insert("audienceRating".into(), json!(r));
        }
        if let Some(d) = self.duration {
            o.insert("duration".into(), json!(d));
        }
        m
    }

    /// The value Plex sorts by `field`, as text that sorts as it does.
    fn field(&self, field: &str) -> Option<String> {
        match field {
            "titleSort" => Some(self.sort_title().to_lowercase()),
            "originallyAvailableAt" => self.date.map(str::to_owned),
            "addedAt" => Some(format!("{:012}", self.added)),
            "rating" => self.rating.map(|r| format!("{r:08.3}")),
            "audienceRating" => self.audience.map(|r| format!("{r:08.3}")),
            "duration" => self.duration.map(|d| format!("{d:015}")),
            other => panic!("the stand-in does not sort by {other}"),
        }
    }

    fn passes(&self, key: &str, value: &str) -> bool {
        let number = || value.parse::<f64>().unwrap();
        match key {
            "genre" => value
                .split(',')
                .any(|v| self.genres.iter().any(|g| g.to_string() == v)),
            "year>>" => self.year.is_some_and(|y| f64::from(y) > number()),
            "year<<" => self.year.is_some_and(|y| f64::from(y) < number()),
            "rating>>" => self.rating.is_some_and(|r| r > number()),
            "audienceRating>>" => self.audience.is_some_and(|r| r > number()),
            "duration>>" => self.duration.is_some_and(|d| d as f64 > number()),
            "originallyAvailableAt>>" => self.date.is_some_and(|d| d > value),
            // A parameter a PMS does not filter by is ignored.
            _ => true,
        }
    }
}

/// The stand-in PMS, every section's.
struct Pms;

fn container(entries: Vec<Value>, total: usize, key: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "MediaContainer": { "size": entries.len(), "totalSize": total, key: entries }
    }))
}

impl Respond for Pms {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        if let Some(keys) = path.strip_prefix("/library/metadata/") {
            // In no particular order: the reverse of what was asked.
            let found: Vec<Value> = keys
                .split(',')
                .rev()
                .filter_map(|k| FILMS.iter().find(|f| f.key.to_string() == k))
                .map(Film::json)
                .collect();
            let n = found.len();
            return container(found, n, "Metadata");
        }
        let Some((section, what)) = path
            .strip_prefix("/library/sections/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return ResponseTemplate::new(404);
        };
        let section: u32 = section.parse().unwrap();
        let entries = |pairs: &[(&str, &str)]| -> Vec<Value> {
            pairs
                .iter()
                .map(|(key, title)| json!({ "key": key, "title": title }))
                .collect()
        };
        match what {
            "sorts" => {
                let sorts = entries(&[
                    ("titleSort", "Title"),
                    ("originallyAvailableAt", "Release Date"),
                    ("rating", "Critic Rating"),
                    ("audienceRating", "Audience Rating"),
                    ("duration", "Duration"),
                    ("addedAt", "Date Added"),
                ]);
                container(sorts, 6, "Directory")
            }
            "filters" => {
                let filters: Vec<Value> = ["genre", "year"]
                    .iter()
                    .map(|f| json!({ "filter": f, "key": f, "title": f }))
                    .collect();
                container(filters, 2, "Directory")
            }
            "genre" => {
                let keys: Vec<(String, &str)> =
                    GENRES.iter().map(|(k, t)| (k.to_string(), *t)).collect();
                let pairs: Vec<(&str, &str)> = keys.iter().map(|(k, t)| (k.as_str(), *t)).collect();
                container(entries(&pairs), pairs.len(), "Directory")
            }
            "all" => all(request, section),
            _ => ResponseTemplate::new(404),
        }
    }
}

/// A listing of `section`, sorted, filtered and paged as asked.
fn all(request: &Request, section: u32) -> ResponseTemplate {
    let pairs: Vec<(String, String)> = request
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let sort = pairs
        .iter()
        .find(|(k, _)| k == "sort")
        .map_or("titleSort", |(_, v)| v.as_str());
    let specs: Vec<(&str, bool)> = sort
        .split(',')
        .map(|s| match s.split_once(':') {
            Some((f, "desc")) => (f, true),
            _ => (s, false),
        })
        .collect();
    let mut kept: Vec<&Film> = FILMS
        .iter()
        .filter(|f| f.section == section)
        .filter(|f| {
            pairs
                .iter()
                .filter(|(k, _)| k != "sort")
                .all(|(k, v)| f.passes(k, v))
        })
        .collect();
    kept.sort_by(|a, b| {
        for (field, desc) in &specs {
            // No value is least: first ascending, last descending.
            let order = a.field(field).cmp(&b.field(field));
            let order = if *desc { order.reverse() } else { order };
            if order != Ordering::Equal {
                return order;
            }
        }
        a.key.cmp(&b.key)
    });
    let header = |name: &str| {
        request
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok())
    };
    let start = header("X-Plex-Container-Start").unwrap_or(0);
    let size = header("X-Plex-Container-Size").unwrap_or(usize::MAX);
    let total = kept.len();
    let page = kept
        .into_iter()
        .skip(start)
        .take(size)
        .map(Film::json)
        .collect();
    container(page, total, "Metadata")
}

fn served(section: &str) -> Served {
    Served {
        library: Library {
            id: format!("plex:{section}").parse().unwrap(),
            title: format!("Section {section}"),
            kind: LibraryKind::Movies,
            server: None,
            sources: Vec::new(),
        },
        server: FIRST_PLEX_SERVER.into(),
        section: section.into(),
        sync: SyncDirection::Off,
    }
}

/// The stand-in, and a composite serving `sections` of it as movies.
async fn tower(sections: &[&str]) -> (MockServer, Composite) {
    let pms = MockServer::start().await;
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(Pms)
        .mount(&pms)
        .await;
    let catalog = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
    let composite = Composite::new(
        vec![PlexSource {
            id: FIRST_PLEX_SERVER.into(),
            name: "Tower".into(),
            catalog: Arc::new(catalog),
            named: true,
        }],
        Some(sections.iter().map(|s| served(s)).collect()),
    );
    (pms, composite)
}

fn movies() -> LibraryId {
    LibraryId::meta(LibraryKind::Movies)
}

fn query(key: SortKey, descending: bool, filter: ItemFilter) -> ItemQuery {
    ItemQuery {
        sort: ItemSort { key, descending },
        filter,
        viewer: None,
    }
}

const PLEX_KEYS: [SortKey; 6] = [
    SortKey::Title,
    SortKey::Released,
    SortKey::Added,
    SortKey::Rating,
    SortKey::AudienceRating,
    SortKey::Duration,
];

fn filters() -> Vec<ItemFilter> {
    vec![
        ItemFilter::default(),
        ItemFilter {
            genres: vec!["drama".into(), "Action".into()],
            ..ItemFilter::default()
        },
        ItemFilter {
            year_from: Some(1985),
            year_to: Some(1996),
            ..ItemFilter::default()
        },
        ItemFilter {
            genres: vec!["Drama".into()],
            year_to: Some(1995),
            ..ItemFilter::default()
        },
    ]
}

/// The requests the stand-in has had to `path`.
async fn asked(pms: &MockServer, path: impl Fn(&str) -> bool) -> Vec<Request> {
    pms.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| path(r.url.path()))
        .collect()
}

/// Every page of a one-source meta library asked of the source is the
/// page cut from its walk: the same items, in the same order, with the
/// same total, for each key Plex sorts by both ways, with and without
/// filters. A merge of one walk is that walk, so this holds while the
/// source's listing and walk agree.
#[tokio::test]
async fn a_one_source_page_is_the_page_its_walk_gives() {
    let (_pms, composite) = tower(&["1"]).await;
    let sources = composite
        .meta_sources(LibraryKind::Movies, &meta::SourceSel::All)
        .await
        .unwrap();
    for key in PLEX_KEYS {
        for descending in [false, true] {
            for filter in filters() {
                let asked = query(key, descending, filter);
                let why = format!("{key:?} descending {descending} {:?}", asked.filter);
                assert!(
                    composite
                        .answers_alone(&sources, &asked)
                        .await
                        .unwrap()
                        .is_some(),
                    "{why}"
                );
                let whole = composite
                    .walk_page(
                        &movies(),
                        sources.clone(),
                        &asked,
                        Page {
                            offset: 0,
                            limit: 100,
                        },
                    )
                    .await
                    .unwrap();
                assert!(whole.total > 0, "{why}");
                for offset in (0..whole.total + 3).step_by(3) {
                    let page = Page { offset, limit: 3 };
                    let fast = composite.meta_page(&movies(), &asked, page).await.unwrap();
                    let walked = composite
                        .walk_page(&movies(), sources.clone(), &asked, page)
                        .await
                        .unwrap();
                    assert_eq!(fast, walked, "{why} offset {offset}");
                }
            }
        }
    }
}

/// A one-source page is one listing of the page, the items with it: no
/// walk of the whole section, no items asked for by id.
#[tokio::test]
async fn a_one_source_page_is_one_listing_of_that_page() {
    let (pms, composite) = tower(&["1"]).await;
    let page = composite
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 2,
                limit: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!((page.items.len(), page.total), (3, 9));
    let listings = asked(&pms, |p| p == "/library/sections/1/all").await;
    assert_eq!(listings.len(), 1);
    assert_eq!(listings[0].headers["X-Plex-Container-Size"], "3");
    assert!(
        asked(&pms, |p| p.starts_with("/library/metadata/"))
            .await
            .is_empty()
    );
}

/// Two sources, a watch-state filter or sort, and a key the source cannot
/// sort by itself are walked, as before.
#[tokio::test]
async fn what_one_source_cannot_answer_alone_is_walked() {
    let (_pms, both) = tower(&["1", "2"]).await;
    let all = both
        .meta_sources(LibraryKind::Movies, &meta::SourceSel::All)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert!(
        both.answers_alone(&all, &ItemQuery::plain())
            .await
            .unwrap()
            .is_none()
    );
    let one = &all[..1];
    let watched = ItemFilter {
        watched: vec![WatchedState::Unwatched],
        ..ItemFilter::default()
    };
    for walked in [
        query(SortKey::Title, false, watched),
        query(SortKey::LastPlayed, true, ItemFilter::default()),
        query(SortKey::Size, true, ItemFilter::default()),
    ] {
        assert!(
            both.answers_alone(one, &walked).await.unwrap().is_none(),
            "{walked:?}"
        );
    }
    // The Source part naming one of the two narrows it to that one.
    let named = ItemQuery {
        filter: ItemFilter {
            sources: vec!["plex:2".parse().unwrap()],
            ..ItemFilter::default()
        },
        ..ItemQuery::plain()
    };
    let narrowed = both.walked_sources(&movies(), &named).await.unwrap();
    assert!(
        both.answers_alone(&narrowed, &named)
            .await
            .unwrap()
            .is_some()
    );
    let page = both
        .meta_page(
            &movies(),
            &named,
            Page {
                offset: 0,
                limit: 10,
            },
        )
        .await
        .unwrap();
    let keys: Vec<&str> = page.items.iter().map(|i| i.id().key()).collect();
    assert_eq!((keys, page.total), (vec!["22", "21"], 2));
}

/// A one-source page whose server cannot be reached fails as its walk
/// does: with the source alone there is nothing to leave it out of.
#[tokio::test]
async fn a_one_source_page_of_a_server_down_fails_as_its_walk_does() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let down = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let composite = Composite::new(
        vec![PlexSource {
            id: FIRST_PLEX_SERVER.into(),
            name: "Tower".into(),
            catalog: Arc::new(PlexCatalog::new(down.parse().unwrap(), None).unwrap()),
            named: true,
        }],
        Some(vec![served("1")]),
    );
    let page = Page {
        offset: 0,
        limit: 10,
    };
    let fast = composite
        .meta_page(&movies(), &ItemQuery::plain(), page)
        .await;
    assert!(
        matches!(fast, Err(CatalogError::Unreachable { .. })),
        "{fast:?}"
    );
    let sources = composite
        .walked_sources(&movies(), &ItemQuery::plain())
        .await
        .unwrap();
    let walked = composite
        .walk_page(&movies(), sources, &ItemQuery::plain(), page)
        .await;
    assert!(
        matches!(walked, Err(CatalogError::Unreachable { .. })),
        "{walked:?}"
    );
}

/// The key a plain page of Movies, over sections 1 and 2, keeps its walk
/// under.
fn both_key() -> meta::WalkKey {
    meta::WalkKey {
        library: movies().to_string(),
        sources: vec!["plex:1".into(), "plex:2".into()],
        query: ItemQuery::plain(),
    }
}

/// Section `n`'s walk listings so far: slim ones, as only a walk asks.
async fn walks_of(pms: &MockServer, section: u32) -> usize {
    let all = format!("/library/sections/{section}/all");
    asked(pms, |p| p == all)
        .await
        .iter()
        .filter(|r| r.url.query_pairs().any(|(k, _)| k == "excludeElements"))
        .count()
}

/// A composite over sections 1 and 2 with its plain walk made, then
/// kept as if made `ago`; and the first page.
async fn walked_ago(ago: Duration) -> (MockServer, Composite, ItemPage) {
    let (pms, both) = tower(&["1", "2"]).await;
    let first = both
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        )
        .await
        .unwrap();
    let lookups::Lookup::Hit(walk) = both.walks.find(&both_key()) else {
        panic!("the walk was not kept");
    };
    both.walks
        .keep_at(both_key(), walk, Instant::now() - ago, both.walks.stamp());
    (pms, both, first)
}

/// Until the walk kept under [`both_key`] is fresh: the one made again
/// in the background is kept.
async fn until_fresh(both: &Composite) {
    for _ in 0..2_000 {
        if both.walks.find(&both_key()).hit().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the walk was never made again");
}

const PAST_ITS_MINUTE: Duration = Duration::from_secs(61);

/// A walk past its minute is answered at once, while each source is
/// walked once more in the background; the next page has the new walk,
/// and walks nothing.
#[tokio::test]
async fn a_walk_past_its_minute_is_answered_and_walked_again_once() {
    let (pms, both, first) = walked_ago(PAST_ITS_MINUTE).await;
    let before = (walks_of(&pms, 1).await, walks_of(&pms, 2).await);
    let stale = both
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        )
        .await
        .unwrap();
    assert_eq!(stale, first);
    until_fresh(&both).await;
    let after = (walks_of(&pms, 1).await, walks_of(&pms, 2).await);
    assert_eq!(after, (before.0 + 1, before.1 + 1));
    both.meta_page(
        &movies(),
        &ItemQuery::plain(),
        Page {
            offset: 0,
            limit: 50,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (walks_of(&pms, 1).await, walks_of(&pms, 2).await),
        after,
        "a fresh walk was walked again"
    );
}

/// The stale walk is answered without waiting for the walk behind it:
/// here one that never ends.
#[tokio::test]
async fn a_stale_walk_does_not_wait_for_its_walk_again() {
    let (pms, both, first) = walked_ago(PAST_ITS_MINUTE).await;
    Mock::given(wiremock::matchers::path("/library/sections/1/all"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3_600)))
        .with_priority(1)
        .mount(&pms)
        .await;
    let stale = tokio::time::timeout(
        Duration::from_secs(60),
        both.meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        ),
    )
    .await
    .expect("the stale page waited for the walk")
    .unwrap();
    assert_eq!(stale, first);
}

/// Pages asked at once of a stale walk start one walk again, not one
/// each.
#[tokio::test]
async fn stale_pages_asked_at_once_walk_again_once() {
    let (pms, both, first) = walked_ago(PAST_ITS_MINUTE).await;
    let before = walks_of(&pms, 1).await;
    let (library, plain) = (movies(), ItemQuery::plain());
    let pages = futures_util::future::join_all((0..5).map(|_| {
        both.meta_page(
            &library,
            &plain,
            Page {
                offset: 0,
                limit: 50,
            },
        )
    }))
    .await;
    for page in pages {
        assert_eq!(page.unwrap(), first);
    }
    until_fresh(&both).await;
    assert_eq!(walks_of(&pms, 1).await, before + 1);
}

/// A walk made again that fails keeps the stale one, which is still
/// answered.
#[tokio::test]
async fn a_failed_walk_again_keeps_the_stale_walk() {
    let (pms, both, first) = walked_ago(PAST_ITS_MINUTE).await;
    let before = walks_of(&pms, 1).await;
    Mock::given(wiremock::matchers::path("/library/sections/1/all"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&pms)
        .await;
    let stale = both
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        )
        .await
        .unwrap();
    assert_eq!(stale, first);
    // Until the walk again was asked and has ended.
    for _ in 0..2_000 {
        if walks_of(&pms, 1).await > before && both.walks.flights.running() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(both.walks.find(&both_key()).outcome(), "stale");
    let again = both
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        )
        .await
        .unwrap();
    assert_eq!(again, first);
}

/// A walk past its stale time is walked again before the page answers.
#[tokio::test]
async fn a_walk_past_its_stale_time_is_walked_cold() {
    let ago = meta::WALK_STALE_FOR + Duration::from_secs(1);
    let (pms, both, first) = walked_ago(ago).await;
    let before = walks_of(&pms, 1).await;
    let page = both
        .meta_page(
            &movies(),
            &ItemQuery::plain(),
            Page {
                offset: 0,
                limit: 50,
            },
        )
        .await
        .unwrap();
    assert_eq!(page, first);
    assert_eq!(walks_of(&pms, 1).await, before + 1);
    assert_eq!(both.walks.find(&both_key()).outcome(), "hit");
}
