//! FD-099: playing a paired server's item from that server when this
//! device reaches it, and through the user's own server otherwise,
//! without waiting out [`DIRECT_DIAL`] on every start for a paired server
//! that does not answer.

use std::future::Future;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::SecretKey;
use spoolframe_client_sdk::types::{ClientCapabilities, MediaId, Platform};
use spoolframe_client_sdk::{
    Client, ClientOptions, ConnectionState, DIRECT_DIAL, Device, Experimental, MemoryStorage,
    PlaybackOptions, RemoteMode, RemotePlayback, Session, Timeouts,
};
use spoolframe_protocol::federation::RemoteHints;

use crate::stub::Stub;

/// No test takes this long unless something hangs.
const HANG: Duration = Duration::from_secs(60);

/// `test`, failing instead of hanging.
pub(crate) async fn within<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(HANG, test)
        .await
        .expect("the test hung")
}

/// The film paired server `server_id` shares, as the user's own server
/// names it.
pub(crate) fn film(server_id: &str) -> MediaId {
    MediaId::federated(
        &server_id.parse().unwrap(),
        &"plex:movie:1".parse().unwrap(),
    )
}

/// What the user's own server tells of the paired server `id`, known as
/// `server_id`: dialled at `addrs`, with no relays, and online to it.
pub(crate) fn hints(id: &str, server_id: &str, addrs: &[SocketAddr]) -> RemoteHints {
    RemoteHints {
        server_id: server_id.parse().unwrap(),
        endpoint_id: id.parse().unwrap(),
        addrs: addrs.iter().map(ToString::to_string).collect(),
        relays: Vec::new(),
        online: true,
    }
}

/// A UDP socket on loopback that never reads: a paired server's address
/// that takes packets and never answers, as one behind a firewall.
fn silent() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// A device of Alice's, naming federation, signed in to `home`.
pub(crate) async fn signed_in(home: &Stub) -> (Client, Session) {
    signed_in_with(home, Timeouts::default()).await
}

/// [`signed_in`], whose requests wait as `timeouts` say: a dial a start
/// stopped waiting for goes on for `timeouts.request`.
pub(crate) async fn signed_in_with(home: &Stub, timeouts: Timeouts) -> (Client, Session) {
    let options = ClientOptions {
        timeouts,
        experimental: Experimental {
            federation: true,
            ..Experimental::default()
        },
        // Off the LAN: every server is given by address.
        lan_discovery: false,
        ..ClientOptions::default()
    };
    let device = Device {
        name: "tv".into(),
        client_name: "sdk-paired-dial-test".into(),
        client_version: "0".into(),
        platform: Platform::AndroidTv,
        capabilities: ClientCapabilities::default(),
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
        .await
        .unwrap();
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&home.id()).unwrap(),
            home.addrs(),
        )
        .unwrap();
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&home.id()).unwrap())
        .await
        .unwrap();
    client
        .pin(
            &spoolframe_client_sdk::parse_server_key(&home.id()).unwrap(),
            true,
        )
        .await
        .unwrap();
    let alice = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&home.id()).unwrap(),
            "alice",
            "pw",
            false,
        )
        .await
        .unwrap();
    (client, alice)
}

/// Start `item`, and how long the start took.
async fn start(alice: &Session, item: &MediaId) -> (RemotePlayback, Duration) {
    let started = Instant::now();
    let remote = alice
        .start_remote_playback(item, None, PlaybackOptions::default())
        .await
        .unwrap();
    (remote, started.elapsed())
}

/// A paired server that never answers is dialled for [`DIRECT_DIAL`] at
/// the first start, which then plays through the user's own server; the
/// next start goes through it at once, rather than wait out the dial again
/// (sf-android measured 5.0 s on every start).
#[tokio::test]
async fn a_paired_server_that_never_answers_is_waited_for_once() {
    within(async {
        let home = Stub::start().await;
        let socket = silent();
        let origin = SecretKey::generate().public();
        let server_id = "mzxw6ytbojtg633c";
        home.pair_with(hints(
            &origin.to_string(),
            server_id,
            &[socket.local_addr().unwrap()],
        ));
        let (client, alice) = signed_in(&home).await;
        let item = film(server_id);

        let (first, took) = start(&alice, &item).await;
        assert_eq!(first.mode, RemoteMode::Proxied);
        assert!(took >= DIRECT_DIAL, "the first start dialled: {took:?}");

        let (second, took) = start(&alice, &item).await;
        assert_eq!(second.mode, RemoteMode::Proxied);
        assert!(
            took < DIRECT_DIAL / 2,
            "the second start waited on the dial again: {took:?}"
        );
        assert_eq!(home.playbacks_started(), 2, "both through the home server");
        client.close().await;
        home.stop().await;
    })
    .await;
}

/// A paired server this device reaches is played from directly, start
/// after start: nothing goes through the user's own server.
#[tokio::test]
async fn a_reachable_paired_server_is_played_from_directly() {
    within(async {
        let home = Stub::start().await;
        let paired = Stub::start().await;
        home.pair_with(hints(&paired.id(), &paired.server_id(), &paired.addrs()));
        let (client, alice) = signed_in(&home).await;
        let item = film(&paired.server_id());

        for _ in 0..2 {
            let (remote, _) = start(&alice, &item).await;
            assert_eq!(remote.mode, RemoteMode::Direct);
            assert_eq!(
                remote.session.server(),
                spoolframe_client_sdk::parse_server_key(&paired.id()).unwrap()
            );
        }
        assert_eq!(paired.playbacks_started(), 2);
        assert_eq!(home.playbacks_started(), 0);
        client.close().await;
        paired.stop().await;
        home.stop().await;
    })
    .await;
}

