//! Taking a show off Next up (feature `spoolframe:next-up-remove`)
//! through the SDK and the FFI, over the PMS of `watch::pms_with_a_show`:
//! show 100, season 1 (211, 212) and season 2 (221, 222).

use std::sync::Arc;

use spoolframe_client_ffi::SpoolSession;
use spoolframe_client_sdk::gate::NextUpRemove;
use spoolframe_client_sdk::{MemoryStorage, Session};
use spoolframe_protocol::{Feature, Features};
use spoolframe_types::{MediaId, MediaKind, Namespace};

use crate::support::{self, TestServer};

fn episode(key: u32) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key.to_string()).unwrap()
}

fn show() -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Show, "100").unwrap()
}

/// A client with the SDK's catalog cache on, pinned to `server`.
async fn with_the_catalog_cache(server: &TestServer) -> spoolframe_client_sdk::Client {
    let options = spoolframe_client_sdk::ClientOptions {
        lan_discovery: false,
        catalog_cache: Some(Default::default()),
        ..spoolframe_client_sdk::ClientOptions::default()
    };
    let device = spoolframe_client_sdk::Device {
        name: "desk".into(),
        client_name: "sdk-next-up-test".into(),
        client_version: "0".into(),
        platform: spoolframe_client_sdk::types::Platform::Linux,
        capabilities: support::mkv_capabilities(),
    };
    let client = spoolframe_client_sdk::Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        device,
        options,
    )
    .await
    .unwrap();
    let id = crate::support::key(server.server.id());
    client
        .add_address(&id, server.server.addr().ip_addrs().copied().collect())
        .unwrap();
    client.connect(&id).await.unwrap();
    client.pin(&id, true).await.unwrap();
    client
}

/// Next up as the SDK gives it, kept reads and all.
async fn next_up(session: &Session) -> Vec<MediaId> {
    let home = session.home().await.unwrap();
    home.next_up.iter().map(|item| item.id().clone()).collect()
}

async fn sign_in(server: &TestServer, client: &spoolframe_client_sdk::Client) -> Session {
    client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            "alice",
            "correct horse",
            false,
        )
        .await
        .unwrap()
}

/// Each call changes Home as the SDK reads it next: the Home it kept is
/// dropped by the call, not left to age. The SDK keeps catalog reads
/// here, and each Home read keeps the one the next call must drop.
#[tokio::test]
async fn the_sdk_removes_blocks_and_restores_a_show() {
    let (server, _pms) = crate::next_episode::server("next-up-sdk").await;
    let client = with_the_catalog_cache(&server).await;
    let alice = sign_in(&server, &client).await;
    alice.mark_watched(&episode(211)).await.unwrap();
    assert_eq!(next_up(&alice).await, [episode(212)]);
    let on = alice.feature::<NextUpRemove>().unwrap();

    on.hide_show(&show()).await.unwrap();
    assert_eq!(next_up(&alice).await, []);
    on.unhide_show(&show()).await.unwrap();
    assert_eq!(next_up(&alice).await, [episode(212)]);

    on.block_show(&show()).await.unwrap();
    assert_eq!(next_up(&alice).await, []);
    let blocked = on.blocked_shows().await.unwrap();
    assert_eq!(
        blocked.iter().map(|b| b.id.clone()).collect::<Vec<_>>(),
        [show()]
    );
    on.unblock_show(&show()).await.unwrap();
    assert_eq!(next_up(&alice).await, [episode(212)]);
    client.close().await;
    server.stop().await;
}

/// The app reaches the calls as an object got only with the feature on.
#[tokio::test]
async fn the_ffi_asks_through_the_feature() {
    let (server, _pms) = crate::next_episode::server("next-up-ffi").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = crate::sdk::client_on(&server, &storage).await;
    let alice = SpoolSession::from(sign_in(&server, &client).await);
    assert!(alice.has_feature(Feature::NextUpRemove));
    let on = alice.next_up_remove().unwrap();

    on.block_show(show()).await.unwrap();
    let blocked = on.blocked_shows().await.unwrap();
    assert_eq!(blocked.len(), 1);
    assert_eq!(
        blocked[0].show.as_ref().map(|s| s.title.as_str()),
        Some("The Show")
    );
    on.unblock_show(show()).await.unwrap();
    on.hide_show(show()).await.unwrap();
    on.unhide_show(show()).await.unwrap();
    assert_eq!(on.blocked_shows().await.unwrap(), []);
    client.close().await;
    server.stop().await;
}

/// An app that did not ask for the feature gets no object for its calls,
/// and the SDK sends nothing.
#[tokio::test]
async fn without_the_feature_there_are_no_calls() {
    let (server, _pms) = crate::next_episode::server("next-up-sdk-off").await;
    let id = crate::support::key(server.server.id());
    let client = spoolframe_client_sdk::Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        spoolframe_client_sdk::Device {
            name: "old tv".into(),
            client_name: "next-up-ffi-test".into(),
            client_version: "0".into(),
            platform: spoolframe_client_sdk::types::Platform::Tvos,
            capabilities: support::mkv_capabilities(),
        },
        spoolframe_client_sdk::ClientOptions {
            lan_discovery: false,
            features: Features::empty(),
            ..spoolframe_client_sdk::ClientOptions::default()
        },
    )
    .await
    .unwrap();
    client
        .add_address(&id, server.server.addr().ip_addrs().copied().collect())
        .unwrap();
    client.connect(&id).await.unwrap();
    client.pin(&id, true).await.unwrap();
    let alice = sign_in(&server, &client).await;

    assert!(matches!(
        alice.feature::<NextUpRemove>(),
        Err(spoolframe_client_sdk::SdkError::FeatureOff {
            feature: Feature::NextUpRemove
        })
    ));
    assert!(SpoolSession::from(alice).next_up_remove().is_none());
    client.close().await;
    server.stop().await;
}
