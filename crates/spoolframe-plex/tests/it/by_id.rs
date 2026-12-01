//! Items by id: [`BY_ID`](100) a request, several requests at once,
//! merged back into the order asked.

use axum::http::StatusCode;
use serde_json::{Value, json};
use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_types::{MediaId, MediaKind, Namespace};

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
