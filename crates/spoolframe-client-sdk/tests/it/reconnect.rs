//! The supervisor gives up on what dialling again cannot fix: a server of
//! another protocol revision, and a server that is not the one pinned. It
//! dials once more after the connection is lost, sees why, and stops with
//! the reason on the state watch, where it used to dial every 10 s for as
//! long as the app ran.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use spoolframe_client_sdk::types::{ClientCapabilities, Platform};
use spoolframe_client_sdk::{
    Client, ClientOptions, ConnectionState, Device, MemoryStorage, SdkError, StateWatch, Storage,
    StorageError,
};
use tokio::sync::Notify;

use crate::stub::Stub;

/// No test takes this long unless the SDK never stops dialling.
const HANG: Duration = Duration::from_secs(20);

/// Long enough for a supervisor that did not stop to dial again a few
/// times: its first waits are 250 ms, 500 ms and 1 s.
const SETTLE: Duration = Duration::from_secs(2);

async fn client() -> Client {
    client_on(Arc::new(MemoryStorage::default())).await
}

async fn client_on(storage: Arc<dyn Storage>) -> Client {
    let device = Device {
        name: "phone".into(),
        client_name: "sdk-reconnect-test".into(),
        client_version: "0".into(),
        platform: Platform::Ios,
        capabilities: ClientCapabilities::default(),
    };
    let options = ClientOptions {
        lan_discovery: false,
        ..ClientOptions::default()
    };
    Client::open_with_options(storage, device, options)
        .await
        .unwrap()
}

