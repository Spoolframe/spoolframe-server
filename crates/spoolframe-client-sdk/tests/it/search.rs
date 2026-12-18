//! One search screen for every server: with federation off, a search for
//! hits is the server's own search, as hits of its own items. And the
//! catalog cache, which answers a read again without the server.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, Platform, SearchScope};
use spoolframe_client_sdk::{
    CacheConfig, Client, ClientOptions, Device, MemoryStorage, SearchRequest, Session, Timeouts,
};

use crate::stub::Stub;

async fn signed_in(stub: &Stub, catalog_cache: Option<CacheConfig>) -> (Client, Session) {
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        Device {
            name: "phone".into(),
            client_name: "sdk-search-test".into(),
            client_version: "0".into(),
            platform: Platform::Ios,
            capabilities: ClientCapabilities::default(),
        },
        ClientOptions {
            timeouts: Timeouts {
                request: Duration::from_secs(5),
                ping: Duration::from_secs(1),
            },
            lan_discovery: false,
            catalog_cache,
            ..ClientOptions::default()
        },
    )
    .await
    .unwrap();
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            stub.addrs(),
        )
        .unwrap();
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    client
        .pin(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            true,
        )
        .await
        .unwrap();
    let session = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "alice",
            "correct horse",
            false,
        )
        .await
        .unwrap();
    (client, session)
}

#[tokio::test]
async fn hits_without_federation_are_the_servers_own_search() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, None).await;
    assert!(!session.experimental().federation);
    let hits = session
        .search_hits(SearchRequest {
            query: "alien".into(),
            limit: 10,
            scope: SearchScope::All,
            kind: None,
            library: None,
        })
        .await
        .unwrap();
    assert!(hits.groups.is_empty());
    assert_eq!(stub.count("search"), 1);
    client.close().await;
    stub.stop().await;
}

#[tokio::test]
async fn a_kept_read_is_answered_without_the_server_until_forgotten() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, Some(CacheConfig::default())).await;
    session.libraries().await.unwrap();
    session.libraries().await.unwrap();
    assert_eq!(stub.count("libraries"), 1);
    session.forget_catalog();
    session.libraries().await.unwrap();
    assert_eq!(stub.count("libraries"), 2);
    client.close().await;
    stub.stop().await;
}

/// Another device marked an item watched: Home, kept with it, is read
/// from the server again, not answered with the old state.
#[tokio::test]
async fn a_watch_change_elsewhere_forgets_the_kept_home() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, Some(CacheConfig::default())).await;
    session.home().await.unwrap();
    session.home().await.unwrap();
    assert_eq!(stub.count("home"), 1);
    let item = "plex:movie:1".parse().unwrap();
    let mut told = client.watch_events();
    stub.push_watch_changed(vec![item]).await;
    tokio::time::timeout(Duration::from_secs(5), told.recv())
        .await
        .unwrap()
        .unwrap();
    session.home().await.unwrap();
    assert_eq!(stub.count("home"), 2);
    client.close().await;
    stub.stop().await;
}

#[tokio::test]
async fn with_the_cache_off_every_read_asks_the_server() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, None).await;
    session.libraries().await.unwrap();
    session.libraries().await.unwrap();
    assert_eq!(stub.count("libraries"), 2);
    client.close().await;
    stub.stop().await;
}

/// A meta library's page names the sources left out because their
/// server is offline, for the notice above the grid.
#[tokio::test]
async fn a_page_names_the_sources_that_are_offline() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, None).await;
    let page = session
        .items(&"meta:movies".parse().unwrap(), 0, 50)
        .await
        .unwrap();
    let named: Vec<(String, String)> = page
        .unavailable_sources
        .into_iter()
        .map(|s| (s.title, s.server))
        .collect();
    assert_eq!(named, [("Kids".to_owned(), "Cabin".to_owned())]);
    client.close().await;
    stub.stop().await;
}

/// A meta library's filter values are asked in a scope when one is
/// given, and in Home otherwise.
#[tokio::test]
async fn filter_values_are_asked_in_the_scope_given() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, None).await;
    let movies = "meta:movies".parse().unwrap();
    let home = session.item_filter_values(&movies).await.unwrap();
    assert!(home.filters.is_empty());
    let all = session
        .item_filter_values_in(&movies, Some(spoolframe_client_sdk::types::MetaScope::All))
        .await
        .unwrap();
    assert_eq!(
        all.filters,
        [spoolframe_client_sdk::types::FilterPart::Scope]
    );
    client.close().await;
    stub.stop().await;
}

/// With the cache off, each call for filter values asks the server.
#[tokio::test]
async fn filter_values_with_the_cache_off_are_asked_each_time() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, None).await;
    let movies = "meta:movies".parse().unwrap();
    for _ in 0..3 {
        session.item_filter_values(&movies).await.unwrap();
    }
    assert_eq!(stub.count("item_filter_values"), 3);
    client.close().await;
    stub.stop().await;
}

/// With the cache on, fresh filter values are answered without the
/// server, each scope kept on its own.
#[tokio::test]
async fn fresh_filter_values_are_answered_from_the_cache() {
    use spoolframe_client_sdk::types::MetaScope;
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, Some(CacheConfig::default())).await;
    let movies = "meta:movies".parse().unwrap();
    for _ in 0..3 {
        session.item_filter_values(&movies).await.unwrap();
    }
    assert_eq!(stub.count("item_filter_values"), 1);
    let all = session
        .item_filter_values_in(&movies, Some(MetaScope::All))
        .await
        .unwrap();
    assert_eq!(
        all.filters,
        [spoolframe_client_sdk::types::FilterPart::Scope]
    );
    assert_eq!(stub.count("item_filter_values"), 2);
    client.close().await;
    stub.stop().await;
}

/// The server says its libraries changed: kept filter values are asked
/// again.
#[tokio::test]
async fn a_libraries_change_forgets_kept_filter_values() {
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, Some(CacheConfig::default())).await;
    let movies = "meta:movies".parse().unwrap();
    session.item_filter_values(&movies).await.unwrap();
    let mut told = client.libraries_events();
    stub.push_libraries_changed().await;
    tokio::time::timeout(Duration::from_secs(5), told.recv())
        .await
        .unwrap()
        .unwrap();
    session.item_filter_values(&movies).await.unwrap();
    assert_eq!(stub.count("item_filter_values"), 2);
    client.close().await;
    stub.stop().await;
}

/// The same filter with its lists in another order is the same kept page.
#[tokio::test]
async fn a_reordered_filter_is_the_same_kept_page() {
    use spoolframe_client_sdk::types::ItemFilter;
    let stub = Stub::start().await;
    let (client, session) = signed_in(&stub, Some(CacheConfig::default())).await;
    let movies = "meta:movies".parse().unwrap();
    let filter = |genres: &[&str]| ItemFilter {
        genres: genres.iter().map(|g| (*g).to_owned()).collect(),
        ..ItemFilter::default()
    };
    session
        .items_sorted(&movies, 0, 50, None, Some(filter(&["Drama", "Comedy"])))
        .await
        .unwrap();
    session
        .items_sorted(&movies, 0, 50, None, Some(filter(&["Comedy", "Drama"])))
        .await
        .unwrap();
    assert_eq!(stub.count("items"), 1);
    client.close().await;
    stub.stop().await;
}
