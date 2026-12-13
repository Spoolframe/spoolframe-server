//! Items by id: [`BY_ID`](100) a request, several requests at once,
//! merged back into the order asked.

use axum::http::StatusCode;
use serde_json::{Value, json};
use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_types::{Item, MediaId, MediaKind, Namespace};

use crate::held::held;

fn ids(keys: impl IntoIterator<Item = u32>) -> Vec<MediaId> {
    keys.into_iter()
        .map(|k| MediaId::new(Namespace::Plex, MediaKind::Movie, k.to_string()).unwrap())
        .collect()
}

fn keys(items: &[spoolframe_types::Item]) -> Vec<u32> {
    items
        .iter()
        .map(|i| i.id().key().parse().unwrap())
        .collect()
}

/// `/library/metadata/1,2,3`'s films, in the reverse order asked, as a
/// PMS may answer in any; a batch with `missing` in it is not found and
/// one with `broken` in it fails.
fn films(missing: Option<u32>, broken: Option<u32>) -> impl Fn(&str, &str) -> (StatusCode, Value) {
    move |path, _| {
        let Some(asked) = path.strip_prefix("/library/metadata/") else {
            return (StatusCode::NOT_FOUND, json!({}));
        };
        let asked: Vec<u32> = asked.split(',').map(|k| k.parse().unwrap()).collect();
        if missing.is_some_and(|m| asked.contains(&m)) {
            return (StatusCode::NOT_FOUND, json!({}));
        }
        if broken.is_some_and(|b| asked.contains(&b)) {
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({}));
        }
        let metadata: Vec<Value> = asked
            .iter()
            .rev()
            .map(|k| {
                json!({
                    "ratingKey": k.to_string(),
                    "key": format!("/library/metadata/{k}"),
                    "type": "movie",
                    "title": format!("Film {k}"),
                    "librarySectionID": 2,
                })
            })
            .collect();
        (
            StatusCode::OK,
            json!({"MediaContainer": {"size": metadata.len(), "librarySectionID": 2, "Metadata": metadata}}),
        )
    }
}

#[tokio::test]
async fn a_page_s_batches_are_asked_at_once() {
    let (pms, catalog) = held(3, films(None, None)).await;
    let items = catalog.items_by_id(&ids(1..=250)).await.unwrap();
    assert_eq!(items.len(), 250);
    assert_eq!(pms.asked().len(), 3);
    assert_eq!(pms.most(), 3, "{:?}", pms.seen());
}

#[tokio::test]
async fn no_more_than_four_batches_are_in_flight() {
    let (pms, catalog) = held(4, films(None, None)).await;
    let items = catalog.items_by_id(&ids(1..=1_000)).await.unwrap();
    assert_eq!(items.len(), 1_000);
    assert_eq!(pms.asked().len(), 10);
    assert_eq!(pms.most(), 4, "{:?}", pms.seen());
}

#[tokio::test]
async fn batches_answered_at_once_keep_the_order_asked() {
    let (_pms, catalog) = held(3, films(None, None)).await;
    let asked: Vec<u32> = (1..=250).rev().collect();
    let items = catalog.items_by_id(&ids(asked.clone())).await.unwrap();
    assert_eq!(keys(&items), asked);
}

#[tokio::test]
async fn a_batch_plex_has_none_of_is_left_out() {
    let (_pms, catalog) = held(3, films(Some(150), None)).await;
    let items = catalog.items_by_id(&ids(1..=250)).await.unwrap();
    let expected: Vec<u32> = (1..=100).chain(201..=250).collect();
    assert_eq!(keys(&items), expected);
}

#[tokio::test]
async fn a_batch_that_fails_fails_the_read() {
    let (_pms, catalog) = held(3, films(None, Some(150))).await;
    let read = catalog.items_by_id(&ids(1..=250)).await;
    assert!(
        matches!(read, Err(CatalogError::Backend { .. })),
        "{read:?}"
    );
}

