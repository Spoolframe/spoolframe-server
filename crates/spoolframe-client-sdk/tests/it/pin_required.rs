//! Asking for the PIN on this device: once the server has it on, it is
//! kept here for offline, whatever the app's call does meanwhile.

use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use spoolframe_client_sdk::types::{ClientCapabilities, Platform};
use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage, Session, Timeouts};

use crate::stub::Stub;

/// A client signed in as alice on `stub`, her profile shown.
async fn shown(stub: &Stub) -> (Client, Session) {
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        Device {
            name: "phone".into(),
            client_name: "sdk-pin-test".into(),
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
    client
        .downloads()
        .set_profile(&session.server(), &session.user().user_id);
    (client, session)
}

/// Codex review of 0.21.3: the server takes the PIN on and its
/// connection closes before the reply comes. The call fails, and the
/// profile is locked offline all the same.
#[tokio::test]
async fn a_pin_required_whose_reply_is_lost_is_kept() {
    let stub = Stub::start().await;
    let (client, session) = shown(&stub).await;
    let downloads = client.downloads();
    assert!(!downloads.profile_locked());
    stub.stall("set_pin_required");
    let requiring = tokio::spawn({
        let session = session.clone();
        async move { session.set_pin_required(None, true).await }
    });
    let sent = tokio::time::timeout(Duration::from_secs(5), async {
        while stub.count("set_pin_required") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(sent.is_ok(), "the request never reached the server");
    stub.close_open_connections();
    let required = tokio::time::timeout(Duration::from_secs(30), requiring)
        .await
        .unwrap()
        .unwrap();
    assert!(
        required.is_err() && downloads.profile_locked(),
        "{required:?}"
    );
}

/// The server refuses the PIN: nothing is asked for here either.
#[tokio::test]
async fn a_pin_required_the_server_refuses_is_not_kept() {
    let stub = Stub::start().await;
    let (client, session) = shown(&stub).await;
    stub.refuse_pin_required();
    let required = session.set_pin_required(None, true).await;
    assert!(
        matches!(
            required,
            Err(spoolframe_client_sdk::SdkError::InvalidInput(_))
        ) && !client.downloads().profile_locked(),
        "{required:?}"
    );
}

/// Codex review of 0.21.3: the app drops `set_pin_required` while the
/// server's answer is on its way, after the server turned the PIN on.
/// The profile is still locked offline here, not left open.
#[tokio::test]
async fn a_pin_required_whose_call_is_dropped_while_the_server_answers_is_kept() {
    let stub = Stub::start().await;
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        Device {
            name: "phone".into(),
            client_name: "sdk-pin-test".into(),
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
    let downloads = client.downloads();
    downloads.set_profile(&session.server(), &session.user().user_id);
    assert!(!downloads.profile_locked());
    stub.stall("set_pin_required");
    {
        let mut requiring = std::pin::pin!(session.set_pin_required(None, true));
        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            while stub.count("set_pin_required") == 0 {
                assert!((&mut requiring).now_or_never().is_none());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(sent.is_ok(), "the request never reached the server");
    }
    // The server took it on; its answer comes once the call is gone.
    stub.release("set_pin_required");
    let locked = tokio::time::timeout(Duration::from_secs(5), async {
        while !downloads.profile_locked() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(locked.is_ok(), "the profile was left open offline");
}
