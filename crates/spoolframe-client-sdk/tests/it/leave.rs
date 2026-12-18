//! Leaving a server (PX-47): the SDK asks the server, and only when the
//! server says it is done removes the profile on this device, and forgets
//! the server when no other profile is kept for it.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, Platform};
use spoolframe_client_sdk::{
    Client, ClientOptions, Device, MemoryStorage, SdkError, Session, Timeouts,
};

use crate::stub::Stub;

/// A client with alice signed in to `stub`, saved and pinned.
async fn signed_in(stub: &Stub) -> (Client, Session) {
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        Device {
            name: "phone".into(),
            client_name: "sdk-leave-test".into(),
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
    (client, session)
}

/// Sign alice in to a saved stub, leave it, and say what the leave
/// answered and whether the stub is still saved here.
async fn leave(refused: bool) -> (Result<(), SdkError>, bool) {
    let stub = Stub::start().await;
    if refused {
        stub.refuse_leaving();
    }
    let (client, session) = signed_in(&stub).await;
    let left = session.leave_server().await;
    let saved = client.servers().await.unwrap().iter().any(|s| {
        s.endpoint_id == spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap() && s.pinned
    });
    client.close().await;
    stub.stop().await;
    (left, saved)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_left_is_forgotten_here() {
    let (left, saved) = leave(false).await;
    left.unwrap();
    assert!(!saved);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_admin_is_refused_and_the_server_stays_saved() {
    let (left, saved) = leave(true).await;
    assert_eq!(left, Err(SdkError::LastAdmin));
    assert!(saved);
}

/// What `WhoAmI` said about leaving when the session was made, and what
/// the server says now.
async fn can_leave(refused_before: bool, refused_after: bool) -> (bool, bool) {
    let stub = Stub::start().await;
    if refused_before {
        stub.refuse_leaving();
    }
    let (client, session) = signed_in(&stub).await;
    if refused_after {
        stub.refuse_leaving();
    }
    let answer = (session.can_leave(), session.can_leave_now().await.unwrap());
    client.close().await;
    stub.stop().await;
    answer
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_admin_is_told_ahead_that_they_cannot_leave() {
    assert_eq!(can_leave(true, true).await, (false, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn anyone_else_is_told_they_can_leave() {
    assert_eq!(can_leave(false, false).await, (true, true));
}

/// A session says what `WhoAmI` said when it was made; asking again reads
/// a change since.
#[tokio::test(flavor = "multi_thread")]
async fn can_leave_is_as_of_sign_in_until_asked_again() {
    assert_eq!(can_leave(false, true).await, (true, false));
}

/// Alice and Bob both signed in to `stub` on one device (a shared TV):
/// the client, Alice's session and Bob's.
async fn two_signed_in(stub: &Stub) -> (Client, Session, Session) {
    let (client, alice) = signed_in(stub).await;
    let bob = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "bob",
            "correct horse",
            false,
        )
        .await
        .unwrap();
    (client, alice, bob)
}

/// The usernames kept for `stub` here, and whether it is still pinned.
async fn kept(client: &Client, stub: &Stub) -> (Vec<String>, bool) {
    let profiles = client
        .saved_profiles(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.username)
        .collect();
    let pinned = client.servers().await.unwrap().iter().any(|s| {
        s.endpoint_id == spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap() && s.pinned
    });
    (profiles, pinned)
}

/// C7: on a shared device, Alice leaving takes only her profile: Bob's
/// session and the server's pin stay.
#[tokio::test(flavor = "multi_thread")]
async fn one_of_two_profiles_leaving_keeps_the_other_and_the_pin() {
    let stub = Stub::start().await;
    let (client, alice, bob) = two_signed_in(&stub).await;
    alice.leave_server().await.unwrap();
    let (profiles, pinned) = kept(&client, &stub).await;
    let bob_still_works = bob.whoami().await.map(|u| u.username);
    client.close().await;
    stub.stop().await;
    assert_eq!(profiles, vec!["bob".to_owned()]);
    assert!(pinned, "the server was forgotten with Bob still on it");
    assert_eq!(bob_still_works, Ok("bob".to_owned()));
}

/// C7: the last profile kept for the server leaving forgets the server.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_profile_leaving_forgets_the_server() {
    let stub = Stub::start().await;
    let (client, alice, bob) = two_signed_in(&stub).await;
    alice.leave_server().await.unwrap();
    bob.leave_server().await.unwrap();
    let (profiles, pinned) = kept(&client, &stub).await;
    client.close().await;
    stub.stop().await;
    assert!(profiles.is_empty(), "{profiles:?} kept");
    assert!(!pinned, "the server is still pinned with no one on it");
}