/// The keys of the by-id requests the PMS saw, each request's in order.
fn asked_keys(pms: &crate::held::Held) -> Vec<Vec<u32>> {
    pms.asked()
        .iter()
        .filter_map(|seen| {
            let path = seen.split('?').next()?;
            let keys = path.strip_prefix("/library/metadata/")?;
            Some(keys.split(',').map(|k| k.parse().unwrap()).collect())
        })
        .collect()
}

#[tokio::test]
async fn items_read_a_moment_ago_are_not_asked_for_again() {
    let (pms, catalog) = held(1, films(None, None)).await;
    let first = catalog.items_by_id(&ids(1..=5)).await.unwrap();
    let again = catalog.items_by_id(&ids(1..=5)).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(asked_keys(&pms).len(), 1, "{:?}", pms.seen());
}

#[tokio::test]
async fn only_the_items_not_read_lately_are_asked_for() {
    let (pms, catalog) = held(1, films(None, None)).await;
    catalog.items_by_id(&ids(1..=5)).await.unwrap();
    let items = catalog.items_by_id(&ids([4, 7, 1, 6])).await.unwrap();
    assert_eq!(keys(&items), [4, 7, 1, 6]);
    assert_eq!(asked_keys(&pms), [vec![1, 2, 3, 4, 5], vec![7, 6]]);
}

/// Items kept from a read of the whole PMS are not served to a view of
/// sections they are not in, and are served, unasked, to one that is.
#[tokio::test]
async fn a_kept_item_is_served_only_to_a_view_of_its_section() {
    let (pms, catalog) = held(1, films(None, None)).await;
    catalog.items_by_id(&ids(1..=3)).await.unwrap();
    let other = catalog.serving_only(["3".to_owned()].into());
    assert!(other.items_by_id(&ids(1..=3)).await.unwrap().is_empty());
    let same = catalog.serving_only(["2".to_owned()].into());
    assert_eq!(
        keys(&same.items_by_id(&ids(1..=3)).await.unwrap()),
        [1, 2, 3]
    );
    assert_eq!(asked_keys(&pms).len(), 1, "{:?}", pms.seen());
}

/// A batch's reply names its first item's section: an item that does
/// not name its own is not served to a view of that section.
#[tokio::test]
async fn an_item_of_a_batch_without_its_own_section_is_not_served() {
    let (_pms, catalog) = held(1, |path: &str, _: &str| {
        if path != "/library/metadata/1,2" {
            return (StatusCode::NOT_FOUND, json!({}));
        }
        let film = |k: u32| {
            json!({
                "ratingKey": k.to_string(),
                "key": format!("/library/metadata/{k}"),
                "type": "movie",
                "title": format!("Film {k}"),
            })
        };
        let mut first = film(1);
        first["librarySectionID"] = 2.into();
        (
            StatusCode::OK,
            json!({"MediaContainer": {"size": 2, "librarySectionID": 2, "Metadata": [first, film(2)]}}),
        )
    })
    .await;
    let view = catalog.serving_only(["2".to_owned()].into());
    assert_eq!(keys(&view.items_by_id(&ids(1..=2)).await.unwrap()), [1]);
}

/// The same items asked for together are one read of Plex.
#[tokio::test]
async fn the_same_items_asked_together_are_read_once() {
    let (pms, catalog) = held(1, films(None, None)).await;
    let (up, down) = (ids(1..=5), ids((1..=5).rev()));
    // Polled one after the other before either can be answered: the
    // second finds the first's read under way.
    let (a, b) = tokio::join!(catalog.items_by_id(&up), catalog.items_by_id(&down));
    assert_eq!(keys(&a.unwrap()), [1, 2, 3, 4, 5]);
    assert_eq!(keys(&b.unwrap()), [5, 4, 3, 2, 1]);
    assert_eq!(asked_keys(&pms).len(), 1, "{:?}", pms.seen());
}