/// How long a dial a start stopped waiting for goes on, in these tests.
const DIAL_LIFE: Duration = Duration::from_secs(6);

/// Timeouts under which a dial goes on for [`DIAL_LIFE`].
fn short_dials() -> Timeouts {
    Timeouts {
        request: DIAL_LIFE,
        ..Timeouts::default()
    }
}

/// A paired server's key and the server id a stub made from it says.
fn paired_key() -> (SecretKey, String) {
    let key = SecretKey::generate();
    let server_id = crate::stub::server_id_for(key.public());
    (key, server_id)
}

/// A paired server not reached at first answers later (its port was
/// opened) once the first dial is over: one start that goes through the
/// user's own server at once dials it again in the background, which
/// reaches it with no other start, and the next start plays from it
/// directly.
#[tokio::test]
async fn a_paired_server_that_answers_again_is_dialled_again_in_the_background() {
    within(async {
        let home = Stub::start().await;
        let socket = silent();
        let at = socket.local_addr().unwrap();
        let (key, server_id) = paired_key();
        let origin = key.public().to_string();
        home.pair_with(hints(&origin, &server_id, &[at]));
        let (client, alice) = signed_in_with(&home, short_dials()).await;
        let item = film(&server_id);

        let began = Instant::now();
        let (first, _) = start(&alice, &item).await;
        assert_eq!(first.mode, RemoteMode::Proxied);
        // The first dial goes on for DIAL_LIFE at most: once it is over,
        // only a new dial can reach the server.
        tokio::time::sleep((began + DIAL_LIFE + Duration::from_secs(1)) - Instant::now()).await;

        // The port opens: the paired server answers there from now on.
        drop(socket);
        let paired = Stub::start_on(key, &[at]).await;
        let mut state = client
            .state(&spoolframe_client_sdk::parse_server_key(&origin).unwrap())
            .unwrap();
        let (second, took) = start(&alice, &item).await;
        assert_eq!(second.mode, RemoteMode::Proxied);
        assert!(
            took < DIRECT_DIAL / 2,
            "a proxied start waited on the dial: {took:?}"
        );

        // No more starts: the background dial alone connects.
        let mut changes = 0;
        while state.current() != ConnectionState::Connected {
            changes += 1;
            assert!(changes <= 16, "the link never connected");
            tokio::time::timeout(DIAL_LIFE * 2, state.changed())
                .await
                .expect("no background dial reached the paired server")
                .expect("the client is open");
        }
        let (third, _) = start(&alice, &item).await;
        assert_eq!(third.mode, RemoteMode::Direct);
        assert_eq!(paired.playbacks_started(), 1);
        client.close().await;
        paired.stop().await;
        home.stop().await;
    })
    .await;
}

/// A paired server not reached is dialled and waited for again once the
/// app comes back (`Client::resume`: the network may be another), and
/// once the user's own server tells of another address for it.
#[tokio::test]
async fn a_paired_server_is_waited_for_again_on_a_new_network_or_address() {
    within(async {
        let home = Stub::start().await;
        let socket = silent();
        let (key, server_id) = paired_key();
        let origin = key.public().to_string();
        home.pair_with(hints(&origin, &server_id, &[socket.local_addr().unwrap()]));
        let (client, alice) = signed_in(&home).await;
        let item = film(&server_id);

        let (_, took) = start(&alice, &item).await;
        assert!(took >= DIRECT_DIAL, "the first start dialled: {took:?}");
        let (_, took) = start(&alice, &item).await;
        assert!(took < DIRECT_DIAL / 2, "marked, not waited for: {took:?}");

        client.resume().await;
        let (resumed, took) = start(&alice, &item).await;
        assert_eq!(resumed.mode, RemoteMode::Proxied);
        assert!(
            took >= DIRECT_DIAL,
            "after resume the start dialled: {took:?}"
        );

        let elsewhere = silent();
        home.pair_with(hints(
            &origin,
            &server_id,
            &[elsewhere.local_addr().unwrap()],
        ));
        let (moved, took) = start(&alice, &item).await;
        assert_eq!(moved.mode, RemoteMode::Proxied);
        assert!(
            took >= DIRECT_DIAL,
            "at a new address the start dialled: {took:?}"
        );
        client.close().await;
        home.stop().await;
    })
    .await;
}

/// A paired server reached through its relays, not reached: a start that
/// plays through the user's own server asks for no play token it would
/// not use, and starts at once together dial it again once, with one
/// token, not one each.
#[tokio::test]
async fn starts_of_an_unreached_relayed_server_ask_for_one_token_together() {
    within(async {
        let home = Stub::start().await;
        let socket = silent();
        let (key, server_id) = paired_key();
        let mut relayed = hints(
            &key.public().to_string(),
            &server_id,
            &[socket.local_addr().unwrap()],
        );
        relayed.relays = vec!["https://relay.invalid./".into()];
        home.pair_with(relayed);
        let (client, alice) = signed_in(&home).await;
        let item = film(&server_id);

        let (first, _) = start(&alice, &item).await;
        assert_eq!(first.mode, RemoteMode::Proxied);
        assert_eq!(home.grants(), 1, "the first start's token, for its relays");

        let starts = (0..4).map(|_| start(&alice, &item));
        for (remote, took) in futures_util::future::join_all(starts).await {
            assert_eq!(remote.mode, RemoteMode::Proxied);
            assert!(took < DIRECT_DIAL / 2, "a marked start waited: {took:?}");
        }
        assert!(
            home.grants() <= 2,
            "marked starts asked for {} tokens",
            home.grants() - 1
        );
        client.close().await;
        home.stop().await;
    })
    .await;
}
