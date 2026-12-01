//! A section's filter values: asked of the PMS at once, a few requests at
//! a time, kept a minute, and asked once by callers that miss together.

use axum::http::StatusCode;
use serde_json::{Value, json};
use spoolframe_catalog::Catalog;
use spoolframe_types::{Library, LibraryId, LibraryKind, Namespace};

use crate::held::{Seen, held, held_where};

const SORTS: &str = "/library/sections/2/sorts";
const FILTERS: &str = "/library/sections/2/filters";

fn movies() -> Library {
    Library {
        id: LibraryId::new(Namespace::Plex, "2").unwrap(),
        title: "Movies".into(),
        kind: LibraryKind::Movies,
        server: None,
        sources: Vec::new(),
    }
}

fn directory(entries: &[(&str, &str)]) -> Value {
    let entries: Vec<Value> = entries
        .iter()
        .map(|(key, title)| json!({"key": key, "title": title}))
        .collect();
    json!({"MediaContainer": {"size": entries.len(), "Directory": entries}})
}

/// A section that filters by `filters`, every count 3; a request for
/// `broken` fails.
fn section(
    filters: &'static [&'static str],
    broken: Option<&'static str>,
) -> impl Fn(&str, &str) -> (StatusCode, Value) {
    move |path, _query| {
        if broken == Some(path) {
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({}));
        }
        let body = match path {
            SORTS => directory(&[("titleSort", "Title")]),
            FILTERS => {
                let entries: Vec<Value> = filters
                    .iter()
                    .map(|f| json!({"filter": f, "key": f, "title": f}))
                    .collect();
                json!({"MediaContainer": {"size": entries.len(), "Directory": entries}})
            }
            "/library/sections/2/genre" => directory(&[("138", "Action")]),
            "/library/sections/2/contentRating" => directory(&[("PG", "PG")]),
            "/library/sections/2/year" => directory(&[("2001", "2001")]),
            "/library/sections/2/resolution" => directory(&[("4k", "4K"), ("1080", "1080p")]),
            "/library/sections/2/all" => {
                json!({"MediaContainer": {"size": 0, "totalSize": 3, "Metadata": []}})
            }
            _ => return (StatusCode::NOT_FOUND, json!({})),
        };
        (StatusCode::OK, body)
    }
}

const EVERY: &[&str] = &[
    "genre",
    "year",
    "contentRating",
    "resolution",
    "hdr",
    "dovi",
];

/// Whether a request is one of the values' own, not the section's sorts
/// and filters asked first.
fn a_value_s(path: &str) -> bool {
    path != SORTS && path != FILTERS
}

fn asked(seen: &[String], what: &str) -> usize {
    seen.iter().filter(|s| s.contains(what)).count()
}

/// Four directories and three range counts can all go at once; the PMS
/// is asked four at a time.
#[tokio::test]
async fn values_are_asked_at_once_four_at_most() {
    let (pms, catalog) = held_where(4, a_value_s, section(EVERY, None)).await;
    catalog.filter_values(&movies()).await.unwrap();
    assert_eq!(pms.most(), 4, "{:?}", pms.seen());
}

#[tokio::test]
async fn a_resolution_s_counts_wait_for_its_directory() {
    let (pms, catalog) = held_where(4, a_value_s, section(EVERY, None)).await;
    catalog.filter_values(&movies()).await.unwrap();
    let seen = pms.seen();
    let directory = seen
        .iter()
        .position(|s| *s == Seen::Answered("/library/sections/2/resolution".into()))
        .unwrap();
    let counts: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Seen::Asked(a) if a.contains("resolution=")))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(counts.len(), 2, "{seen:?}");
    assert!(counts.iter().all(|&i| i > directory), "{seen:?}");
}

#[tokio::test]
async fn a_section_with_no_filters_is_asked_for_no_values() {
    let (pms, catalog) = held(1, section(&[], None)).await;
    catalog.filter_values(&movies()).await.unwrap();
    assert_eq!(pms.asked(), vec![SORTS.to_owned(), FILTERS.to_owned()]);
}

#[tokio::test]
async fn one_failed_request_fails_the_values_and_is_not_kept() {
    let year = Some("/library/sections/2/year");
    let (pms, catalog) = held(1, section(EVERY, year)).await;
    assert!(catalog.filter_values(&movies()).await.is_err());
    assert!(catalog.filter_values(&movies()).await.is_err());
    assert_eq!(asked(&pms.asked(), "/year"), 2);
}

#[tokio::test]
async fn values_asked_again_within_a_minute_ask_plex_nothing() {
    let (pms, catalog) = held(1, section(EVERY, None)).await;
    let first = catalog.filter_values(&movies()).await.unwrap();
    let before = pms.asked().len();
    let second = catalog.filter_values(&movies()).await.unwrap();
    assert_eq!(pms.asked().len(), before);
    assert_eq!(first, second);
}

#[tokio::test]
async fn callers_that_miss_together_ask_plex_once() {
    let (pms, catalog) = held(1, section(EVERY, None)).await;
    let (a, b) = futures_util::future::join(
        catalog.filter_values(&movies()),
        catalog.filter_values(&movies()),
    )
    .await;
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(asked(&pms.asked(), "/genre"), 1);
}
