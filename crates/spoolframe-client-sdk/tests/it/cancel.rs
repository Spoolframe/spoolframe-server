//! A catalog read the app gives up on (proposal 4E): dropping its future
//! stops its stream, so the server can stop working on it, and asks
//! nothing again; a read others still wait for goes on.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, LibraryId, Platform};
use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage, Session, Timeouts};

use crate::stub::Stub;

const TIMEOUTS: Timeouts = Timeouts {
    request: Duration::from_secs(1),
    ping: Duration::from_millis(300),
};

/// No test takes this long unless something hangs.
const HANG: Duration = Duration::from_secs(30);

async fn signed_in(stub: &Stub, cache: bool) -> (Client, Session) {
    let options = ClientOptions {
        timeouts: TIMEOUTS,
        lan_discovery: false,
        ..ClientOptions::default()
    };
    let options = if cache {
        options.catalog_cache(spoolframe_client_sdk::CacheConfig::default())
    } else {
        options
    };
    let device = Device {
        name: "laptop".into(),
        client_name: "sdk-cancel-test".into(),
        client_version: "0".into(),
        platform: Platform::Linux,
        capabilities: ClientCapabilities::default(),
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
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
    let alice = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "alice",
            "pw",
            false,
        )
        .await
        .unwrap();
    (client, alice)
}

async fn until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(HANG, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("never happened");
}

fn library() -> LibraryId {
    "plex:1".parse().unwrap()
}

#[tokio::test]
async fn a_page_dropped_mid_call_stops_its_stream_and_is_not_asked_again() {
    let stub = Stub::start().await;
    stub.stall("items");
    let (_client, alice) = signed_in(&stub, false).await;
    let library = library();
    let page = alice.items_sorted(&library, 0, 10, None, None);
    tokio::select! {
        page = page => panic!("a stalled page was answered: {page:?}"),
        () = until(|| stub.count("items") == 1) => {}
    }
    // The page is dropped here, its stream with it.
    until(|| stub.stopped("items") == 1).await;
    // Past the request's time limit, after which a read still running
    // would be asked again on a new connection.
    tokio::time::sleep(TIMEOUTS.request + Duration::from_millis(300)).await;
    assert_eq!(stub.count("items"), 1, "asked again");
    assert_eq!(stub.connections(), 1, "connected again");
}

#[tokio::test]
async fn one_of_two_readers_dropped_leaves_the_other_its_answer() {
    let stub = Stub::start().await;
    stub.stall("items");
    let (_client, alice) = signed_in(&stub, true).await;
    let library = library();
    let mut first = Box::pin(alice.items_sorted(&library, 0, 10, None, None));
    let mut second = Box::pin(alice.items_sorted(&library, 0, 10, None, None));
    tokio::select! {
        page = &mut first => panic!("a stalled page was answered: {page:?}"),
        page = &mut second => panic!("a stalled page was answered: {page:?}"),
        () = until(|| stub.count("items") == 1) => {}
    }
    drop(first);
    stub.release("items");
    let page = tokio::time::timeout(HANG, second)
        .await
        .expect("the second reader never got its page");
    assert!(page.is_ok(), "{page:?}");
    assert_eq!(stub.count("items"), 1, "the page was asked again");
    assert_eq!(stub.stopped("items"), 0, "the shared read was stopped");
}