/// A client with `stub` pinned and connected, and the stub's state watch.
async fn connected(stub: &Stub) -> (Client, StateWatch) {
    let client = client().await;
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
    let state = client
        .state(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .unwrap();
    assert_eq!(state.current(), ConnectionState::Connected);
    (client, state)
}

/// Why the supervisor stopped, once it has; fails if it dials on.
async fn stopped(state: &mut StateWatch) -> SdkError {
    tokio::time::timeout(HANG, async {
        loop {
            if state.current() == ConnectionState::Disconnected
                && let Some(reason) = state.stopped()
            {
                return reason;
            }
            state.changed().await.expect("the client is open");
        }
    })
    .await
    .expect("the SDK went on dialling")
}

/// A `ServerInfo` whose server id is not one does not decode: the
/// connect is refused as a protocol error, and the connection closed
/// "not a server id", as when the SDK checked the id after decoding.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_whose_server_id_is_not_one_is_refused() {
    let stub = Stub::start().await;
    stub.answer_as_server_id("MZXW6YTBOJTG633C");
    let client = client().await;
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            stub.addrs(),
        )
        .unwrap();

    let refused = client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(refused, SdkError::Protocol(_)), "{refused:?}");
    let reasons = tokio::time::timeout(HANG, async {
        loop {
            let reasons = stub.close_reasons();
            if !reasons.is_empty() {
                return reasons;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the connection was never closed");
    assert_eq!(reasons, [b"not a server id".to_vec()]);
    client.close().await;
    stub.stop().await;
}

/// How `stub`'s first connection was closed.
async fn closed_as(stub: &Stub) -> Vec<Vec<u8>> {
    tokio::time::timeout(HANG, async {
        loop {
            let reasons = stub.close_reasons();
            if !reasons.is_empty() {
                return reasons;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the connection was never closed")
}

/// A `Hello` answer is checked as it was when its ids were text: another
/// revision first, then a key that is not the one dialled (as text: not a
/// key at all, uppercase, or base32, which iroh never printed), then a
/// server id that is not one. Each is refused as it was then, and its
/// connection closed with the same reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_hello_answer_is_refused_in_the_order_it_was() {
    async fn refused(set: impl FnOnce(&Stub)) -> (SdkError, Vec<Vec<u8>>, String) {
        let stub = Stub::start().await;
        set(&stub);
        let key = spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap();
        let client = client().await;
        client.add_address(&key, stub.addrs()).unwrap();
        let refused = client.connect(&key).await.unwrap_err();
        let reasons = closed_as(&stub).await;
        let id = stub.id();
        client.close().await;
        stub.stop().await;
        (refused, reasons, id)
    }

    // Another revision, and a server id that is not one: the revision.
    let (e, reasons, _) = refused(|stub| {
        stub.speak_protocol(spoolframe_protocol::PROTOCOL_VERSION + 1);
        stub.answer_as_server_id("MZXW6YTBOJTG633C");
    })
    .await;
    assert!(
        matches!(
            e,
            SdkError::UpdateRequired {
                server_protocol: Some(_)
            }
        ),
        "{e:?}"
    );
    assert_eq!(reasons, [b"wrong protocol revision".to_vec()]);

    // A key that is not one, and a server id that is not one: the key.
    let (e, reasons, _) = refused(|stub| {
        stub.answer_as_endpoint("not a key");
        stub.answer_as_server_id("MZXW6YTBOJTG633C");
    })
    .await;
    assert!(
        matches!(&e, SdkError::WrongServer { actual, .. } if actual == "not a key"),
        "{e:?}"
    );
    assert_eq!(reasons, [b"wrong server".to_vec()]);

    // The stub's own key, spelled otherwise: as text, not the key dialled.
    for spell in [
        |id: &str| id.to_ascii_uppercase(),
        |id: &str| {
            let key: iroh::EndpointId = id.parse().unwrap();
            data_encoding::BASE32_NOPAD.encode(key.as_bytes())
        },
    ] {
        let spelled = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let (e, reasons, id) = refused(|stub| {
            let text = spell(&stub.id());
            *spelled.lock().unwrap() = text.clone();
            stub.answer_as_endpoint(&text);
        })
        .await;
        let text = spelled.lock().unwrap().clone();
        assert_ne!(text, id);
        assert!(
            matches!(&e, SdkError::WrongServer { actual, .. } if *actual == text),
            "{e:?}"
        );
        assert_eq!(reasons, [b"wrong server".to_vec()]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_the_protocol_revision_is_not_dialled_again() {
    let stub = Stub::start().await;
    let (client, mut state) = connected(&stub).await;
    stub.refuse_hellos();
    stub.close_open_connections();

    let reason = stopped(&mut state).await;
    assert_eq!(
        reason,
        SdkError::UpdateRequired {
            server_protocol: None
        }
    );
    tokio::time::sleep(SETTLE).await;
    // The first connect, and the one redial that was refused.
    assert_eq!(stub.count("hello"), 2);
    assert_eq!(state.current(), ConnectionState::Disconnected);
    client.close().await;
    stub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_another_protocol_revision_names_it() {
    let stub = Stub::start().await;
    let (client, mut state) = connected(&stub).await;
    let newer = spoolframe_protocol::PROTOCOL_VERSION + 1;
    stub.speak_protocol(newer);
    stub.close_open_connections();

    assert_eq!(
        stopped(&mut state).await,
        SdkError::UpdateRequired {
            server_protocol: Some(newer)
        }
    );
    tokio::time::sleep(SETTLE).await;
    assert_eq!(stub.count("hello"), 2);
    client.close().await;
    stub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_answering_with_another_server_id_is_not_dialled_again() {
    let stub = Stub::start().await;
    let (client, mut state) = connected(&stub).await;
    let other = spoolframe_protocol::ServerId::from_bytes([9; 10]).to_string();
    stub.answer_as_server_id(&other);
    stub.close_open_connections();

    let reason = stopped(&mut state).await;
    assert!(
        matches!(&reason, SdkError::ServerIdChanged { now, .. } if now.as_str() == other),
        "{reason:?}"
    );
    tokio::time::sleep(SETTLE).await;
    assert_eq!(stub.count("hello"), 2);
    client.close().await;
    stub.stop().await;
}

/// The reason is the link's only while it stays stopped: a call that
/// dials and connects clears it.
#[tokio::test(flavor = "multi_thread")]
async fn a_connect_after_the_cause_is_fixed_clears_the_reason() {
    let stub = Stub::start().await;
    let (client, mut state) = connected(&stub).await;
    stub.speak_protocol(spoolframe_protocol::PROTOCOL_VERSION + 1);
    stub.close_open_connections();
    stopped(&mut state).await;

    stub.speak_protocol(spoolframe_protocol::PROTOCOL_VERSION);
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    assert_eq!(state.current(), ConnectionState::Connected);
    assert_eq!(state.stopped(), None);
    client.close().await;
    stub.stop().await;
}

/// Storage that can hold one read of the saved servers, as a slow
/// keychain would: the `n`th read from when it is armed waits for
/// `release`.
#[derive(Default)]
struct Gated {
    inner: MemoryStorage,
    /// Reads of the servers to let through before holding one.
    armed: Mutex<Option<usize>>,
    entered: Notify,
    release: Notify,
}

impl Gated {
    fn hold_read_after(&self, passing: usize) {
        *self.armed.lock() = Some(passing);
    }
}

#[async_trait]
impl Storage for Gated {
    async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.secret(key).await
    }
    async fn set_secret(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
        self.inner.set_secret(key, value).await
    }
    async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        if key == "servers" {
            let hold = {
                let mut armed = self.armed.lock();
                match *armed {
                    Some(0) => {
                        *armed = None;
                        true
                    }
                    Some(n) => {
                        *armed = Some(n - 1);
                        false
                    }
                    None => false,
                }
            };
            if hold {
                self.entered.notify_one();
                self.release.notified().await;
            }
        }
        self.inner.data(key).await
    }
    async fn set_data(&self, key: &str, value: Option<Vec<u8>>) -> Result<(), StorageError> {
        self.inner.set_data(key, value).await
    }
}

/// C2: the server is forgotten while the first dial to it is on the way.
/// The dial's connection is not kept, and nothing dials it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_forgotten_during_its_first_dial_is_not_kept_connected() {
    let stub = Stub::start().await;
    let storage = Arc::new(Gated::default());
    let client = client_on(storage.clone()).await;
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            stub.addrs(),
        )
        .unwrap();
    // `connect` reads the servers once, then the dial reads them again
    // before it dials: that read is held.
    storage.hold_read_after(1);
    let dialling = tokio::spawn({
        let (client, id) = (client.clone(), stub.id());
        async move {
            client
                .connect(&spoolframe_client_sdk::parse_server_key(&id).unwrap())
                .await
        }
    });
    tokio::time::timeout(HANG, storage.entered.notified())
        .await
        .expect("the dial never read the servers");
    client
        .forget(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    storage.release.notify_one();

    let dialled = tokio::time::timeout(HANG, dialling)
        .await
        .expect("the dial hung")
        .unwrap();
    assert!(
        matches!(dialled, Err(SdkError::UnknownServer(_))),
        "{dialled:?}"
    );
    tokio::time::sleep(SETTLE).await;
    // The one connection the dial made is closed, and no supervisor
    // dialled another.
    assert_eq!(stub.connections(), 1);
    assert_eq!(stub.open_connections(), 0);
    client.close().await;
    stub.stop().await;
}

/// The state, once `wanted` says yes to it; fails if it never comes.
async fn until(
    state: &mut StateWatch,
    wanted: impl Fn(ConnectionState) -> bool,
) -> ConnectionState {
    tokio::time::timeout(HANG, async {
        loop {
            let now = state.current();
            if wanted(now) {
                return now;
            }
            state.changed().await.expect("the client is open");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never came; still {:?}", state.current()))
}

/// The server says it is shutting down, as it does on SIGTERM, and goes:
/// the app is told the server is restarting, not only that the
/// connection was lost, and that it is connected once the server is back
/// at the same address.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_says_it_is_shutting_down_is_shown_restarting_until_it_is_back() {
    let key = iroh::SecretKey::generate();
    let stub = Stub::start_on(key.clone(), &["127.0.0.1:0".parse().unwrap()]).await;
    let addr = stub.bound()[0];
    let (client, mut state) = connected(&stub).await;

    stub.say_shutting_down().await;
    stub.stop().await;
    let shown = until(&mut state, |s| !matches!(s, ConnectionState::Connected)).await;
    assert!(
        matches!(shown, ConnectionState::ServerRestarting { .. }),
        "{shown:?}"
    );
    assert_eq!(state.stopped(), None);

    let stub = Stub::start_on(key, &[addr]).await;
    client.resume().await;
    until(&mut state, |s| s == ConnectionState::Connected).await;
    assert_eq!(state.stopped(), None);
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    client.close().await;
    stub.stop().await;
}

/// A server that does not answer its first dial is not dialled again by
/// every call: a call within the wait after a failed dial fails at once
/// with that dial's error, and the waits grow as the supervisor's do
/// (250 ms, 500 ms, 1 s…). `Client::resume` cuts the wait short.
#[tokio::test(flavor = "multi_thread")]
async fn calls_to_a_server_that_is_down_dial_it_no_more_often_than_the_backoff() {
    let stub = Stub::start().await;
    stub.freeze();
    let device = Device {
        name: "phone".into(),
        client_name: "sdk-reconnect-test".into(),
        client_version: "0".into(),
        platform: Platform::Ios,
        capabilities: ClientCapabilities::default(),
    };
    let options = ClientOptions {
        lan_discovery: false,
        timeouts: spoolframe_client_sdk::Timeouts {
            request: Duration::from_millis(300),
            ping: Duration::from_millis(300),
        },
        ..ClientOptions::default()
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

    let started = std::time::Instant::now();
    let mut calls = 0;
    while started.elapsed() < SETTLE {
        let error = client
            .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
            .await
            .unwrap_err();
        assert!(!matches!(error, SdkError::UnknownServer(_)), "{error:?}");
        calls += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Dials at about 0 s, 0.55 s and 1.35 s, each failing after 300 ms;
    // the next is due near 2.75 s. Every 50 ms, a call each time the
    // last failed would have been some 6.
    let dials = stub.connections();
    assert!(dials <= 4, "{dials} dials in {calls} calls");
    assert!(calls >= dials + 5, "{dials} dials in {calls} calls");

    // Held back right after a dial failed, until the app gives an
    // address (here the same one): then the next call dials.
    let before = stub.connections();
    while stub.connections() == before {
        let _ = client
            .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
            .await;
    }
    let dialled = stub.connections();
    let _ = client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await;
    assert_eq!(stub.connections(), dialled, "held back");
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            stub.addrs(),
        )
        .unwrap();
    let _ = client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await;
    assert_eq!(stub.connections(), dialled + 1, "dialled once asked");
    let dials = dialled + 1;

    stub.thaw();
    client.resume().await;
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap())
        .await
        .unwrap();
    assert_eq!(stub.connections(), dials + 1);
    client.close().await;
    stub.stop().await;
}

/// A playing playback on `stub`'s session, and the session.
async fn playing_on(
    client: &Client,
    stub: &Stub,
) -> (
    spoolframe_client_sdk::Session,
    spoolframe_client_sdk::ManagedPlayback,
) {
    use spoolframe_types::{MediaId, MediaKind, Namespace};
    let session = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&stub.id()).unwrap(),
            "alice",
            "correct horse",
            false,
        )
        .await
        .unwrap();
    let movie = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
    let playback = session
        .open_playback(
            &movie,
            None,
            spoolframe_client_sdk::PlaybackOptions::default(),
        )
        .await
        .unwrap();
    playback
        .set_state(spoolframe_client_sdk::PlayerState::Playing {
            pos: Duration::from_secs(5),
        })
        .unwrap();
    (session, playback)
}

/// Returns once `done` holds; fails if it never does.
async fn eventually(done: impl Fn() -> bool) {
    tokio::time::timeout(HANG, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("never came");
}

/// The server restarts (its shutdown notice, then gone) while a playback
/// plays: once it is back, the new connection's report finds the
/// playback ended, and the SDK starts it again there, under a new handle.
#[tokio::test(flavor = "multi_thread")]
async fn a_playing_playback_goes_on_once_a_restarted_server_is_back() {
    let key = iroh::SecretKey::generate();
    let stub = Stub::start_on(key.clone(), &["127.0.0.1:0".parse().unwrap()]).await;
    let addr = stub.bound()[0];
    let (client, mut state) = connected(&stub).await;
    let (_session, playback) = playing_on(&client, &stub).await;
    let first = playback.snapshot().handle;

    stub.say_shutting_down().await;
    stub.stop().await;
    until(&mut state, |s| {
        matches!(s, ConnectionState::ServerRestarting { .. })
    })
    .await;
    let stub = Stub::start_on(key, &[addr]).await;
    client.resume().await;
    eventually(|| playback.snapshot().handle != first).await;
    assert_eq!(stub.playbacks_started(), 1);
    playback.close().await.unwrap();
    client.close().await;
    stub.stop().await;
}

/// The connection drops and another comes while the server holds the
/// playback: it asks, by a report, and goes on under the same handle,
/// which an AirPlay or HTTP stream may be bound to. Nothing is started.
#[tokio::test(flavor = "multi_thread")]
async fn a_playback_the_server_still_holds_is_not_started_again_after_a_blip() {
    let stub = Stub::start().await;
    let (client, mut state) = connected(&stub).await;
    let (_session, playback) = playing_on(&client, &stub).await;
    let first = playback.snapshot().handle;
    let reports = stub.count("update_playback_progress");

    stub.close_open_connections();
    until(&mut state, |s| s != ConnectionState::Connected).await;
    until(&mut state, |s| s == ConnectionState::Connected).await;
    eventually(|| stub.count("update_playback_progress") > reports).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        (playback.snapshot().handle, stub.playbacks_started()),
        (first, 1)
    );
    playback.close().await.unwrap();
    client.close().await;
    stub.stop().await;
}