/// A read under way that began before one of its items changed is not
/// joined: its answer may be from before the change. The read after
/// asks Plex itself.
#[tokio::test]
async fn a_read_under_way_before_an_item_changed_is_not_joined() {
    let (pms, catalog) = held(2, films(None, None)).await;
    let catalog = std::sync::Arc::new(catalog);
    let first = tokio::spawn({
        let catalog = catalog.clone();
        async move { catalog.items_by_id(&ids(1..=2)).await }
    });
    while asked_keys(&pms).is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    catalog
        .changes()
        .touch([spoolframe_plex::Tag::item("plex", "1")]);
    catalog.items_by_id(&ids(1..=2)).await.unwrap();
    first.await.unwrap().unwrap();
    assert_eq!(asked_keys(&pms).len(), 2, "{:?}", pms.seen());
}

/// A catalog nothing follows still has one table of changes: an item
/// changed in it is read again by id, not served as it was kept.
#[tokio::test]
async fn an_item_changed_in_the_catalog_s_own_table_is_read_again() {
    let (pms, catalog) = held(1, films(None, None)).await;
    catalog.items_by_id(&ids(1..=2)).await.unwrap();
    catalog
        .changes()
        .touch([spoolframe_plex::Tag::item("plex", "1")]);
    catalog.items_by_id(&ids(1..=2)).await.unwrap();
    assert_eq!(asked_keys(&pms), [vec![1, 2], vec![1]]);
}

/// A catalog replaced forgets what it kept.
#[tokio::test]
async fn forgotten_items_are_asked_for_again() {
    let (pms, catalog) = held(1, films(None, None)).await;
    catalog.items_by_id(&ids(1..=2)).await.unwrap();
    catalog.kept_items().forget();
    catalog.items_by_id(&ids(1..=2)).await.unwrap();
    assert_eq!(asked_keys(&pms).len(), 2);
}

/// A failure is not kept: the next read asks again.
#[tokio::test]
async fn a_read_that_failed_is_asked_for_again() {
    let (pms, catalog) = held(1, films(None, Some(2))).await;
    assert!(catalog.items_by_id(&ids(1..=2)).await.is_err());
    assert!(catalog.items_by_id(&ids(1..=2)).await.is_err());
    assert_eq!(asked_keys(&pms).len(), 2);
}

/// What a fixture holds, answered for its item read alone and in a batch.
fn fixtures(names: &'static [&'static str]) -> impl Fn(&str, &str) -> (StatusCode, Value) {
    move |path, _| {
        let Some(asked) = path.strip_prefix("/library/metadata/") else {
            return (StatusCode::NOT_FOUND, json!({}));
        };
        let mut metadata = Vec::new();
        let mut section = None;
        for name in names {
            let text = std::fs::read_to_string(format!(
                "{}/tests/fixtures/{name}.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let fixture: Value = serde_json::from_str(&text).unwrap();
            let container = &fixture["MediaContainer"];
            for m in container["Metadata"].as_array().unwrap() {
                let key = m["ratingKey"].as_str().unwrap();
                if asked.split(',').any(|k| k == key) {
                    section = section.or(container.get("librarySectionID").cloned());
                    metadata.push(m.clone());
                }
            }
        }
        (
            StatusCode::OK,
            json!({"MediaContainer": {"size": metadata.len(), "librarySectionID": section, "Metadata": metadata}}),
        )
    }
}

/// Continue watching reads its films and episodes in batches: each is
/// the item a read of it alone gives, but for its cast, which only an
/// item's own read lists with the ids people are found by.
#[tokio::test]
async fn a_batch_reads_a_film_or_episode_as_reading_it_alone_does() {
    let (_pms, catalog) = held(
        1,
        fixtures(&["metadata-movie-cast", "metadata-episode-markers"]),
    )
    .await;
    let film = MediaId::new(Namespace::Plex, MediaKind::Movie, "206736").unwrap();
    let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "208620").unwrap();
    for id in [film, episode] {
        let mut alone = catalog.item(&id).await.unwrap().item;
        let batch = catalog
            .items_by_id(std::slice::from_ref(&id))
            .await
            .unwrap();
        match &mut alone {
            Item::Movie(m) => {
                assert!(!m.cast.is_empty(), "the fixture lists its cast");
                m.cast.clear();
            }
            Item::Episode(e) => e.cast.clear(),
            other => panic!("not a film or episode: {other:?}"),
        }
        assert_eq!(batch, [alone], "{id}");
    }
}
