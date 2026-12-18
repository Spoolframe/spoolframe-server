//! Signing out is leaving "Who's watching", however the server's end of
//! the session reaches the device first.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, Platform};
use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage, Timeouts};

use crate::stub::Stub;

/// The server signs the device out (`close::SIGNED_OUT`) as its last
/// session ends, before the `Logout` is answered: the session is ended
/// here by that notice first, and the sign-out still takes the profile
/// off the device, not leaves it there without a token.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_out_the_server_s_notice_reaches_first_keeps_no_profile() {
    let stub = Stub::start().await;
    stub.sign_out_on_logout();
    let tv = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        Device {
            name: "tv".into(),
            client_name: "sdk-sign-out-test".into(),
            client_version: "0".into(),
            platform: Platform::Tvos,
            capabilities: ClientCapabilities::default(),
        },
        ClientOptions {
            timeouts: Timeouts {
                request: Duration::from_secs(5),
                ping: Duration::from_secs(1),
            },
            lan_discovery: false,
            ..ClientOptions::default()
        },
    )
    .await
    .unwrap();
    tv.add_address(
        &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
        stub.addrs(),
    )
    .unwrap();
    tv.connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    tv.pin(
        &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
        true,
    )
    .await
    .unwrap();
    let session = tv
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "alice",
            "correct horse",
            false,
        )
        .await
        .unwrap();

    session.sign_out().await.unwrap();

    let kept: Vec<_> = tv
        .saved_profiles(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.username)
        .collect();
    assert_eq!(kept, Vec::<String>::new());
    tv.close().await;
    stub.stop().await;
}
