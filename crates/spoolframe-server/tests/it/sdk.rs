//! The client SDK (P1-15) against a real server in-process. The server is
//! off the LAN here; the SDK is given its address, as a typed-in address
//! would be. Discovery is tested in `lan.rs`.

use crate::support;

use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{
    AudioCodec, CalendarDate, ClientCapabilities, Container, Delivery, Item, PersonRole,
    PlaybackState, VideoCodec,
};
use spoolframe_client_sdk::{
    ArtworkSize, AudioAction, BitmapSubtitles, Client, ConnectionPath, ConnectionState,
    ConversionDelivery, Device, MAX_READ, ManifestKind, MemoryStorage, PinProof, PlaybackAudio,
    PlaybackHandle, PlaybackOptions, PlaybackPlan, PlaybackQuality, PlayerSession, ProfileSignIn,
    SdkError, Selection, Session, SignInMethod, Storage, TopResult,
};
use spoolframe_server::admission::Admission;
use support::{
    ServerOptions, TestServer, episode, fresh_dir, library, markers, mkv_capabilities, movie,
    poster, show,
};

fn device(capabilities: ClientCapabilities) -> Device {
    Device {
        name: "living room".into(),
        client_name: "sdk-test".into(),
        client_version: "0".into(),
        platform: spoolframe_client_sdk::types::Platform::Tvos,
        capabilities,
    }
}

/// A client on `storage` that knows where `server` is.
pub(crate) async fn client_on(server: &TestServer, storage: &Arc<MemoryStorage>) -> Client {
    client_with(server, storage, mkv_capabilities()).await
}

/// [`client_on`], for a device that can play `capabilities`.
async fn client_with(
    server: &TestServer,
    storage: &Arc<MemoryStorage>,
    capabilities: ClientCapabilities,
) -> Client {
    let client = crate::support::sdk_client(storage.clone(), device(capabilities))
        .await
        .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            addrs,
        )
        .unwrap();
    pin(&client, server).await;
    client
}

/// Connect and pin, as an app does once the user has checked the
/// fingerprint (P1-21).
async fn pin(client: &Client, server: &TestServer) {
    let entry = client
        .connect(&spoolframe_client_sdk::parse_server_key(&id(server).to_string()).unwrap())
        .await
        .unwrap();
    assert!(!entry.pinned || entry.verified, "{entry:?}");
    client
        .pin(
            &spoolframe_client_sdk::parse_server_key(&id(server).to_string()).unwrap(),
            true,
        )
        .await
        .unwrap();
}

/// A server with alice and bob, and a client of it.
async fn ready(test: &str) -> (TestServer, Client, Arc<MemoryStorage>) {
    let server = TestServer::start(test).await;
    server
        .add_user("alice", "correct horse", Some("Alice"))
        .await;
    server.add_user("bob", "battery staple", None).await;
    let storage = Arc::new(MemoryStorage::default());
    let client = client_on(&server, &storage).await;
    (server, client, storage)
}

fn id(server: &TestServer) -> spoolframe_protocol::EndpointKey {
    crate::support::key(server.server.id())
}

async fn alice(server: &TestServer, client: &Client) -> Session {
    client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&id(server).to_string()).unwrap(),
            "alice",
            "correct horse",
            false,
        )
        .await
        .unwrap()
}

/// The app's watches end once it drops the client and its sessions: none
/// holds the client up, and its links close with it, so a loop over
/// `next()` sees `None`.
#[tokio::test]
async fn the_watches_end_once_the_client_is_dropped() {
    use spoolframe_client_ffi::{SpoolClient, SpoolSession};

    let (server, client, _) = ready("watches-end").await;
    let session = SpoolSession::from(alice(&server, &client).await);
    let client = SpoolClient::from(client);
    let servers = client.watch_servers();
    let banner = client.watch_server(id(&server).to_string()).unwrap();
    let own = session.watch_own_profile();
    let catalog = session.watch_catalog();
    drop((session, client));
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        (
            servers.next().await.ok(),
            // The banner may say Disconnected first.
            loop {
                if banner.next().await.is_none() {
                    break None::<()>;
                }
            },
            own.next().await.is_none(),
            catalog.next().await,
        )
    })
    .await;
    assert_eq!(ended, Ok((Some(None), None, true, None)));
    server.stop().await;
}

/// A playback's share watch ends once the app drops the playback and
/// the client: it holds up neither, so a loop over `next()` sees `None`.
#[tokio::test]
async fn a_share_watch_ends_once_the_playback_and_client_are_dropped() {
    use spoolframe_client_ffi::{SpoolClient, SpoolSession};

    let (server, client, _) = ready("share-watch-ends").await;
    server.write_media(1000);
    let session = SpoolSession::from(alice(&server, &client).await);
    let client = SpoolClient::from(client);
    let playback = session
        .open_playback(
            movie().id().clone(),
            None,
            None,
            spoolframe_client_sdk::PlaybackQuality::default(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let shares = playback.watch_share().unwrap();
    drop((playback, session, client));
    let ended = tokio::time::timeout(Duration::from_secs(10), shares.next()).await;
    assert_eq!(ended, Ok(None));
    server.stop().await;
}

/// "Who's watching" opens one profile by its username: a kept session
/// is asked of the server alone and made the foreground profile; a
/// username kept nowhere is not found.
#[tokio::test]
async fn a_profile_opens_by_its_username() {
    let (server, client, _) = ready("open-profile").await;
    alice(&server, &client).await;
    let opened = client.open_profile(&id(&server), "alice").await.unwrap();
    assert_eq!(opened.user().username, "alice");
    assert!(matches!(
        client.open_profile(&id(&server), "carol").await,
        Err(SdkError::NotFound(_))
    ));
    client.close().await;
    server.stop().await;
}

/// One server is looked up as `servers()` lists it, and its session's
/// server is that one; a server neither saved nor heard is none.
#[tokio::test]
async fn a_server_is_looked_up_as_the_list_has_it() {
    let (server, client, _) = ready("server-lookup").await;
    let alice = alice(&server, &client).await;
    let listed = client.servers().await.unwrap();
    let one = client.server(&id(&server)).await.unwrap();
    assert_eq!(
        one.as_ref(),
        listed.iter().find(|s| s.endpoint_id == id(&server))
    );
    assert_eq!(alice.server_entry().await.unwrap(), one);
    let stranger = iroh::SecretKey::generate().public().to_string();
    assert_eq!(
        client
            .server(&spoolframe_client_sdk::parse_server_key(&stranger).unwrap())
            .await
            .unwrap(),
        None
    );
    client.close().await;
    server.stop().await;
}

/// The FFI's session is equal, and hashes the same, as the same user on
/// the same server, whichever session object holds them.
#[tokio::test]
async fn a_session_equals_another_of_the_same_user_and_server() {
    use spoolframe_client_ffi::SpoolSession;
    use std::hash::{BuildHasher, RandomState};

    let (server, client, _) = ready("session-equality").await;
    let first = SpoolSession::from(alice(&server, &client).await);
    let again = SpoolSession::from(client.open_profile(&id(&server), "alice").await.unwrap());
    let bob = SpoolSession::from(
        client
            .sign_in(&id(&server), "bob", "battery staple", false)
            .await
            .unwrap(),
    );
    let hash = RandomState::new();
    assert_eq!((first == again, first == bob), (true, false));
    assert_eq!(hash.hash_one(&first), hash.hash_one(&again));
    client.close().await;
    server.stop().await;
}

/// The libraries as an app that opted in to `spoolframe:meta-libraries`
/// sees them (P9-12): each meta library's id, and its sources' ids.
fn as_meta(libraries: Vec<spoolframe_types::Library>) -> Vec<(String, Vec<String>)> {
    libraries
        .into_iter()
        .map(|l| {
            let sources = l.sources.iter().map(|s| s.id.to_string()).collect();
            (l.id.to_string(), sources)
        })
        .collect()
}

/// P9-12: the SDK leaves `spoolframe:meta-libraries` out of its Hello
/// unless the app opts in, so an app gets each library as before.
#[tokio::test]
async fn an_app_gets_each_library_unless_it_opts_in_to_meta_libraries() {
    let (server, client, _) = ready("meta-default").await;
    let alice = alice(&server, &client).await;
    assert!(!alice.has_feature(spoolframe_client_sdk::Feature::MetaLibraries));
    assert_eq!(alice.libraries().await.unwrap(), [library()]);
}

/// P9-12: an app that opts in names `spoolframe:meta-libraries`, and
/// gets the meta libraries.
#[tokio::test]
async fn an_app_that_opts_in_gets_the_meta_libraries() {
    let (server, _, _) = ready("meta-opt-in").await;
    let options = spoolframe_client_sdk::ClientOptions {
        lan_discovery: false,
        ..spoolframe_client_sdk::ClientOptions::default()
    }
    .meta_libraries();
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        device(mkv_capabilities()),
        options,
    )
    .await
    .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    pin(&client, &server).await;
    let alice = alice(&server, &client).await;
    assert!(alice.has_feature(spoolframe_client_sdk::Feature::MetaLibraries));
    assert_eq!(
        as_meta(alice.libraries().await.unwrap()),
        [("meta:movies".to_owned(), vec![library().id.to_string()])]
    );
}

#[tokio::test]
async fn sign_in_and_browse() {
    let (server, client, _) = ready("browse").await;
    let alice = alice(&server, &client).await;
    assert_eq!(alice.user().display_name, "Alice");
    assert_eq!(alice.whoami().await.unwrap().username, "alice");

    assert_eq!(alice.libraries().await.unwrap(), [library()]);
    let page = alice.items(&library().id, 0, 50).await.unwrap();
    assert!(page.items.contains(&movie()));
    let detail = alice.item(show().id()).await.unwrap();
    assert_eq!(detail.children.len(), 3);
    assert_eq!(
        alice.search(support::search("ali")).await.unwrap().top,
        Some(TopResult::Item(movie()))
    );
    client.close().await;
    server.stop().await;
}

/// An app builds its controls from what a library offers, pages it in
/// that order, and is told the rest is invalid; no feature to name.
#[tokio::test]
async fn an_app_sorts_and_filters_a_library_by_what_it_offers() {
    use spoolframe_client_sdk::types::{ItemFilter, ItemSort, SortKey, WatchedState};
    let (server, client, _) = ready("sdk-sort-filter").await;
    let alice = alice(&server, &client).await;
    let library = library().id;
    let values = alice.item_filter_values(&library).await.unwrap();
    assert_eq!(values.sorts, [SortKey::Title, SortKey::LastPlayed]);
    let unwatched = ItemFilter {
        watched: vec![WatchedState::Unwatched],
        ..ItemFilter::default()
    };
    let last = ItemSort {
        key: SortKey::LastPlayed,
        descending: true,
    };
    let page = alice
        .items_sorted(&library, 0, 50, Some(last), Some(unwatched))
        .await
        .unwrap();
    assert_eq!((page.items, page.total), (vec![movie()], 1));
    // An empty filter and no sort: the plain listing.
    let plain = alice
        .items_sorted(&library, 0, 50, None, Some(ItemFilter::default()))
        .await
        .unwrap();
    assert_eq!(
        plain.items,
        alice.items(&library, 0, 50).await.unwrap().items
    );
    let size = ItemSort {
        key: SortKey::Size,
        descending: false,
    };
    assert!(matches!(
        alice.items_sorted(&library, 0, 50, Some(size), None).await,
        Err(SdkError::InvalidInput(_))
    ));
    client.close().await;
    server.stop().await;
}

/// `session`'s connection path once a direct path is selected, or whatever it is
/// after `within`: right after a sign-in iroh may not have selected a
/// path yet.
pub(crate) async fn settled_path(session: &Session, within: Duration) -> ConnectionPath {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let path = session.connection_path();
        if matches!(
            path,
            ConnectionPath::Lan { .. } | ConnectionPath::Direct { .. }
        ) || tokio::time::Instant::now() >= deadline
        {
            return path;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An address only this network reaches: what `ConnectionPath::Lan` is.
fn on_the_lan(addr: &std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

#[tokio::test]
async fn a_session_tells_its_direct_path_as_lan_or_not() {
    let server = TestServer::start("path").await;
    server
        .add_user("alice", "correct horse", Some("Alice"))
        .await;
    // Only the server's LAN addresses. Given its public IPv6 address as
    // well, iroh may take that path first, and keeps it: a path as fast
    // as this one is good enough, and it looks for a better one only
    // once a minute.
    let lan: Vec<_> = server
        .server
        .addr()
        .ip_addrs()
        .copied()
        .filter(on_the_lan)
        .collect();
    assert!(!lan.is_empty(), "the server has no LAN address");
    let storage = Arc::new(MemoryStorage::default());
    let client = crate::support::sdk_client(storage, device(mkv_capabilities()))
        .await
        .unwrap();
    client.add_address(&id(&server), lan).unwrap();
    pin(&client, &server).await;
    let alice = alice(&server, &client).await;

    // iroh learns the server's other addresses during the handshake and
    // may still move to a public one, so which path it settles on is not
    // ours to fix: what is checked is that the path is told as what it is,
    // a LAN address as Lan and any other as Direct.
    let path = settled_path(&alice, Duration::from_secs(5)).await;
    let addr = match path {
        ConnectionPath::Lan { addr } => {
            assert!(on_the_lan(&addr), "{addr} is told as LAN but is not");
            addr
        }
        ConnectionPath::Direct { addr } => {
            assert!(
                !on_the_lan(&addr),
                "{addr} is on the LAN but told as Direct"
            );
            addr
        }
        other => panic!("no direct path within 5 s: {other:?}"),
    };
    assert!(
        server.server.addr().ip_addrs().any(|a| *a == addr),
        "{addr} is not one of the server's"
    );
    // The same, asked of the client before a profile is chosen.
    assert_eq!(
        client.connection_path(&id(&server)).unwrap(),
        alice.connection_path()
    );
    // Text that is not a key is refused where it is parsed.
    assert!(matches!(
        spoolframe_client_sdk::parse_server_key("not an endpoint"),
        Err(SdkError::UnknownServer(_))
    ));
    client.close().await;
    assert_eq!(alice.connection_path(), ConnectionPath::Unknown);
    assert_eq!(
        client.connection_path(&id(&server)).unwrap(),
        ConnectionPath::Unknown
    );
    server.stop().await;
}

#[tokio::test]
async fn wrong_password_is_invalid_credentials() {
    let (server, client, _) = ready("wrong-password").await;
    assert_eq!(
        client
            .sign_in(&id(&server), "alice", "nope", false)
            .await
            .unwrap_err(),
        SdkError::InvalidCredentials
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn two_users_share_one_connection_and_answer_as_themselves() {
    let (server, client, _) = ready("two-users").await;
    let alice = alice(&server, &client).await;
    let bob = client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    assert_eq!(alice.whoami().await.unwrap().username, "alice");
    assert_eq!(bob.whoami().await.unwrap().username, "bob");
    assert_eq!(server.server.connections().snapshot().len(), 1);

    let profiles = client.profiles(&id(&server)).await.unwrap();
    let mut names: Vec<_> = profiles.iter().map(|p| p.user().username.clone()).collect();
    names.sort();
    assert_eq!(names, ["alice", "bob"]);
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn sessions_outlive_the_app() {
    let (server, client, storage) = ready("restart-app").await;
    alice(&server, &client).await;
    client.close().await;

    let again = client_on(&server, &storage).await;
    let profiles = again.profiles(&id(&server)).await.unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].whoami().await.unwrap().username, "alice");
    again.close().await;
    server.stop().await;
}

/// Who's watching as this device keeps it: each name and how they sign
/// in.
async fn saved(client: &Client, server: &TestServer) -> Vec<(String, ProfileSignIn)> {
    client
        .saved_profiles(&spoolframe_client_sdk::parse_server_key(&id(server).to_string()).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.username, p.sign_in))
        .collect()
}

/// How each profile this device keeps last signed in.
async fn methods(client: &Client, server: &TestServer) -> Vec<(String, Option<SignInMethod>)> {
    client
        .saved_profiles(&spoolframe_client_sdk::parse_server_key(&id(server).to_string()).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.username, p.method))
        .collect()
}

/// A password sign-in is remembered past the end of its session and the
/// app: "Who's watching" can still say how alice signs in.
#[tokio::test]
async fn an_ended_profile_remembers_it_signed_in_with_a_password() {
    let (server, client, storage) = ready("method-password").await;
    alice(&server, &client).await;
    server.store.disable_user("alice").await.unwrap();
    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Password)]
    );
    assert_eq!(
        methods(&client, &server).await,
        [("alice".to_owned(), Some(SignInMethod::Password))]
    );
    client.close().await;

    let again = crate::support::sdk_client(storage.clone(), device(mkv_capabilities()))
        .await
        .unwrap();
    assert_eq!(
        methods(&again, &server).await,
        [("alice".to_owned(), Some(SignInMethod::Password))]
    );
    again.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_ended_session_keeps_its_profile_which_needs_a_sign_in() {
    let (server, client, storage) = ready("ended").await;
    let alice = alice(&server, &client).await;
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Automatic)]
    );
    server.store.disable_user("alice").await.unwrap();

    assert_eq!(
        alice.libraries().await.unwrap_err(),
        SdkError::SignInRequired
    );
    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Password)]
    );
    // The token is gone from storage; only the names are kept.
    let key = format!("sessions/{}", id(&server));
    let kept: serde_json::Value =
        serde_json::from_slice(&storage.secret(&key).await.unwrap().unwrap()).unwrap();
    assert_eq!(kept[0]["token"], serde_json::Value::Null, "{kept}");
    assert_eq!(kept[0]["display_name"], "Alice", "{kept}");
    client.close().await;
    server.stop().await;
}

/// "Who's watching" read the sessions kept just before the server signed
/// the device out (PX-10), and asks after one only once the sign-out has
/// ended it: that profile needs a password, as any ended one does, and the
/// list is not an error. Putting the token back after the sign-out makes
/// that interleaving certain.
#[tokio::test]
async fn profiles_read_across_a_sign_out_list_it_as_ended() {
    let (server, client, storage) = ready("profiles-across-sign-out").await;
    alice(&server, &client).await;
    let key = format!("sessions/{}", id(&server));
    let before = storage.secret(&key).await.unwrap();
    let mut signed_out = client.signed_out(&id(&server)).unwrap();
    server.store.disable_user("alice").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), signed_out.next())
        .await
        .expect("no sign-out within 5 s")
        .expect("the client is open");
    storage.set_secret(&key, before).await.unwrap();

    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Password)]
    );
    client.close().await;
    server.stop().await;
}

/// A session kept but already ended by a sign-out is not asked of the
/// server: with the server then gone, the trusted profiles are the only
/// call, and "Who's watching" is offline, not a list to sign in again.
#[tokio::test]
async fn a_session_ended_here_is_not_asked_so_an_unreached_server_is_offline() {
    let (server, client, storage) = ready("ended-here-offline").await;
    alice(&server, &client).await;
    let key = format!("sessions/{}", id(&server));
    let before = storage.secret(&key).await.unwrap();
    let mut signed_out = client.signed_out(&id(&server)).unwrap();
    server.store.disable_user("alice").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), signed_out.next())
        .await
        .expect("no sign-out within 5 s")
        .expect("the client is open");
    storage.set_secret(&key, before).await.unwrap();
    let endpoint = id(&server);
    server.stop().await;

    let watching = client
        .whos_watching(&spoolframe_client_sdk::parse_server_key(&endpoint.to_string()).unwrap())
        .await
        .unwrap();
    assert!(watching.offline, "{watching:?}");
    client.close().await;
}

#[tokio::test]
async fn signing_in_again_makes_an_ended_profile_automatic() {
    let (server, client, _) = ready("ended-again").await;
    alice(&server, &client).await;
    server.store.disable_user("alice").await.unwrap();
    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    server.store.enable_user("alice").await.unwrap();
    alice(&server, &client).await;
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Automatic)]
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_stale_profile_is_kept_for_a_password_and_out_of_the_sessions() {
    let (server, client, _) = ready("stale-profile").await;
    alice(&server, &client).await;
    client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    server.store.disable_user("bob").await.unwrap();
    let profiles = client.profiles(&id(&server)).await.unwrap();
    let names: Vec<_> = profiles.iter().map(|p| p.user().username.clone()).collect();
    assert_eq!(names, ["alice"]);
    assert_eq!(
        saved(&client, &server).await,
        [
            ("alice".to_owned(), ProfileSignIn::Automatic),
            ("bob".to_owned(), ProfileSignIn::Password),
        ]
    );
    client.forget_profile(&id(&server), "bob").await.unwrap();
    assert_eq!(
        saved(&client, &server).await,
        [("alice".to_owned(), ProfileSignIn::Automatic)]
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn saved_profiles_are_read_without_the_server() {
    let (server, client, storage) = ready("saved-offline").await;
    let key = id(&server);
    alice(&server, &client).await;
    client.close().await;
    server.stop().await;
    let again = crate::support::sdk_client(storage.clone(), device(mkv_capabilities()))
        .await
        .unwrap();
    let profiles = again
        .saved_profiles(&spoolframe_client_sdk::parse_server_key(&key.to_string()).unwrap())
        .await
        .unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].display_name, "Alice");
    assert_eq!(profiles[0].sign_in, ProfileSignIn::Automatic);
    again.close().await;
}

#[tokio::test]
async fn sign_out_ends_the_session_here_and_there() {
    let (server, client, _) = ready("sign-out").await;
    let alice = alice(&server, &client).await;
    alice.sign_out().await.unwrap();
    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    // Signing out is leaving: the profile goes too.
    assert!(saved(&client, &server).await.is_empty());
    assert_eq!(alice.whoami().await.unwrap_err(), SdkError::SignInRequired);
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_movie_plays_through_range_reads() {
    let (server, client, _) = ready("play").await;
    let file = server.write_media(3 << 20);
    let alice = alice(&server, &client).await;
    let playback = alice
        .start_playback(movie().id(), Some(Selection::default()))
        .await
        .unwrap();
    assert_eq!(playback.size, file.len() as u64);
    let mut read = Vec::new();
    while (read.len() as u64) < playback.size {
        let bytes = alice
            .read(&playback.handle, read.len() as u64, 1 << 20)
            .await
            .unwrap();
        assert!(!bytes.is_empty());
        read.extend(bytes);
    }
    assert_eq!(read, file);
    assert!(
        alice
            .read(&playback.handle, playback.size, 10)
            .await
            .unwrap()
            .is_empty()
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_episode_s_markers_come_with_its_details_and_its_playback() {
    let (server, first, _) = ready("markers").await;
    first.close().await;
    server.write_episode("15");
    // A device that plays the episode's file (h264) as it is.
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    let client = client_with(&server, &Arc::default(), capabilities).await;
    let alice = alice(&server, &client).await;
    let with_markers = episode("15", "14", 2, 1);
    assert_eq!(
        alice.item(with_markers.id()).await.unwrap().markers,
        markers()
    );
    let playback = alice.start_playback(with_markers.id(), None).await.unwrap();
    assert_eq!(playback.markers, markers());
    client.close().await;
    server.stop().await;
}

/// The screen the app said ([`Client::set_display`]) goes with a plan
/// that names none: the episode's 1080p is over a 240p screen.
#[tokio::test]
async fn a_plan_goes_by_the_screen_the_app_said() {
    let (server, first, _) = ready("display").await;
    first.close().await;
    server.write_episode("15");
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    let client = client_with(&server, &Arc::default(), capabilities).await;
    let alice = alice(&server, &client).await;
    let id = episode("15", "14", 2, 1).id().clone();
    // This server has no encoder, so a plan over the screen is
    // Unsupported, not Converted: the reason is what shows the screen.
    let over_the_screen = |plan: &PlaybackPlan| match plan {
        PlaybackPlan::Converted { reasons, .. } | PlaybackPlan::Unsupported { reasons } => reasons
            .iter()
            .any(|r| r == "video: 1080p, the client shows 240p"),
        _ => false,
    };
    let before = alice.playback_plan(&id, None).await.unwrap();
    client.set_display(Some(spoolframe_types::DisplayCapabilities {
        height: Some(240),
        ..Default::default()
    }));
    let after = alice.playback_plan(&id, None).await.unwrap();
    assert_eq!(
        (over_the_screen(&before.plan), over_the_screen(&after.plan)),
        (false, true)
    );
    client.close().await;
    server.stop().await;
}

/// A display given at the start holds for the life of that playback:
/// a 240p screen said since does not re-plan it down on a subtitle
/// change.
#[tokio::test]
async fn a_playback_s_own_display_holds_over_the_screen_said_since() {
    let (server, first, _) = ready("display-held").await;
    first.close().await;
    server.write_episode("15");
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    let client = client_with(&server, &Arc::default(), capabilities).await;
    let alice = alice(&server, &client).await;
    let id = episode("15", "14", 2, 1).id().clone();
    let playback = alice
        .open_playback(
            &id,
            None,
            PlaybackOptions {
                display: Some(spoolframe_types::DisplayCapabilities::default()),
                ..PlaybackOptions::default()
            },
        )
        .await
        .unwrap();
    client.set_display(Some(spoolframe_types::DisplayCapabilities {
        height: Some(240),
        ..Default::default()
    }));
    let changed = playback
        .change_subtitle(None, BitmapSubtitles::Auto, Duration::ZERO)
        .await
        .map(|p| matches!(p.plan, PlaybackPlan::Direct { .. }));
    assert_eq!(changed.ok(), Some(true));
    client.close().await;
    server.stop().await;
}

/// The file's own length, as probed (the episode's file is 1309.472 s),
/// over the catalog's (2640 s): what the player plays.
#[tokio::test]
async fn a_playback_says_its_file_s_running_time() {
    let (server, first, _) = ready("duration").await;
    first.close().await;
    server.write_episode("15");
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    let client = client_with(&server, &Arc::default(), capabilities).await;
    let alice = alice(&server, &client).await;
    let id = episode("15", "14", 2, 1).id().clone();
    let playback = alice.start_playback(&id, None).await.unwrap();
    assert_eq!(playback.duration, Some(Duration::from_millis(1_309_472)));
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_item_without_markers_has_none_and_plays() {
    let (server, client, _) = ready("no-markers").await;
    server.write_media(1 << 10);
    let alice = alice(&server, &client).await;
    assert!(alice.item(movie().id()).await.unwrap().markers.is_empty());
    let playback = alice
        .start_playback(movie().id(), Some(Selection::default()))
        .await
        .unwrap();
    assert!(playback.markers.is_empty());
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_device_that_cannot_play_is_told_why() {
    let server = TestServer::start("cannot-play").await;
    server.write_media(1000);
    server.add_user("alice", "correct horse", None).await;
    let storage = Arc::new(MemoryStorage::default());
    let client = crate::support::sdk_client(storage, device(ClientCapabilities::default()))
        .await
        .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    pin(&client, &server).await;
    let alice = alice(&server, &client).await;
    assert!(matches!(
        alice
            .start_playback(movie().id(), Some(Selection::default()))
            .await,
        Err(SdkError::CannotPlay { .. })
    ));
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn artwork_comes_at_the_asked_size() {
    let (server, client, _) = ready("artwork").await;
    let alice = alice(&server, &client).await;
    let bytes = alice.artwork(&poster(), ArtworkSize::Small).await.unwrap();
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 320);
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn progress_shows_on_home_and_in_items() {
    let (server, client, _) = ready("progress").await;
    let alice = alice(&server, &client).await;
    server.write_media(1000);
    let playback = alice
        .start_playback(movie().id(), Some(Default::default()))
        .await
        .unwrap();
    alice
        .update_progress(&playback.handle, Duration::from_secs(600))
        .await
        .unwrap();
    let home = alice.home().await.unwrap();
    assert_eq!(home.continue_watching.len(), 1);
    assert_eq!(home.continue_watching[0].id(), movie().id());

    let watched = episode("12", "11", 1, 1);
    alice.mark_watched(watched.id()).await.unwrap();
    let Item::Episode(e) = alice.item(watched.id()).await.unwrap().item else {
        panic!("not an episode");
    };
    assert!(matches!(e.playback, PlaybackState { watched: true, .. }));
    alice.mark_unwatched(watched.id()).await.unwrap();

    // "Remove from Continue watching", then "Undo" (P1-22).
    alice.hide_from_continue(movie().id()).await.unwrap();
    assert!(alice.home().await.unwrap().continue_watching.is_empty());
    alice.unhide_from_continue(movie().id()).await.unwrap();
    assert_eq!(alice.home().await.unwrap().continue_watching.len(), 1);
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_unknown_server_is_refused_without_dialling() {
    let storage = Arc::new(MemoryStorage::default());
    let client = crate::support::sdk_client(storage, device(ClientCapabilities::default()))
        .await
        .unwrap();
    let stranger = iroh::SecretKey::generate().public().to_string();
    assert!(matches!(
        client
            .connect(&spoolframe_client_sdk::parse_server_key(&stranger).unwrap())
            .await,
        Err(SdkError::UnknownServer(_))
    ));
    client.close().await;
}

#[tokio::test]
async fn after_a_server_restart_the_same_sessions_work() {
    let (server, client, _) = ready("restart-server").await;
    let alice = alice(&server, &client).await;
    let mut state = client.state(&id(&server)).unwrap();
    assert_eq!(state.current(), ConnectionState::Connected);
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(s) = state.changed().await {
            seen.push(s);
            if s == ConnectionState::Connected {
                break;
            }
        }
        seen
    });

    let server = server.restart().await;
    // Its new address, as a LAN record or a new lease would bring it. A
    // dial already under way to the old port can only time out (10 s),
    // and the next one finds the new address: so wait for the reconnect
    // rather than make a call that waits at most as long.
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(30), seen)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alice.libraries().await.unwrap(), [library()]);
    // The server said it was shutting down before it went.
    assert!(
        matches!(seen[0], ConnectionState::ServerRestarting { attempt: 1 }),
        "{seen:?}"
    );
    assert_eq!(seen.last(), Some(&ConnectionState::Connected));
    client.close().await;
    server.stop().await;
}

/// The handle of `playback` once it is not `old`, within 30 s.
async fn handle_after(
    playback: &spoolframe_client_sdk::ManagedPlayback,
    old: &PlaybackHandle,
) -> PlaybackHandle {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let now = playback.snapshot().handle;
            if &now != old {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a new handle")
}

/// A playback playing as the server restarts goes on once it is back:
/// the new connection's report finds the playback ended, and the SDK
/// resumes it under a new handle, which reads.
#[tokio::test]
async fn a_playing_playback_goes_on_once_a_restarted_server_is_back() {
    let (server, client, _) = ready("restart-playback").await;
    let alice = alice(&server, &client).await;
    server.write_media(1000);
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let first = playback.snapshot().handle;
    playback
        .set_state(spoolframe_client_sdk::PlayerState::Playing {
            pos: Duration::from_secs(5),
        })
        .unwrap();

    let server = server.restart().await;
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    handle_after(&playback, &first).await;
    assert_eq!(playback.read(0, 1).await.map(|b| b.len()), Ok(1));
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// The connection goes and another comes while the server holds the
/// playback (here the client's link is replaced, as new addresses do):
/// the playback asks, and goes on under the same handle, which an
/// AirPlay or HTTP stream may be bound to.
#[tokio::test]
async fn a_playback_the_server_still_holds_keeps_its_handle_on_a_new_connection() {
    let (server, client, _) = ready("blip-playback").await;
    let alice = alice(&server, &client).await;
    server.write_media(1000);
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let first = playback.snapshot().handle;
    playback
        .set_state(spoolframe_client_sdk::PlayerState::Playing {
            pos: Duration::from_secs(5),
        })
        .unwrap();
    let mut state = client.state(&id(&server)).unwrap();

    let addrs = server.server.addr().ip_addrs().copied().collect();
    client
        .set_server_addresses(&id(&server), addrs)
        .await
        .unwrap();
    // A call dials the new link; the playback follows it.
    alice.libraries().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(1), state.changed()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(playback.snapshot().handle, first);
    assert_eq!(playback.read(0, 1).await.map(|b| b.len()), Ok(1));
    assert_eq!(playback.snapshot().handle, first);
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_server_that_stays_away_is_unreachable_within_the_bound() {
    let (server, client, _) = ready("server-gone").await;
    let alice = alice(&server, &client).await;
    server.stop().await;
    let started = std::time::Instant::now();
    assert!(matches!(
        alice.libraries().await,
        Err(SdkError::Unreachable(_))
    ));
    // The wait for a reconnect, and a dial that may be under way.
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );
    // It said it was shutting down; a call waits no longer for that.
    assert!(matches!(
        client.state(&alice.server()).unwrap().current(),
        ConnectionState::ServerRestarting { .. }
    ));
    client.close().await;
}

#[tokio::test]
async fn track_preferences_round_trip_and_choose() {
    use spoolframe_client_sdk::TrackReason;
    use spoolframe_client_sdk::types::{
        BitmapPreference, MediaId, MediaKind, Namespace, SubtitleMode,
    };

    let (server, client, _) = ready("track-preferences").await;
    server.write_episode("12");
    let alice = alice(&server, &client).await;
    let read = alice.track_preferences().await.unwrap();
    assert!(!read.ocr_offered, "this server has no text recognition");
    let mut preferences = read.preferences;
    preferences.subtitles.mode = SubtitleMode::Off;
    preferences.subtitles.bitmap = Some(BitmapPreference::Pictures);
    alice.set_track_preferences(&preferences).await.unwrap();
    assert_eq!(
        alice.track_preferences().await.unwrap().preferences,
        preferences
    );

    let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "12").unwrap();
    let plan = alice.playback_plan(&episode, None).await.unwrap();
    let chosen = plan.chosen.unwrap();
    assert_eq!(chosen.selection.audio, Some(2));
    assert_eq!(chosen.subtitle, TrackReason::NotWanted);
    client.close().await;
    server.stop().await;
}

/// The subtitle search's two preferences change alone: the others come
/// back as they were.
#[tokio::test]
async fn the_subtitle_search_preferences_change_alone() {
    use spoolframe_client_sdk::types::{
        BitmapPreference, ForcedPreference, SdhPreference, SubtitleMode,
    };

    let (server, client, _) = ready("subtitle-search-preferences").await;
    let alice = alice(&server, &client).await;
    let mut preferences = alice.track_preferences().await.unwrap().preferences;
    preferences.audio.languages = vec!["jpn".into()];
    preferences.subtitles.mode = SubtitleMode::Always;
    preferences.subtitles.languages = vec!["eng".into()];
    preferences.subtitles.bitmap = Some(BitmapPreference::Pictures);
    alice.set_track_preferences(&preferences).await.unwrap();

    alice
        .set_subtitle_search(SdhPreference::Only, ForcedPreference::Avoid)
        .await
        .unwrap();
    preferences.subtitles.sdh = SdhPreference::Only;
    preferences.subtitles.forced = ForcedPreference::Avoid;
    assert_eq!(
        alice.track_preferences().await.unwrap().preferences,
        preferences
    );
    client.close().await;
    server.stop().await;
}

/// The picture-subtitle preference changes alone: the others come back as
/// they were.
#[tokio::test]
async fn the_picture_subtitle_preference_changes_alone() {
    use spoolframe_client_sdk::types::{BitmapPreference, SdhPreference, SubtitleMode};

    let (server, client, _) = ready("picture-subtitle-preference").await;
    let alice = alice(&server, &client).await;
    let mut preferences = alice.track_preferences().await.unwrap().preferences;
    preferences.audio.languages = vec!["jpn".into()];
    preferences.subtitles.mode = SubtitleMode::Always;
    preferences.subtitles.sdh = SdhPreference::Only;
    preferences.subtitles.bitmap = Some(BitmapPreference::Pictures);
    alice.set_track_preferences(&preferences).await.unwrap();

    alice
        .set_picture_subtitles(Some(BitmapPreference::IfNotSupported))
        .await
        .unwrap();
    preferences.subtitles.bitmap = Some(BitmapPreference::IfNotSupported);
    assert_eq!(
        alice.track_preferences().await.unwrap().preferences,
        preferences
    );
    // Back to the server's mode.
    alice.set_picture_subtitles(None).await.unwrap();
    preferences.subtitles.bitmap = None;
    assert_eq!(
        alice.track_preferences().await.unwrap().preferences,
        preferences
    );
    client.close().await;
    server.stop().await;
}

/// A server converting a real file, and alice signed in on a device with
/// `capabilities`.
async fn converting(
    test: &str,
    capabilities: ClientCapabilities,
    ocr: bool,
) -> (TestServer, Client, Session) {
    let server = TestServer::start_with(
        support::fresh_dir(test).await,
        support::ServerOptions {
            real_media: true,
            ocr,
            ..support::ServerOptions::default()
        },
    )
    .await;
    server.generate_media(12, "libx264", "ac3");
    server.add_user("alice", "correct horse", None).await;
    let storage = Arc::new(MemoryStorage::default());
    let client = crate::support::sdk_client(storage, device(capabilities))
        .await
        .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    pin(&client, &server).await;
    let alice = client
        .sign_in(&id(&server), "alice", "correct horse", false)
        .await
        .unwrap();
    (server, client, alice)
}

/// Every byte of `epoch`'s output, read as a player would.
async fn read_all(alice: &Session, handle: &PlaybackHandle, epoch: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let chunk = alice
            .read_chunk(handle, epoch, bytes.len() as u64, MAX_READ)
            .await
            .unwrap();
        assert_eq!(chunk.epoch, epoch);
        bytes.extend(chunk.bytes);
        if chunk.complete && bytes.len() as u64 == chunk.size {
            return bytes;
        }
    }
}

#[tokio::test]
async fn a_converted_playback_reads_to_complete_and_seeks() {
    let (server, client, alice) =
        converting("sdk-converted", support::progressive_capabilities(), false).await;
    let playback = alice
        .start_playback_with(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    assert!(
        matches!(playback.plan, PlaybackPlan::Converted { .. }),
        "{:?}",
        playback.plan
    );
    assert_eq!(playback.epoch, 0);
    let whole = read_all(&alice, &playback.handle, 0).await;
    assert!(whole.len() > 10_000, "{} bytes", whole.len());

    let epoch = alice
        .seek_playback(&playback.handle, Duration::from_secs(6))
        .await
        .unwrap();
    assert_eq!(epoch, 1);
    assert_eq!(
        alice.read_chunk(&playback.handle, 0, 0, 1024).await,
        Err(SdkError::PlaybackRestarted { epoch: 1 })
    );
    let rest = read_all(&alice, &playback.handle, 1).await;
    assert!(
        rest.len() < whole.len(),
        "{} of {}",
        rest.len(),
        whole.len()
    );

    alice.stop_playback(&playback.handle).await.unwrap();
    assert_eq!(
        alice.read_chunk(&playback.handle, 1, 0, 1024).await,
        Err(SdkError::PlaybackExpired)
    );
    client.close().await;
    server.stop().await;
}

/// A device that takes both ways of a conversion, in `order`, and not
/// the AC-3 sound of the film (H.264 in Matroska): every play of it is
/// converted.
fn takes_both(order: [Delivery; 2]) -> ClientCapabilities {
    ClientCapabilities {
        containers: [Container::Mp4, Container::MpegTs, Container::Matroska].into(),
        delivery: order.into(),
        ..support::hls_capabilities()
    }
}

/// The way `playback` is converted; `None` if it plays the file.
fn converted_by(plan: &PlaybackPlan) -> Option<Delivery> {
    match plan {
        PlaybackPlan::Converted { delivery, .. } => Some(*delivery),
        _ => None,
    }
}

fn delivering(delivery: ConversionDelivery) -> PlaybackOptions {
    PlaybackOptions {
        delivery: Some(delivery),
        ..PlaybackOptions::default()
    }
}

/// Hello lists HLS first; the viewer's setting takes progressive, and
/// its bytes are there to read.
#[tokio::test]
async fn a_play_may_take_the_way_hello_lists_second_progressive() {
    let (server, client, alice) = converting(
        "sdk-delivery-progressive",
        takes_both([Delivery::Hls, Delivery::Progressive]),
        false,
    )
    .await;
    let playback = alice
        .start_playback_with(
            movie().id(),
            None,
            delivering(ConversionDelivery::Progressive),
        )
        .await
        .unwrap();
    assert_eq!(
        converted_by(&playback.plan),
        Some(Delivery::Progressive),
        "{:?}",
        playback.plan
    );
    assert!(
        !read_all(&alice, &playback.handle, playback.epoch)
            .await
            .is_empty()
    );
    client.close().await;
    server.stop().await;
}

/// And the other way about: Hello lists progressive first, the setting
/// takes HLS.
#[tokio::test]
async fn a_play_may_take_the_way_hello_lists_second_hls() {
    let (server, client, alice) = converting(
        "sdk-delivery-hls",
        takes_both([Delivery::Progressive, Delivery::Hls]),
        false,
    )
    .await;
    let playback = alice
        .start_playback_with(movie().id(), None, delivering(ConversionDelivery::Hls))
        .await
        .unwrap();
    assert_eq!(
        converted_by(&playback.plan),
        Some(Delivery::Hls),
        "{:?}",
        playback.plan
    );
    client.close().await;
    server.stop().await;
}

/// The setting is about conversions alone: a device that plays the film
/// plays it, since the rest of what Hello said goes with the setting,
/// and the conversion a quality then forces follows the setting, as does
/// the re-plan a track change makes after it.
#[tokio::test]
async fn a_delivery_changes_no_direct_play_and_outlives_re_plans() {
    let (server, client, alice) = converting(
        "sdk-delivery-replan",
        ClientCapabilities {
            audio: [AudioCodec::Aac, AudioCodec::Ac3].into(),
            containers: [Container::Matroska, Container::Mp4].into(),
            delivery: vec![Delivery::Range, Delivery::Hls, Delivery::Progressive],
            ..support::hls_capabilities()
        },
        false,
    )
    .await;
    let playback = alice
        .open_playback(
            movie().id(),
            None,
            PlaybackOptions {
                quality: PlaybackQuality::Original,
                ..delivering(ConversionDelivery::Progressive)
            },
        )
        .await
        .unwrap();
    let plan = playback.snapshot().plan;
    assert!(matches!(plan, PlaybackPlan::Direct { .. }), "{plan:?}");
    let changed = playback
        .change_quality(PlaybackQuality::Bitrate(200_000), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        converted_by(&changed.plan),
        Some(Delivery::Progressive),
        "{:?}",
        changed.plan
    );
    let changed = playback
        .change_subtitle(None, BitmapSubtitles::Auto, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        converted_by(&changed.plan),
        Some(Delivery::Progressive),
        "{:?}",
        changed.plan
    );
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// Every way an app opens a play takes it: what it opens with, what it
/// opens next and a player opened on the session.
#[tokio::test]
async fn every_way_of_opening_takes_the_delivery() {
    let (server, client, alice) = converting(
        "sdk-delivery-opens",
        takes_both([Delivery::Hls, Delivery::Progressive]),
        false,
    )
    .await;
    let options = delivering(ConversionDelivery::Progressive);
    let player = PlayerSession::for_session(alice.clone());
    let playing = player
        .start(movie().id().clone(), None, options.clone())
        .await
        .unwrap();
    let plan = playing.snapshot().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    let next = alice
        .open_playback_next(movie().id(), &playing, None, options.clone())
        .await
        .unwrap();
    let plan = next.snapshot().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    next.close().await.unwrap();
    player.end().await;
    let any = alice
        .open_any_playback(movie().id(), None, options)
        .await
        .unwrap();
    let plan = any.snapshot().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    any.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// As an app reaches it: the FFI's `delivery`, on its opening call and
/// through a change of quality there.
#[tokio::test]
async fn the_ffi_s_delivery_reaches_the_plan() {
    use spoolframe_client_ffi::SpoolSession;

    let (server, client, alice) = converting(
        "sdk-delivery-ffi",
        takes_both([Delivery::Hls, Delivery::Progressive]),
        false,
    )
    .await;
    let session = SpoolSession::from(alice);
    let opened = session
        .open_playback(
            movie().id().clone(),
            None,
            None,
            PlaybackQuality::Auto,
            None,
            Some(ConversionDelivery::Progressive),
            None,
            None,
        )
        .await
        .unwrap();
    let plan = opened.info().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    let changed = opened
        .clone()
        .change_quality(PlaybackQuality::Bitrate(200_000), Duration::ZERO)
        .await
        .unwrap();
    let plan = changed.map_or_else(|| opened.info().plan, |start| start.plan);
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    drop((opened, session));
    client.close().await;
    server.stop().await;
}

/// As an app reaches it: the FFI's `audio`, with `delivery`, on its
/// opening call, through a change of quality there, and on a URL player's
/// `play`.
#[tokio::test]
async fn the_ffi_s_audio_reaches_the_plan() {
    use spoolframe_client_ffi::SpoolSession;
    use spoolframe_client_ffi::values::AudioOutput;

    let (server, client, alice) = converting(
        "sdk-audio-ffi",
        sounding(&[AudioCodec::Aac, AudioCodec::Ac3]),
        false,
    )
    .await;
    let session = SpoolSession::from(alice);
    let audio = || AudioOutput {
        codecs: vec![AudioCodec::Aac],
        max_channels: None,
    };
    let opened = session
        .open_playback(
            movie().id().clone(),
            None,
            None,
            PlaybackQuality::Original,
            None,
            Some(ConversionDelivery::Progressive),
            Some(audio()),
            None,
        )
        .await
        .unwrap();
    let plan = opened.info().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    let changed = opened
        .clone()
        .change_quality(PlaybackQuality::Bitrate(200_000), Duration::ZERO)
        .await
        .unwrap();
    let plan = changed.map_or_else(|| opened.info().plan, |start| start.plan);
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    let played = session
        .play(
            movie().id().clone(),
            None,
            None,
            PlaybackQuality::Original,
            None,
            None,
            Some(audio()),
            None,
        )
        .await
        .unwrap();
    let plan = played.info().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    drop((opened, played, session));
    client.close().await;
    server.stop().await;
}

/// A device whose Hello lists `audio`, for the film (H.264 and AC-3 in
/// Matroska): the rest of the film it takes, so sound alone decides.
fn sounding(audio: &[AudioCodec]) -> ClientCapabilities {
    ClientCapabilities {
        audio: audio.iter().copied().collect(),
        containers: [Container::Matroska, Container::Mp4, Container::MpegTs].into(),
        delivery: vec![Delivery::Range, Delivery::Hls, Delivery::Progressive],
        ..support::hls_capabilities()
    }
}

/// A play of the file as it is, whatever the link, with `audio`.
fn original_with(audio: &[AudioCodec]) -> PlaybackOptions {
    PlaybackOptions {
        quality: PlaybackQuality::Original,
        audio: Some(PlaybackAudio {
            codecs: audio.iter().copied().collect(),
            max_channels: None,
        }),
        ..PlaybackOptions::default()
    }
}

fn original() -> PlaybackOptions {
    PlaybackOptions {
        quality: PlaybackQuality::Original,
        ..PlaybackOptions::default()
    }
}

/// What a conversion does to the sound; `None` if it plays the file.
fn converted_audio(plan: &PlaybackPlan) -> Option<AudioAction> {
    match plan {
        PlaybackPlan::Converted { audio, .. } => audio.map(|a| a.action),
        _ => None,
    }
}

fn encodes(plan: &PlaybackPlan, wanted: AudioCodec) -> bool {
    matches!(converted_audio(plan), Some(AudioAction::Encode { codec, .. }) if codec == wanted)
}

fn copies(plan: &PlaybackPlan, wanted: AudioCodec) -> bool {
    matches!(converted_audio(plan), Some(AudioAction::Copy { codec }) if codec == wanted)
}

/// Passthrough off: Hello lists AC-3, the receiver path that took it is
/// not in use, and the play's list leaves it out. What Hello says would
/// play as it is, with sound the player can't render.
#[tokio::test]
async fn a_play_s_list_drops_a_codec_and_the_plan_encodes_it() {
    let (server, client, alice) = converting(
        "sdk-audio-drop",
        sounding(&[AudioCodec::Aac, AudioCodec::Ac3]),
        false,
    )
    .await;
    let as_hello = alice
        .open_playback(movie().id(), None, original())
        .await
        .unwrap();
    let plan = as_hello.snapshot().plan;
    assert!(matches!(plan, PlaybackPlan::Direct { .. }), "{plan:?}");
    as_hello.close().await.unwrap();

    let playback = alice
        .open_playback(movie().id(), None, original_with(&[AudioCodec::Aac]))
        .await
        .unwrap();
    let plan = playback.snapshot().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// Passthrough on: Hello has no AC-3, the receiver does, and the play's
/// list adds it. The file plays as it is, and a conversion a quality
/// forces copies the sound.
#[tokio::test]
async fn a_play_s_list_adds_a_codec_and_it_is_copied() {
    let (server, client, alice) =
        converting("sdk-audio-add", sounding(&[AudioCodec::Aac]), false).await;
    let as_hello = alice
        .open_playback(movie().id(), None, original())
        .await
        .unwrap();
    let plan = as_hello.snapshot().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    as_hello.close().await.unwrap();

    let playback = alice
        .open_playback(
            movie().id(),
            None,
            original_with(&[AudioCodec::Aac, AudioCodec::Ac3]),
        )
        .await
        .unwrap();
    let plan = playback.snapshot().plan;
    assert!(matches!(plan, PlaybackPlan::Direct { .. }), "{plan:?}");
    let changed = playback
        .change_quality(PlaybackQuality::Bitrate(200_000), Duration::ZERO)
        .await
        .unwrap();
    assert!(copies(&changed.plan, AudioCodec::Ac3), "{:?}", changed.plan);
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// The list is the play's, not the plan's: a change of quality and of
/// subtitle plan by it, and Hello's AC-3 stays out.
#[tokio::test]
async fn a_play_s_list_outlives_re_plans() {
    let (server, client, alice) = converting(
        "sdk-audio-replan",
        sounding(&[AudioCodec::Aac, AudioCodec::Ac3]),
        false,
    )
    .await;
    let playback = alice
        .open_playback(movie().id(), None, original_with(&[AudioCodec::Aac]))
        .await
        .unwrap();
    let changed = playback
        .change_quality(PlaybackQuality::Bitrate(200_000), Duration::ZERO)
        .await
        .unwrap();
    assert!(
        encodes(&changed.plan, AudioCodec::Aac),
        "{:?}",
        changed.plan
    );
    let changed = playback
        .change_subtitle(None, BitmapSubtitles::Auto, Duration::ZERO)
        .await
        .unwrap();
    assert!(
        encodes(&changed.plan, AudioCodec::Aac),
        "{:?}",
        changed.plan
    );
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// One capabilities object: the way of converting and the sound both
/// reach the plan.
#[tokio::test]
async fn a_play_s_list_combines_with_a_delivery() {
    let (server, client, alice) = converting(
        "sdk-audio-delivery",
        ClientCapabilities {
            audio: [AudioCodec::Aac, AudioCodec::Ac3].into(),
            ..takes_both([Delivery::Hls, Delivery::Progressive])
        },
        false,
    )
    .await;
    let playback = alice
        .open_playback(
            movie().id(),
            None,
            PlaybackOptions {
                delivery: Some(ConversionDelivery::Progressive),
                ..original_with(&[AudioCodec::Aac])
            },
        )
        .await
        .unwrap();
    let plan = playback.snapshot().plan;
    assert_eq!(converted_by(&plan), Some(Delivery::Progressive), "{plan:?}");
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// Every way an app opens a play takes it.
#[tokio::test]
async fn every_way_of_opening_takes_the_list() {
    let (server, client, alice) = converting(
        "sdk-audio-opens",
        sounding(&[AudioCodec::Aac, AudioCodec::Ac3]),
        false,
    )
    .await;
    let options = original_with(&[AudioCodec::Aac]);
    let player = PlayerSession::for_session(alice.clone());
    let playing = player
        .start(movie().id().clone(), None, options.clone())
        .await
        .unwrap();
    let plan = playing.snapshot().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    let next = alice
        .open_playback_next(movie().id(), &playing, None, options.clone())
        .await
        .unwrap();
    let plan = next.snapshot().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    next.close().await.unwrap();
    player.end().await;
    let any = alice
        .open_any_playback(movie().id(), None, options)
        .await
        .unwrap();
    let plan = any.snapshot().plan;
    assert!(encodes(&plan, AudioCodec::Aac), "{plan:?}");
    any.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// An empty list is no codec, not the device's list: with sound in the
/// file there is nothing to send it as, and the app is told.
#[tokio::test]
async fn an_empty_list_cannot_play_a_file_with_sound() {
    let (server, client, alice) = converting(
        "sdk-audio-empty",
        sounding(&[AudioCodec::Aac, AudioCodec::Ac3]),
        false,
    )
    .await;
    let opened = alice
        .open_playback(movie().id(), None, original_with(&[]))
        .await
        .map(|_| ());
    assert!(
        matches!(opened, Err(SdkError::CannotPlay { .. })),
        "{opened:?}"
    );
    client.close().await;
    server.stop().await;
}

/// The planner holds every codec to the one channel limit, so a list
/// that adds a receiver's codec says the receiver's channels too.
#[tokio::test]
async fn a_play_s_channels_stand_in_for_the_device_s() {
    let (server, client, alice) = converting(
        "sdk-audio-channels",
        ClientCapabilities {
            max_audio_channels: Some(2),
            ..sounding(&[AudioCodec::Aac])
        },
        false,
    )
    .await;
    server.generate_surround_media(12, "libx264", "ac3");
    let held = alice
        .open_playback(
            movie().id(),
            None,
            original_with(&[AudioCodec::Aac, AudioCodec::Ac3]),
        )
        .await
        .unwrap();
    let plan = held.snapshot().plan;
    assert!(
        matches!(
            converted_audio(&plan),
            Some(AudioAction::Encode { channels: 2, .. })
        ),
        "{plan:?}"
    );
    held.close().await.unwrap();

    let options = PlaybackOptions {
        audio: Some(PlaybackAudio {
            codecs: [AudioCodec::Aac, AudioCodec::Ac3].into(),
            max_channels: Some(6),
        }),
        ..original()
    };
    let raised = alice
        .open_playback(movie().id(), None, options)
        .await
        .unwrap();
    let plan = raised.snapshot().plan;
    assert!(matches!(plan, PlaybackPlan::Direct { .. }), "{plan:?}");
    raised.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn an_hls_playback_gives_its_playlist_and_segments() {
    let (server, client, alice) = converting("sdk-hls", support::hls_capabilities(), false).await;
    let playback = alice
        .start_playback_with(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let media = alice
        .manifest(&playback.handle, ManifestKind::Media, 0)
        .await
        .unwrap();
    assert!(
        media.contains("seg1.m4s") && media.contains("#EXT-X-ENDLIST"),
        "{media}"
    );
    for n in [0, 1] {
        let mut got = 0;
        loop {
            let chunk = alice
                .read_segment(&playback.handle, playback.epoch, 0, n, got, MAX_READ)
                .await
                .unwrap();
            got += chunk.bytes.len() as u64;
            if chunk.complete && got == chunk.size {
                break;
            }
        }
        assert!(got > 0, "segment {n} is empty");
    }
    client.close().await;
    server.stop().await;
}

/// A subtitle too large for one frame (P2-11): the SDK reads it in chunks
/// and gives the caller the file.
#[tokio::test]
async fn a_subtitle_over_a_frame_arrives_whole() {
    let (server, client, _) = ready("sdk-large-subtitle").await;
    let alice = alice(&server, &client).await;
    server.write_media(1000);
    // No two chunks alike: 251 does not divide the chunk size. Three
    // chunks, the last a short one.
    let sidecar: Vec<u8> = (0..(1usize << 20) + 4321)
        .map(|i| (i % 251) as u8)
        .collect();
    std::fs::write(server.media.with_extension("en.srt"), &sidecar).unwrap();
    let tracks = alice.tracks(movie().id()).await.unwrap();
    let external = tracks.subtitles.iter().position(|s| s.external).unwrap() as u32;
    let selection = Selection {
        audio: None,
        subtitle: Some(external),
    };
    let playback = alice
        .start_playback(movie().id(), Some(selection))
        .await
        .unwrap();

    let subtitle = alice.read_subtitle(&playback.handle).await.unwrap();
    assert!(subtitle.bytes == sidecar, "{} bytes", subtitle.bytes.len());
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_pgs_subtitle_asked_for_as_text_arrives_as_text() {
    use spoolframe_client_sdk::types::{AudioCodec, Container, SubtitleFormat, VideoCodec};
    let capabilities = ClientCapabilities {
        video: [VideoCodec::H264].into(),
        audio: [AudioCodec::Ac3].into(),
        containers: [Container::Matroska].into(),
        subtitles: [SubtitleFormat::Srt, SubtitleFormat::Pgs].into(),
        ..ClientCapabilities::default()
    };
    let (server, client, alice) = converting("sdk-ocr", capabilities, true).await;
    server.add_pgs(&[("Hello there", 1_000, 3_500)]);
    let playback = alice
        .start_playback_with(
            movie().id(),
            Some(Selection {
                audio: Some(0),
                subtitle: Some(0),
            }),
            PlaybackOptions {
                bitmap: BitmapSubtitles::Text,
                ..PlaybackOptions::default()
            },
        )
        .await
        .unwrap();
    let subtitle = loop {
        match alice.read_subtitle(&playback.handle).await {
            Ok(subtitle) => break subtitle,
            Err(SdkError::SubtitleNotReady { .. }) => continue,
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(subtitle.format, SubtitleFormat::Srt);
    assert_eq!(
        String::from_utf8(subtitle.bytes).unwrap(),
        "1\n00:00:01,000 --> 00:00:03,500\nHello there\n\n"
    );
    client.close().await;
    server.stop().await;
}

/// A profile with its PIN required on this device is locked when the app
/// opens again: "Who's watching" shows it so, its calls are refused, and
/// its PIN opens it (P2-08).
#[tokio::test]
async fn a_pin_required_here_locks_the_profile_when_the_app_opens_again() {
    let (server, client, storage) = ready("sdk-pin").await;
    let alice = alice(&server, &client).await;
    assert_eq!(
        alice.set_pin("12", None).await,
        Err(SdkError::InvalidInput("a PIN is 4 to 8 digits".into()))
    );
    alice.set_pin("4321", None).await.unwrap();
    alice.set_pin_required(None, true).await.unwrap();
    let devices = alice.devices().await.unwrap();
    assert!(
        devices.iter().any(|d| d.this_device && d.pin_required),
        "{devices:?}"
    );
    client.close().await;

    let client = client_on(&server, &storage).await;
    let profiles = client.profiles(&id(&server)).await.unwrap();
    let alice = profiles
        .into_iter()
        .find(|p| p.user().username == "alice")
        .unwrap();
    assert!(alice.user().locked);
    assert_eq!(alice.libraries().await, Err(SdkError::ProfileLocked));
    assert_eq!(
        alice.unlock("0000").await,
        Err(SdkError::InvalidCredentials)
    );
    alice.unlock("4321").await.unwrap();
    alice.libraries().await.unwrap();
    assert_eq!(
        alice.user().pin,
        Some(spoolframe_client_sdk::PinState { digits: Some(4) })
    );
    // Change PIN and Remove PIN take the current PIN, or the password.
    let pin = |pin: &str| PinProof::Pin { pin: pin.into() };
    let password = |password: &str| PinProof::Password {
        password: password.into(),
    };
    assert_eq!(
        alice.set_pin("98765", Some(pin("0000"))).await,
        Err(SdkError::InvalidCredentials)
    );
    assert_eq!(
        alice
            .set_pin("98765", Some(password("wrong password")))
            .await,
        Err(SdkError::InvalidCredentials)
    );
    alice.set_pin("98765", Some(pin("4321"))).await.unwrap();
    alice
        .set_pin("2468", Some(password("correct horse")))
        .await
        .unwrap();
    alice.clear_pin(pin("2468")).await.unwrap();
    alice.set_pin("4321", None).await.unwrap();
    alice.clear_pin(password("correct horse")).await.unwrap();
    assert_eq!(alice.whoami().await.unwrap().pin, None);
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_tv_is_signed_in_from_a_phone_by_its_qr_code() {
    let (server, phone, _) = ready("sdk-device-sign-in").await;
    let alice = alice(&server, &phone).await;
    let tv_storage = Arc::new(MemoryStorage::default());
    let tv = client_on(&server, &tv_storage).await;

    let sign_in = tv.begin_device_sign_in(&id(&server), false).await.unwrap();
    assert_eq!(
        sign_in.display_code,
        format!("{}-{}", &sign_in.code[..4], &sign_in.code[4..])
    );
    // This server's web UI has no public URL: no page to point a camera at.
    assert_eq!(sign_in.web_url, None);
    let waiting = {
        let tv = tv.clone();
        let sign_in = sign_in.clone();
        tokio::spawn(async move { tv.await_device_sign_in(&sign_in).await })
    };
    // The phone scans the QR code: which server, and which code.
    let scanned = spoolframe_client_sdk::device_sign_in::parse_link(&sign_in.link).unwrap();
    assert_eq!(scanned.server, id(&server));
    let device = alice.lookup_device_sign_in(&scanned.code).await.unwrap();
    assert_eq!(device.device_name.as_deref(), Some("living room"));
    // And where it asked from (PX-09 finding 27): one of this host's own
    // addresses, whichever path the TV took, judged as the server judges
    // it (this host may have a global IPv6 one).
    let from: spoolframe_client_sdk::DeviceAddress = device.requested_from.unwrap();
    let ip: std::net::IpAddr = from.address.parse().unwrap();
    assert!(
        ip.is_loopback()
            || spoolframe_server::announce::interfaces()
                .iter()
                .any(|i| i.addrs.contains(&ip)),
        "{ip}"
    );
    assert_eq!(from.network, spoolframe_server::device_sign_in::network(ip));
    alice
        .approve_device_sign_in(&scanned.code, false)
        .await
        .unwrap();

    let on_tv = waiting.await.unwrap().unwrap();
    assert_eq!(on_tv.user().username, "alice");
    on_tv.libraries().await.unwrap();
    // Kept, as a password sign-in is: the TV's profiles list it.
    let profiles = tv.profiles(&id(&server)).await.unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(
        methods(&tv, &server).await,
        [("alice".to_owned(), Some(SignInMethod::Device))]
    );

    // A second one, refused.
    let sign_in = tv.begin_device_sign_in(&id(&server), false).await.unwrap();
    alice.deny_device_sign_in(&sign_in.code).await.unwrap();
    assert_eq!(
        tv.await_device_sign_in(&sign_in).await.unwrap_err(),
        SdkError::SignInDenied
    );
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

/// The app's device sign-in, through the FFI, begun on a TV whose
/// approval is then given on the phone; the TV's client and its code.
async fn ffi_device_sign_in(
    test: &str,
) -> (
    TestServer,
    Client,
    Arc<spoolframe_client_ffi::PendingSignIn>,
    impl AsyncFnOnce(),
) {
    let (server, phone, _) = ready(test).await;
    let alice = alice(&server, &phone).await;
    let tv = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    let pending = spoolframe_client_ffi::SpoolClient::from(tv.clone())
        .begin_device_sign_in(id(&server).to_string(), false)
        .await
        .unwrap();
    let code = spoolframe_client_sdk::device_sign_in::parse_link(&pending.link())
        .unwrap()
        .code;
    let approve = async move || {
        alice.approve_device_sign_in(&code, false).await.unwrap();
        phone.close().await;
    };
    (server, tv, pending, approve)
}

/// The final review of 0.21.2: a cancel with no wait running stops
/// nothing, as in 0.21.1: a wait begun after it signs the TV in once the
/// phone approves.
#[tokio::test]
async fn a_cancel_with_no_wait_running_does_not_stop_a_later_wait() {
    let (server, tv, pending, approve) = ffi_device_sign_in("ffi-sign-in-cancel-first").await;
    pending.cancel();
    approve().await;
    let waited = tokio::time::timeout(Duration::from_secs(10), pending.wait())
        .await
        .expect("the wait ends");
    assert!(waited.is_ok(), "{:?}", waited.map(|_| ()));
    tv.close().await;
    server.stop().await;
}

/// A cancel ends only the waits running then: one begun after it, on the
/// same code, asks the server and ends with its answer, as in 0.21.1 (the
/// code lapsed there once its waiting round was given up).
#[tokio::test]
async fn a_wait_after_a_cancelled_one_is_not_cancelled() {
    let (server, tv, pending, approve) = ffi_device_sign_in("ffi-sign-in-wait-again").await;
    let first = tokio::spawn({
        let pending = pending.clone();
        async move { pending.wait().await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    pending.cancel();
    let first = tokio::time::timeout(Duration::from_secs(10), first)
        .await
        .expect("the cancelled wait ends")
        .unwrap();
    approve().await;
    let again = tokio::time::timeout(Duration::from_secs(10), pending.wait())
        .await
        .expect("the wait ends");
    let again = again.map(|_| ());
    assert!(
        matches!(first, Err(spoolframe_client_ffi::SpoolError::Cancelled))
            && !matches!(again, Err(spoolframe_client_ffi::SpoolError::Cancelled)),
        "{first:?} {again:?}"
    );
    tv.close().await;
    server.stop().await;
}

/// Both of two waits end on one cancel, and the approval keeps no
/// profile on the TV.
#[tokio::test]
async fn a_cancel_ends_every_wait_of_a_device_sign_in() {
    let (server, tv, pending, approve) = ffi_device_sign_in("ffi-sign-in-two-waits").await;
    let first = tokio::spawn({
        let pending = pending.clone();
        async move { pending.wait().await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = tokio::spawn({
        let pending = pending.clone();
        async move { pending.wait().await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    pending.cancel();
    approve().await;
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        (first.await.unwrap(), second.await.unwrap())
    })
    .await
    .expect("both waits end");
    assert!(
        matches!(
            ended,
            (
                Err(spoolframe_client_ffi::SpoolError::Cancelled),
                Err(spoolframe_client_ffi::SpoolError::Cancelled)
            )
        ),
        "{ended:?}"
    );
    assert!(tv.profiles(&id(&server)).await.unwrap().is_empty());
    tv.close().await;
    server.stop().await;
}

/// A wait the app gave up on (its task dropped, as a coroutine's
/// cancellation drops it) collects nothing once the phone approves.
#[tokio::test]
async fn a_dropped_device_sign_in_wait_collects_nothing() {
    let (server, tv, pending, approve) = ffi_device_sign_in("ffi-sign-in-wait-dropped").await;
    let given_up = tokio::time::timeout(Duration::from_millis(300), pending.wait()).await;
    assert!(given_up.is_err(), "the wait ended before the approval");
    approve().await;
    // Long enough for a wait left running to collect the session.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(tv.profiles(&id(&server)).await.unwrap().is_empty());
    tv.close().await;
    server.stop().await;
}

/// A device's storage whose session writes wait while [`SessionGate::gate`]
/// is held, each on a task of its own as the app's storage bridge runs
/// it: a caller that stops waiting does not stop the write.
#[derive(Default)]
struct SessionGate {
    inner: Arc<MemoryStorage>,
    gate: Arc<tokio::sync::Mutex<()>>,
    /// A session write began.
    writing: tokio::sync::Notify,
    /// Session writes done.
    written: tokio::sync::watch::Sender<usize>,
}

#[async_trait::async_trait]
impl Storage for SessionGate {
    async fn secret(
        &self,
        key: &str,
    ) -> Result<Option<Vec<u8>>, spoolframe_client_sdk::StorageError> {
        self.inner.secret(key).await
    }
    async fn set_secret(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), spoolframe_client_sdk::StorageError> {
        if !key.starts_with("sessions/") {
            return self.inner.set_secret(key, value).await;
        }
        self.writing.notify_one();
        let (inner, gate, key) = (self.inner.clone(), self.gate.clone(), key.to_owned());
        let written = tokio::spawn(async move {
            let _open = gate.lock().await;
            inner.set_secret(&key, value).await
        })
        .await
        .unwrap();
        self.written.send_modify(|n| *n += 1);
        written
    }
    async fn data(
        &self,
        key: &str,
    ) -> Result<Option<Vec<u8>>, spoolframe_client_sdk::StorageError> {
        self.inner.data(key).await
    }
    async fn set_data(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), spoolframe_client_sdk::StorageError> {
        self.inner.set_data(key, value).await
    }
}

/// [`ffi_device_sign_in`] on a TV whose session writes are gated: the
/// server, the TV's storage, its client, the sign-in and its approval.
async fn gated_device_sign_in(
    test: &str,
) -> (
    TestServer,
    Arc<SessionGate>,
    Client,
    Arc<spoolframe_client_ffi::PendingSignIn>,
    impl AsyncFnOnce(),
) {
    let (server, phone, _) = ready(test).await;
    let alice = alice(&server, &phone).await;
    let storage = Arc::new(SessionGate::default());
    let tv = crate::support::sdk_client(storage.clone(), device(mkv_capabilities()))
        .await
        .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    tv.add_address(&id(&server), addrs).unwrap();
    pin(&tv, &server).await;
    let pending = spoolframe_client_ffi::SpoolClient::from(tv.clone())
        .begin_device_sign_in(id(&server).to_string(), false)
        .await
        .unwrap();
    let code = spoolframe_client_sdk::device_sign_in::parse_link(&pending.link())
        .unwrap()
        .code;
    let approve = async move || {
        alice.approve_device_sign_in(&code, false).await.unwrap();
        phone.close().await;
    };
    (server, storage, tv, pending, approve)
}

/// Cancelled while the TV is writing the approved session: the write
/// ends, and the session is signed out after it, not left on the TV.
#[tokio::test]
async fn a_device_sign_in_cancelled_as_its_session_is_written_keeps_nothing() {
    let (server, storage, tv, pending, approve) =
        gated_device_sign_in("ffi-sign-in-cancel-while-written").await;
    let gate = storage.gate.lock().await;
    let waiting = tokio::spawn({
        let pending = pending.clone();
        async move { pending.wait().await.map(|_| ()) }
    });
    approve().await;
    storage.writing.notified().await;
    pending.cancel();
    drop(gate);
    let waited = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the wait ends")
        .unwrap();
    let kept = storage
        .inner
        .secret(&spoolframe_client_sdk::storage::keys::sessions(
            &(id(&server)).to_string(),
        ))
        .await
        .unwrap();
    assert!(
        matches!(waited, Err(spoolframe_client_ffi::SpoolError::Cancelled)),
        "{waited:?}"
    );
    assert_eq!(kept, None);
    tv.close().await;
    server.stop().await;
}

/// The app drops its wait while the TV is writing the approved session:
/// the write ends, and the session is signed out after it.
#[tokio::test]
async fn a_device_sign_in_dropped_as_its_session_is_written_keeps_nothing() {
    let (server, storage, tv, pending, approve) =
        gated_device_sign_in("ffi-sign-in-dropped-while-written").await;
    let gate = storage.gate.lock().await;
    let waiting = tokio::spawn({
        let pending = pending.clone();
        async move { pending.wait().await.map(|_| ()) }
    });
    approve().await;
    storage.writing.notified().await;
    waiting.abort();
    let _ = waiting.await;
    drop(gate);
    // The session written, then forgotten. The server's notice that it
    // ended may be written in between, taking only its token: each write
    // is looked at until one leaves nothing kept.
    let key = spoolframe_client_sdk::storage::keys::sessions(&(id(&server)).to_string());
    let mut written = storage.written.subscribe();
    let mut kept = None;
    let forgotten = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            written.wait_for(|n| *n >= 2).await.unwrap();
            kept = storage.inner.secret(&key).await.unwrap();
            if kept.is_none() {
                return;
            }
            written.changed().await.unwrap();
        }
    })
    .await;
    assert!(
        forgotten.is_ok(),
        "the session written was never forgotten: {:?}",
        kept.map(String::from_utf8)
    );
    tv.close().await;
    server.stop().await;
}

/// Where the server's web UI is, from its Hello, for links into it such as
/// linking a Plex account at `<web_url>/profile`.
#[tokio::test]
async fn a_session_knows_where_the_server_s_web_ui_is() {
    const WEB: &str = "https://media.example.org";
    let options = ServerOptions {
        public_url: Some(WEB.into()),
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(fresh_dir("sdk-web-url").await, options).await;
    server.add_user("alice", "correct horse", None).await;
    let client = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    assert_eq!(
        alice(&server, &client).await.web_url().as_deref(),
        Some(WEB)
    );
    client.close().await;
    server.stop().await;

    // No public URL: no link, rather than an address no browser trusts.
    let (server, client, _) = ready("sdk-no-web-url").await;
    assert_eq!(alice(&server, &client).await.web_url(), None);
    client.close().await;
    server.stop().await;
}

/// A player scrubbing (P3-13): the previews come once they are made, and
/// each sheet is an image like any other.
#[tokio::test]
async fn a_player_finds_the_frame_for_a_time_in_an_item_s_previews() {
    use spoolframe_server::previews::{PreviewSettings, When};
    let options = ServerOptions {
        real_media: true,
        previews: PreviewSettings {
            when: When::OnPlay,
            interval: Duration::from_secs(10),
            cache_limit_bytes: 1 << 30,
            memory_limit_bytes: 16 << 20,
            workers: 1,
        },
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(fresh_dir("sdk-previews").await, options).await;
    server.generate_media(30, "libx264", "ac3");
    server.add_user("alice", "correct horse", None).await;
    let client = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    let session = alice(&server, &client).await;
    let previews = loop {
        match session.previews(movie().id()).await {
            Ok(previews) => break previews,
            Err(SdkError::PreviewsNotReady { .. }) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(previews.count, 3);
    let tile = previews.tile(Duration::from_secs(25)).unwrap();
    assert_eq!((tile.index, tile.sheet, tile.x, tile.y), (2, 0, 640, 0));
    let sheet = session
        .artwork(&previews.sheets[tile.sheet], ArtworkSize::Original)
        .await
        .unwrap();
    let sheet = image::load_from_memory(&sheet).unwrap();
    assert_eq!(sheet.width(), previews.columns * previews.tile_width);
    assert_eq!(sheet.height(), previews.rows * previews.tile_height);
    client.close().await;
    server.stop().await;

    // A server that makes none.
    let (server, client, _) = ready("sdk-no-previews").await;
    server.write_media(1000);
    let session = alice(&server, &client).await;
    assert_eq!(
        session.previews(movie().id()).await.unwrap_err(),
        SdkError::NoPreviews
    );
    client.close().await;
    server.stop().await;
}

/// The app's QR code for a phone without the app (P3-05): the web UI's
/// approval page, opened in the phone's browser, signed in to there.
#[tokio::test]
async fn a_tv_is_signed_in_from_a_browser_by_its_web_qr_code() {
    use spoolframe_admin_api::MeApiClient;
    const WEB: &str = "https://media.example.org";
    let options = ServerOptions {
        public_url: Some(WEB.into()),
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(fresh_dir("sdk-device-sign-in-web").await, options).await;
    server
        .add_user("alice", "correct horse", Some("Alice"))
        .await;
    let web = crate::admin::serve_beside(&server, WEB).await;
    let tv = client_on(&server, &Arc::new(MemoryStorage::default())).await;

    let sign_in = tv.begin_device_sign_in(&id(&server), false).await.unwrap();
    let page = sign_in.web_url.clone().expect("a page to approve on");
    assert_eq!(page, format!("{WEB}/auth/device?code={}", sign_in.code));
    let waiting = {
        let tv = tv.clone();
        let sign_in = sign_in.clone();
        tokio::spawn(async move { tv.await_device_sign_in(&sign_in).await })
    };
    // The phone's camera opens the page; its user signs in and approves
    // the code the page was opened with.
    let code = page.split_once("?code=").unwrap().1.to_owned();
    let login = crate::admin::anonymous(web)
        .await
        .login(crate::admin::creds("alice", "correct horse"))
        .await
        .unwrap();
    let alice = crate::admin::with_token(web, &login.token).await;
    let device = alice.device_sign_in_lookup(code.clone()).await.unwrap();
    assert_eq!(device.device_name.as_deref(), Some("living room"));
    alice.device_sign_in_approve(code, false).await.unwrap();

    let on_tv = waiting.await.unwrap().unwrap();
    assert_eq!(on_tv.user().username, "alice");
    on_tv.libraries().await.unwrap();
    tv.close().await;
    server.stop().await;
}

/// Preferences' Plex row: whether this user's Plex account is linked, and
/// as whom; linking itself is in the web UI (P3-12).
#[tokio::test]
async fn a_session_reads_its_user_s_plex_link() {
    let (server, client, _) = ready("sdk-plex-link").await;
    let alice = alice(&server, &client).await;
    assert_eq!(alice.plex_link().await.unwrap(), None);

    let alice_id = server
        .store
        .password_login("alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    server
        .plex_accounts
        .save(
            alice_id,
            &spoolframe_server::plex_accounts::AccountLink {
                token: "plex-token".into(),
                username: Some("alice_plex".into()),
                email: Some("alice@example.com".into()),
                linked_at: 1_790_000_000,
            },
        )
        .await
        .unwrap();
    let link = alice.plex_link().await.unwrap().expect("linked");
    assert_eq!(link.username.as_deref(), Some("alice_plex"));
    assert_eq!(link.email.as_deref(), Some("alice@example.com"));
    assert_eq!(
        link.linked_at,
        Some(spoolframe_types::serde_time::unix_seconds::from_wire(
            1_790_000_000
        ))
    );
    assert!(!link.by_config);

    // Only hers: bob's session says he is not linked.
    let bob = client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    assert_eq!(bob.plex_link().await.unwrap(), None);
    client.close().await;
    server.stop().await;
}

fn secs(at: Option<std::time::SystemTime>) -> u64 {
    at.expect("dated")
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Preferences' Servers: when each server's fingerprint was checked and
/// when it last answered, kept with the saved servers.
#[tokio::test]
async fn a_saved_server_is_dated_when_pinned_verified_and_connected() {
    let server = TestServer::start("sdk-server-dates").await;
    let storage = Arc::new(MemoryStorage::default());
    let before = std::time::SystemTime::now();
    let client = client_on(&server, &storage).await;
    let entry = client.servers().await.unwrap().remove(0);
    assert!(entry.pinned && entry.verified);
    for at in [entry.pinned_at, entry.verified_at, entry.last_connected_at] {
        assert!(
            at.is_some_and(|at| at >= before - Duration::from_secs(1)),
            "{entry:?}"
        );
    }
    client.close().await;

    // Long ago, as far as the store knows.
    let mut saved: serde_json::Value =
        serde_json::from_slice(&storage.data("servers").await.unwrap().unwrap()).unwrap();
    saved[0]["pinned_at"] = 1.into();
    saved[0]["verified_at"] = 2.into();
    saved[0]["last_connected_at"] = 3.into();
    storage
        .set_data("servers", Some(serde_json::to_vec(&saved).unwrap()))
        .await
        .unwrap();

    // The app opens again and connects: only the connect is dated anew.
    let client = crate::support::sdk_client(storage.clone(), device(mkv_capabilities()))
        .await
        .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    let connected = client.connect(&id(&server)).await.unwrap();
    assert!(secs(connected.last_connected_at) > 3);
    assert_eq!(
        (secs(connected.pinned_at), secs(connected.verified_at)),
        (1, 2)
    );
    let listed = client.servers().await.unwrap().remove(0);
    assert_eq!(listed.last_connected_at, connected.last_connected_at);

    // Not verified after all: no verification date.
    let unverified = client.pin(&id(&server), false).await.unwrap();
    assert_eq!(unverified.verified_at, None);
    assert_eq!(secs(unverified.pinned_at), 1);
    client.close().await;
    server.stop().await;
}

/// An app passkey (P3-19) made on the phone through the SDK signs the TV
/// in, and the TV keeps the session as a password sign-in's.
#[tokio::test]
async fn an_app_passkey_made_on_the_phone_signs_the_tv_in() {
    let (server, phone, _) = ready("app-passkey").await;
    let alice = alice(&server, &phone).await;
    let creation = alice.begin_passkey_registration().await.unwrap();
    assert_eq!(creation.user_name, "alice @ Home Media");
    assert_eq!(creation.display_name, "Alice");
    // The SDK hands the app the relying party and origin of the server
    // id it pinned (PX-14).
    assert_eq!(
        (creation.rp_id.clone(), creation.origin.clone()),
        (server.server_id.rp_id(), server.server_id.origin())
    );
    let mut app = crate::app_passkeys::App::new();
    alice
        .finish_passkey_registration(app.create(&creation, "Alice's iPhone"))
        .await
        .unwrap();

    let tv_storage = Arc::new(MemoryStorage::default());
    let tv = client_on(&server, &tv_storage).await;
    let request = tv.begin_passkey_sign_in(&id(&server), None).await.unwrap();
    assert_eq!(
        (request.rp_id.clone(), request.origin.clone()),
        (server.server_id.rp_id(), server.server_id.origin())
    );
    let signed = app.get(&request);
    let session = tv
        .finish_passkey_sign_in(&id(&server), signed.clone(), false)
        .await
        .unwrap();
    assert_eq!(session.user().username, "alice");
    let profiles = tv.profiles(&id(&server)).await.unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].user().username, "alice");
    // Once.
    assert_eq!(
        tv.finish_passkey_sign_in(&id(&server), signed, false)
            .await
            .unwrap_err(),
        SdkError::InvalidCredentials
    );
    // Once the session ends, the TV still knows to offer the passkey.
    server.store.disable_user("alice").await.unwrap();
    assert!(tv.profiles(&id(&server)).await.unwrap().is_empty());
    assert_eq!(
        saved(&tv, &server).await,
        [("alice".to_owned(), ProfileSignIn::Password)]
    );
    assert_eq!(
        methods(&tv, &server).await,
        [("alice".to_owned(), Some(SignInMethod::Passkey))]
    );
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

/// An app that still says "no user handle" with empty bytes signs in and
/// confirms through the SDK: the SDK sends it as no handle, which the
/// server takes, where it refuses empty bytes.
#[tokio::test]
async fn the_sdk_sends_an_empty_user_handle_as_none() {
    let (server, phone, _) = ready("sdk-empty-handle").await;
    let alice = alice(&server, &phone).await;
    let creation = alice.begin_passkey_registration().await.unwrap();
    let mut app = crate::app_passkeys::App::new();
    alice
        .finish_passkey_registration(app.create(&creation, "Alice's iPhone"))
        .await
        .unwrap();
    let unhandled = |mut signed: spoolframe_client_sdk::FinishPasskeySignIn| {
        signed.user_handle = Some(Vec::new());
        signed
    };

    let tv_storage = Arc::new(MemoryStorage::default());
    let tv = client_on(&server, &tv_storage).await;
    let request = tv.begin_passkey_sign_in(&id(&server), None).await.unwrap();
    let session = tv
        .finish_passkey_sign_in(&id(&server), unhandled(app.get(&request)), false)
        .await
        .unwrap();
    assert_eq!(session.user().username, "alice");

    let request = alice.begin_confirm_passkey().await.unwrap();
    alice
        .finish_confirm_passkey(unhandled(app.get(&request)))
        .await
        .unwrap();
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

/// The app lists, renames and removes its user's passkeys through the SDK
/// (P3-19), the web UI's with its own, under the web UI's rules.
#[tokio::test]
async fn the_app_manages_its_user_s_passkeys() {
    use crate::app_passkeys::{App, app_one, sql, web_one, web_passkey};

    let (server, phone, _) = ready("app-passkey-manage").await;
    let alice = alice(&server, &phone).await;
    let creation = alice.begin_passkey_registration().await.unwrap();
    let mut app = App::new();
    alice
        .finish_passkey_registration(app.create(&creation, "Alice's iPhone"))
        .await
        .unwrap();
    web_passkey(&server, "alice", "d2ViLTE", "YubiKey").await;

    let listed = alice.passkeys().await.unwrap();
    assert_eq!(listed.len(), 2);
    let flags = |p: &spoolframe_client_sdk::PasskeyInfo| (p.name.clone(), p.app, p.usable_here);
    assert_eq!(
        flags(app_one(&listed)),
        ("Alice's iPhone".to_owned(), true, true)
    );
    assert_eq!(
        flags(web_one(&listed)),
        ("YubiKey".to_owned(), false, false)
    );
    let (made, web) = (app_one(&listed).id.clone(), web_one(&listed).id.clone());

    alice
        .rename_passkey(
            &spoolframe_protocol::CredentialId::from(made.as_str()),
            "Kitchen iPad",
        )
        .await
        .unwrap();
    let listed = alice.passkeys().await.unwrap();
    assert_eq!(app_one(&listed).name, "Kitchen iPad");
    assert!(matches!(
        alice
            .rename_passkey(&spoolframe_protocol::CredentialId::from(made.as_str()), "")
            .await,
        Err(SdkError::InvalidInput(_))
    ));
    assert!(matches!(
        alice
            .remove_passkey(&spoolframe_protocol::CredentialId::from("bm9wZQ"))
            .await,
        Err(SdkError::NotFound(_))
    ));

    alice
        .remove_passkey(&spoolframe_protocol::CredentialId::from(web.as_str()))
        .await
        .unwrap();
    assert_eq!(alice.passkeys().await.unwrap().len(), 1);
    // With no password, the one left is her way in.
    sql(
        &server,
        "DELETE FROM password_credentials WHERE user_id = \
         (SELECT id FROM users WHERE username = ?1)",
        "alice",
    )
    .await;
    assert_eq!(
        alice
            .remove_passkey(&spoolframe_protocol::CredentialId::from(made.as_str()))
            .await,
        Err(SdkError::LastSignInMethod)
    );
    // Signed in an hour ago, she signs in again first.
    sql(
        &server,
        "UPDATE sessions SET authenticated_at = authenticated_at - 3600 WHERE user_id = \
         (SELECT id FROM users WHERE username = ?1)",
        "alice",
    )
    .await;
    assert_eq!(
        alice
            .remove_passkey(&spoolframe_protocol::CredentialId::from(made.as_str()))
            .await,
        Err(SdkError::RecentSignInRequired)
    );
    assert_eq!(alice.passkeys().await.unwrap().len(), 1);
    phone.close().await;
    server.stop().await;
}

/// An app signed in long ago confirms it is its user (P3-07), with the
/// password or an app passkey, and may then approve a TV; a wrong
/// password confirms nothing.
#[tokio::test]
async fn an_old_session_confirms_it_is_its_user_before_approving_a_tv() {
    let (server, phone, _) = ready("sdk-confirm").await;
    let alice = alice(&server, &phone).await;
    let creation = alice.begin_passkey_registration().await.unwrap();
    let mut app = crate::app_passkeys::App::new();
    alice
        .finish_passkey_registration(app.create(&creation, "Alice's iPhone"))
        .await
        .unwrap();
    let tv_storage = Arc::new(MemoryStorage::default());
    let tv = client_on(&server, &tv_storage).await;
    let aged = || {
        crate::app_passkeys::sql(
            &server,
            "UPDATE sessions SET authenticated_at = authenticated_at - 3600 WHERE user_id = \
             (SELECT id FROM users WHERE username = ?1)",
            "alice",
        )
    };

    aged().await;
    let sign_in = tv.begin_device_sign_in(&id(&server), false).await.unwrap();
    assert_eq!(
        alice.approve_device_sign_in(&sign_in.code, false).await,
        Err(SdkError::RecentSignInRequired)
    );
    assert_eq!(
        alice.confirm_password("battery staple").await,
        Err(SdkError::InvalidCredentials)
    );
    alice.confirm_password("correct horse").await.unwrap();
    alice
        .approve_device_sign_in(&sign_in.code, false)
        .await
        .unwrap();

    aged().await;
    let sign_in = tv.begin_device_sign_in(&id(&server), false).await.unwrap();
    assert_eq!(
        alice.approve_device_sign_in(&sign_in.code, false).await,
        Err(SdkError::RecentSignInRequired)
    );
    let request = alice.begin_confirm_passkey().await.unwrap();
    alice
        .finish_confirm_passkey(app.get(&request))
        .await
        .unwrap();
    alice
        .approve_device_sign_in(&sign_in.code, false)
        .await
        .unwrap();
    // A challenge is used once.
    assert_eq!(
        alice.finish_confirm_passkey(app.get(&request)).await,
        Err(SdkError::InvalidCredentials)
    );
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

#[tokio::test]
async fn unchanged_sdk_calls_reassemble_large_replies_and_serialize_controls() {
    let (server, client, _) = ready("sdk-wire-revision").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let large = alice
        .search(support::search(support::A_TITLE_OVER_A_FRAME))
        .await
        .unwrap();
    assert!(
        spoolframe_protocol::codec::encode(&large).unwrap().len()
            > spoolframe_protocol::codec::MAX_FRAME as usize
    );
    let playback = alice
        .start_playback(movie().id(), Some(Selection::default()))
        .await
        .unwrap();
    let other = alice.clone();
    let (one, two) = tokio::join!(
        alice.change_subtitle(&playback.handle, None, Default::default(), Duration::ZERO),
        other.change_subtitle(&playback.handle, None, Default::default(), Duration::ZERO),
    );
    one.unwrap();
    two.unwrap();
    assert_eq!(alice.read(&playback.handle, 0, 10).await.unwrap().len(), 10);
    alice.stop_playback(&playback.handle).await.unwrap();
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn selecting_a_profile_is_explicit_and_background_reads_do_not_switch_it() {
    let (server, client, _) = ready("sdk-explicit-profile").await;
    let alice = alice(&server, &client).await;
    let bob = client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    let active = client.activate_profile(&alice).await.unwrap();
    active.set_pin("4321", None).await.unwrap();
    active.set_pin_required(None, true).await.unwrap();
    bob.libraries().await.unwrap();
    assert!(!active.whoami().await.unwrap().locked);
    active.home().await.unwrap();
    client.activate_profile(&bob).await.unwrap();
    assert!(matches!(active.home().await, Err(SdkError::ProfileLocked)));
    let active = client.activate_profile(&alice).await.unwrap();
    active.unlock("4321").await.unwrap();
    active.home().await.unwrap();
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn progress_sequences_resume_when_the_sdk_reopens_with_a_saved_handle() {
    let (server, client, storage) = ready("sdk-progress-resume").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = alice
        .start_playback(movie().id(), Some(Default::default()))
        .await
        .unwrap();
    alice
        .update_progress(&playback.handle, Duration::from_secs(30))
        .await
        .unwrap();
    client.close().await;
    let client = client_on(&server, &storage).await;
    let alice = client.profiles(&id(&server)).await.unwrap().remove(0);
    alice
        .update_progress(&playback.handle, Duration::from_secs(600))
        .await
        .unwrap();
    alice.stop_playback(&playback.handle).await.unwrap();
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn managed_playback_recovers_then_reports_and_stops_the_replacement() {
    let (server, client, _) = ready("sdk-managed-playback").await;
    let file = server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = alice
        .open_playback(
            movie().id(),
            Some(Selection::default()),
            PlaybackOptions::default(),
        )
        .await
        .unwrap();
    let old = playback.snapshot().handle;
    // Force the same missing-handle response as idle expiry, without waiting.
    alice.stop_playback(&old).await.unwrap();
    assert_eq!(playback.read(0, 1000).await.unwrap(), file);
    let new = playback.snapshot().handle;
    assert_ne!(old, new);
    playback.report_position(Duration::from_secs(60)).unwrap();
    playback.finish(Duration::from_secs(600)).await.unwrap();
    let home = alice.home().await.unwrap();
    assert_eq!(home.continue_watching.len(), 1);
    let Item::Movie(item) = &home.continue_watching[0] else {
        panic!("expected movie")
    };
    assert_eq!(item.playback.position, Some(Duration::from_secs(600)));
    assert_eq!(alice.read(&new, 0, 1).await, Err(SdkError::PlaybackExpired));
    client.close().await;
    server.stop().await;
}

/// The server ended the playback (as an idle expiry does) before the app
/// finished it: `finish` saves the final position by item, with no
/// playback, and the server starts none for it.
#[tokio::test]
async fn finishing_a_playback_the_server_ended_starts_no_playback() {
    let (server, client, _) = ready("sdk-finish-ended").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let old = playback.snapshot().handle;
    alice.stop_playback(&old).await.unwrap();
    playback.finish(Duration::from_secs(600)).await.unwrap();
    assert_eq!(server.debug.playbacks.counts().started, 1);
    assert_eq!(playback.snapshot().handle, old);
    assert_eq!(continue_at(&alice).await, Some(Duration::from_secs(600)));
    client.close().await;
    server.stop().await;
}

/// Where alice's one Continue watching card is at.
async fn continue_at(alice: &Session) -> Option<Duration> {
    let home = alice.home().await.unwrap();
    match home.continue_watching.as_slice() {
        [Item::Movie(movie)] => movie.playback.position,
        other => panic!("one movie in Continue watching, not {other:?}"),
    }
}

/// `server` restarted, once `client` is connected to it again.
async fn restarted(server: TestServer, client: &Client) -> TestServer {
    let mut state = client.state(&id(&server)).unwrap();
    let server = server.restart().await;
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while state.changed().await != Some(ConnectionState::Connected) {}
    })
    .await
    .expect("connected again within 30 s");
    server
}

/// The server restarted under a paused playback, a position pending: the
/// app's `close` saves it with no playback, and the restarted server
/// starts none.
#[tokio::test]
async fn closing_a_playback_after_a_server_restart_starts_no_playback() {
    let (server, client, _) = ready("sdk-close-restarted").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    playback
        .set_state(spoolframe_client_sdk::PlayerState::Paused {
            pos: Duration::from_secs(100),
        })
        .unwrap();
    let server = restarted(server, &client).await;
    playback.report_position(Duration::from_secs(150)).unwrap();
    playback.close().await.unwrap();
    assert!(playback.is_closed());
    assert_eq!(server.debug.playbacks.counts().started, 0);
    assert_eq!(continue_at(&alice).await, Some(Duration::from_secs(150)));
    client.close().await;
    server.stop().await;
}

/// A player's next item after the server restarted under its last one:
/// the server sees the app's own start of it, and no resume of the last.
#[tokio::test]
async fn a_players_next_playback_after_a_server_restart_is_its_only_start() {
    let (server, client, _) = ready("sdk-player-restarted").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let player = PlayerSession::for_session(alice.clone());
    let first = player
        .start(movie().id().clone(), None, PlaybackOptions::default())
        .await
        .unwrap();
    first
        .set_state(spoolframe_client_sdk::PlayerState::Paused {
            pos: Duration::from_secs(150),
        })
        .unwrap();
    let server = restarted(server, &client).await;
    player
        .start(movie().id().clone(), None, PlaybackOptions::default())
        .await
        .unwrap();
    player.end().await;
    assert!(first.is_closed());
    assert_eq!(server.debug.playbacks.counts().started, 1);
    client.close().await;
    server.stop().await;
}

/// A server that holds at most one device with no session (PX-10), with
/// alice, and a TV signed in as her. The TV is let in past the cap: it is
/// signed in. A stranger takes the one place left.
async fn full_of_strangers(test: &str) -> (TestServer, Client, Session, support::TestClient) {
    let server = TestServer::start_with(
        fresh_dir(test).await,
        ServerOptions {
            admission: Admission {
                max_strangers: 1,
                ..Admission::default()
            },
            ..ServerOptions::default()
        },
    )
    .await;
    server
        .add_user("alice", "correct horse", Some("Alice"))
        .await;
    let storage = Arc::new(MemoryStorage::default());
    let tv = client_on(&server, &storage).await;
    let alice = alice(&server, &tv).await;
    let stranger = server.client().await;
    stranger.hello().await;
    (server, tv, alice, stranger)
}

/// The server closes the connection of a device whose last session ended
/// (PX-10). The SDK tells the app at once, with no request in flight, and
/// forgets the device's sessions before it does.
#[tokio::test]
async fn a_device_signed_out_on_the_server_is_told_with_no_request_in_flight() {
    let (server, tv, _alice, _stranger) = full_of_strangers("sdk-signed-out-watch").await;
    let mut signed_out = tv.signed_out(&id(&server)).unwrap();
    server.store.disable_user("alice").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), signed_out.next())
        .await
        .expect("no sign-out within 5 s")
        .expect("the client is open");
    assert_eq!(
        saved(&tv, &server).await,
        [("alice".to_owned(), ProfileSignIn::Password)]
    );
    // It does not dial again as a device with no session.
    assert_eq!(
        tv.state(&id(&server)).unwrap().current(),
        ConnectionState::Disconnected
    );
    tv.close().await;
    server.stop().await;
}

/// A call in a session the server signed out is told to sign in, at once:
/// not left waiting for a reconnect as if the network had failed. Here
/// that reconnect would never come: as a device with no session, the TV
/// is past the cap.
#[tokio::test]
async fn a_call_after_the_device_is_signed_out_asks_for_a_sign_in() {
    let (server, tv, alice, _stranger) = full_of_strangers("sdk-signed-out-call").await;
    let mut state = tv.state(&id(&server)).unwrap();
    server.store.disable_user("alice").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.current() == ConnectionState::Connected {
            state.changed().await.expect("the client is open");
        }
    })
    .await
    .expect("the connection was not closed");
    let started = std::time::Instant::now();
    assert_eq!(
        alice.libraries().await.unwrap_err(),
        SdkError::SignInRequired
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    // Signing in again is refused while the server has no room: the TV
    // is a device with no session now.
    assert_eq!(
        tv.sign_in(&id(&server), "alice", "correct horse", false)
            .await
            .unwrap_err(),
        SdkError::ServerFull
    );
    tv.close().await;
    server.stop().await;
}

/// Past the cap on devices with no session, a new one is refused with a
/// reason the app can show: the server is full, try again later. Not that
/// it cannot be reached.
#[tokio::test]
async fn a_new_device_past_the_stranger_cap_is_told_the_server_is_full() {
    let (server, tv, _alice, _stranger) = full_of_strangers("sdk-server-full").await;
    let newcomer = crate::support::sdk_client(
        Arc::new(MemoryStorage::default()),
        device(mkv_capabilities()),
    )
    .await
    .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    newcomer.add_address(&id(&server), addrs).unwrap();
    assert_eq!(
        newcomer.connect(&id(&server)).await.unwrap_err(),
        SdkError::ServerFull
    );
    newcomer.close().await;
    tv.close().await;
    server.stop().await;
}

/// Every session on the server as if it expired: what a long absence does.
async fn expire_sessions(server: &TestServer) {
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(server.dir.join("spoolframe.db")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET expires_at = expires_at - 100000000")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

/// P4-01 through the SDK: remembered at sign-in, listed, resumed after the
/// session ended, and forgotten by signing out.
#[tokio::test]
async fn a_remembered_profile_resumes_without_a_password_until_signed_out() {
    let (server, client, _) = ready("sdk-trust").await;
    let alice = client
        .sign_in(&id(&server), "alice", "correct horse", true)
        .await
        .unwrap();
    assert_eq!(alice.remembered(), Some(true));
    let bob = client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    assert_eq!(bob.remembered(), Some(false));
    let profiles = client.trusted_profiles(&id(&server)).await.unwrap();
    assert_eq!(
        profiles
            .iter()
            .map(|p| p.username.as_str())
            .collect::<Vec<_>>(),
        ["alice"]
    );
    assert_eq!(profiles[0].user_id, alice.user().user_id);

    expire_sessions(&server).await;
    // Found ended, the profile stays for "Who's watching".
    assert!(client.profiles(&id(&server)).await.unwrap().is_empty());
    let resumed = client
        .resume_profile(&id(&server), &profiles[0].user_id)
        .await
        .unwrap();
    assert_eq!(resumed.user().username, "alice");
    resumed.libraries().await.unwrap();
    // A resume is no sign-in: how she last signed in is still the password.
    assert_eq!(
        methods(&client, &server).await,
        [
            ("alice".to_owned(), Some(SignInMethod::Password)),
            ("bob".to_owned(), Some(SignInMethod::Password)),
        ]
    );
    assert_eq!(
        client
            .resume_profile(&id(&server), &bob.user().user_id)
            .await
            .unwrap_err(),
        SdkError::SignInRequired
    );

    resumed.sign_out().await.unwrap();
    assert!(
        client
            .trusted_profiles(&id(&server))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        client
            .resume_profile(&id(&server), &profiles[0].user_id)
            .await
            .unwrap_err(),
        SdkError::SignInRequired
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_session_sets_its_own_device_s_trust_and_auto_login() {
    let (server, client, _) = ready("sdk-set-trust").await;
    let alice = alice(&server, &client).await;
    alice.set_device_trust(None, true, true).await.unwrap();
    let devices = alice.devices().await.unwrap();
    assert!(devices[0].trusted && devices[0].auto_login, "{devices:?}");
    let profile = &client.trusted_profiles(&id(&server)).await.unwrap()[0];
    assert!(profile.auto_login);
    // Stopping ends the session here; the profile stays to sign in again.
    alice.set_device_trust(None, false, false).await.unwrap();
    let saved = client.saved_profiles(&id(&server)).await.unwrap();
    assert_eq!(saved[0].sign_in, ProfileSignIn::Password);
    assert!(
        client
            .trusted_profiles(&id(&server))
            .await
            .unwrap()
            .is_empty()
    );
    client.close().await;
    server.stop().await;
}

/// P4-03: a phone deletes the TV, not itself; the TV leaves its devices
/// and its session there needs a sign-in again.
#[tokio::test]
async fn a_session_deletes_another_of_its_user_s_devices() {
    let (server, phone, _) = ready("sdk-forget-device").await;
    let on_phone = alice(&server, &phone).await;
    let tv = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    let on_tv = alice(&server, &tv).await;
    assert!(matches!(
        on_phone.forget_device(&phone.id().parse().unwrap()).await,
        Err(SdkError::InvalidInput(_))
    ));
    assert!(matches!(
        on_phone
            .forget_device(&"ab".repeat(32).parse().unwrap())
            .await,
        Err(SdkError::NotFound(_))
    ));

    on_phone
        .forget_device(&tv.id().parse().unwrap())
        .await
        .unwrap();

    let devices = on_phone.devices().await.unwrap();
    assert!(
        devices.iter().all(|d| d.endpoint_id.to_string() != tv.id()),
        "{devices:?}"
    );
    assert_eq!(
        on_tv.libraries().await.unwrap_err(),
        SdkError::SignInRequired
    );
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_tv_s_request_to_be_remembered_is_the_approver_s_to_grant() {
    let (server, phone, _) = ready("sdk-trust-approval").await;
    let alice = alice(&server, &phone).await;
    let tv = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    for approve in [false, true] {
        let sign_in = tv.begin_device_sign_in(&id(&server), true).await.unwrap();
        assert!(sign_in.remember);
        let waiting = {
            let tv = tv.clone();
            let sign_in = sign_in.clone();
            tokio::spawn(async move { tv.await_device_sign_in(&sign_in).await })
        };
        assert!(
            alice
                .lookup_device_sign_in(&sign_in.code)
                .await
                .unwrap()
                .remember
        );
        alice
            .approve_device_sign_in(&sign_in.code, approve)
            .await
            .unwrap();
        let on_tv = waiting.await.unwrap().unwrap();
        assert_eq!(on_tv.remembered(), Some(approve));
    }
    tv.close().await;
    phone.close().await;
    server.stop().await;
}

/// The server's own playbacks, as playback debug lists them.
fn server_playbacks(server: &TestServer) -> Vec<spoolframe_server::playback::Snapshot> {
    server.debug.playbacks.snapshots()
}

/// Idle past the server's limit, as its sweep finds it.
fn idle_out(server: &TestServer) {
    server.clock.advance(support::PLAYBACK_IDLE);
    server.debug.playbacks.sweep();
}

/// Alice's movie, opened through the SDK's managed playback, at 42 s.
async fn managed_at_42(
    alice: &Session,
    selection: Option<Selection>,
) -> spoolframe_client_sdk::ManagedPlayback {
    let playback = alice
        .open_playback(movie().id(), selection, PlaybackOptions::default())
        .await
        .unwrap();
    playback.report_position(Duration::from_secs(42)).unwrap();
    playback.flush().await.unwrap();
    playback
}

/// A playback the server idled out (a pause longer than its limit) goes
/// on through the same SDK object, and the new playback is where the
/// viewer was.
#[tokio::test]
async fn a_managed_playback_idled_out_on_the_server_resumes_where_it_was() {
    let (server, client, _) = ready("sdk-resume-idle").await;
    let file = server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = managed_at_42(&alice, Some(Selection::default())).await;
    let old = playback.snapshot().handle;
    idle_out(&server);
    assert!(server_playbacks(&server).is_empty());
    assert_eq!(playback.read(0, 1000).await.unwrap(), file);
    assert_ne!(playback.snapshot().handle, old);
    playback.flush().await.unwrap();
    let open = server_playbacks(&server);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].position_ms, Some(42_000));
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// The server let the device's playbacks go (gone past the reconnect
/// grace, as after a server-side cleanup): the next read resumes.
#[tokio::test]
async fn a_managed_playback_whose_device_was_let_go_resumes() {
    let (server, client, _) = ready("sdk-resume-device").await;
    let file = server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = managed_at_42(&alice, Some(Selection::default())).await;
    assert_eq!(
        server
            .debug
            .playbacks
            .end_device(&client.id().parse().unwrap()),
        1
    );
    assert_eq!(playback.read(0, 1000).await.unwrap(), file);
    playback.flush().await.unwrap();
    let open = server_playbacks(&server);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].position_ms, Some(42_000));
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// A session that ended is not played on: the app is told to sign in,
/// and nothing is started on the server.
#[tokio::test]
async fn a_managed_playback_of_a_signed_out_session_is_not_resumed() {
    let (server, client, _) = ready("sdk-resume-signed-out").await;
    server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = managed_at_42(&alice, Some(Selection::default())).await;
    idle_out(&server);
    alice.sign_out().await.unwrap();
    assert_eq!(playback.read(0, 1000).await, Err(SdkError::SignInRequired));
    assert_eq!(playback.read(0, 1000).await, Err(SdkError::SignInRequired));
    assert!(server_playbacks(&server).is_empty());
    client.close().await;
    server.stop().await;
}

/// A playback that keeps dying is not started again and again: past the
/// bound the app is told it expired.
#[tokio::test]
async fn managed_playback_resumes_are_bounded() {
    let (server, client, _) = ready("sdk-resume-bounded").await;
    let file = server.write_media(1000);
    let alice = alice(&server, &client).await;
    let playback = managed_at_42(&alice, Some(Selection::default())).await;
    for _ in 0..spoolframe_client_sdk::ManagedPlayback::MAX_RESUMES {
        idle_out(&server);
        assert_eq!(playback.read(0, 1000).await.unwrap(), file);
    }
    idle_out(&server);
    assert_eq!(
        playback.read(0, 1000).await.map(|b| b.len()),
        Err(SdkError::PlaybackExpired)
    );
    assert!(server_playbacks(&server).is_empty());
    client.close().await;
    server.stop().await;
}

/// Every byte of HLS segment `n`, read through the managed playback.
async fn whole_segment(playback: &spoolframe_client_sdk::ManagedPlayback, n: u32) -> u64 {
    let mut got = 0;
    loop {
        let chunk = playback.read_segment(0, n, got, MAX_READ).await.unwrap();
        got += chunk.bytes.len() as u64;
        if chunk.complete && got == chunk.size {
            return got;
        }
    }
}

/// HLS after the server idled the playback out: the playlist is the same
/// and the next segment is read from the new playback, with no error for
/// the player to handle.
#[tokio::test]
async fn an_hls_managed_playback_idled_out_reads_on() {
    let (server, client, alice) =
        converting("sdk-resume-hls", support::hls_capabilities(), false).await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let media = playback.manifest(ManifestKind::Media, 0).await.unwrap();
    assert!(whole_segment(&playback, 0).await > 0);
    assert!(whole_segment(&playback, 1).await > 0);
    let old = playback.snapshot().handle;
    idle_out(&server);
    assert!(whole_segment(&playback, 2).await > 0);
    assert_ne!(playback.snapshot().handle, old);
    assert_eq!(
        playback.manifest(ManifestKind::Media, 0).await.unwrap(),
        media
    );
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// A progressive encode started again begins at the viewer's position:
/// its reader is told where, and the new output is the rest of the film.
#[tokio::test]
async fn a_progressive_managed_playback_idled_out_says_where_it_resumed() {
    let (server, client, alice) = converting(
        "sdk-resume-progressive",
        support::progressive_capabilities(),
        false,
    )
    .await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let source = playback.snapshot();
    let whole = read_all(&alice, &source.handle, source.epoch).await;
    playback.report_position(Duration::from_secs(6)).unwrap();
    playback.flush().await.unwrap();
    idle_out(&server);
    assert_eq!(
        playback.read_chunk(&source, 0, MAX_READ).await,
        Err(SdkError::PlaybackResumed {
            at: Duration::from_secs(6)
        })
    );
    let next = playback.snapshot();
    assert_ne!(next.handle, source.handle);
    let rest = read_all(&alice, &next.handle, next.epoch).await;
    assert!(
        rest.len() < whole.len(),
        "{} of {}",
        rest.len(),
        whole.len()
    );
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// Direct reads tell the session how fast its link is (P6-06), and the
/// next playback starts from it.
#[tokio::test]
async fn direct_reads_give_the_session_its_link_rate() {
    let (server, client, _) = ready("sdk-link-rate").await;
    server.write_media(16 << 20);
    let alice = alice(&server, &client).await;
    assert_eq!(alice.link_rate(), None);
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let bytes = playback.read(0, 8 << 20).await.unwrap();
    assert_eq!(bytes.len(), 8 << 20);
    assert!(alice.link_rate().is_some_and(|rate| rate > 0));
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// A limit the plan already fits changes nothing, and the playback's
/// controls go on with the revision the server has: a subtitle change
/// after it is not a conflict.
#[tokio::test]
async fn a_limit_the_plan_fits_leaves_the_playback_and_its_controls() {
    let (server, client, _) = ready("sdk-link-limit-fits").await;
    server.write_media(1 << 20);
    let alice = alice(&server, &client).await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let before = playback.snapshot();
    let after = playback.limit(10_000_000_000).await.unwrap();
    assert_eq!(after, before);
    playback
        .change_subtitle(None, Default::default(), Duration::ZERO)
        .await
        .unwrap();
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// An Auto playback over HLS that encodes is a ladder (PX-21): the SDK
/// reads its multivariant playlist and a rung's segments by the rung's
/// number, as the Apple bridge maps `v{n}/` to it.
#[tokio::test]
async fn a_ladder_s_rungs_are_read_by_their_number() {
    let dir = support::fresh_dir("sdk-ladder").await;
    std::fs::create_dir_all(&dir).unwrap();
    let options = support::ServerOptions {
        ffmpeg: crate::encode::ladder_ffmpeg(&dir),
        ..support::ServerOptions::default()
    };
    let server = TestServer::start_with(dir, options).await;
    server.write_media(1 << 20);
    server.add_user("alice", "correct horse", None).await;
    let storage = Arc::new(MemoryStorage::default());
    let client = client_with(&server, &storage, support::hls_capabilities()).await;
    let alice = alice(&server, &client).await;
    let playback = alice
        .open_playback(movie().id(), None, PlaybackOptions::default())
        .await
        .unwrap();
    let PlaybackPlan::Converted { ladder, .. } = playback.snapshot().plan else {
        panic!("not converted: {:?}", playback.snapshot().plan);
    };
    assert!(ladder.len() > 1, "{ladder:?}");
    let text = playback
        .manifest(ManifestKind::Multivariant, 0)
        .await
        .unwrap();
    // No link measured: the player starts on the lowest rung.
    let lowest = ladder.len() as u32 - 1;
    assert!(text.contains(&format!("\nv{lowest}/media.m3u8")), "{text}");
    let segment = loop {
        let chunk = playback.read_segment(lowest, 1, 0, MAX_READ).await.unwrap();
        if chunk.complete {
            break chunk.bytes;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(segment, b"seg1");
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// P7-04, P7-09: the phone holding two identities' roots ties alice's
/// account to both, and the account lists them with their dates; tying one
/// again changes nothing, and severing one leaves the other.
#[tokio::test]
async fn the_phone_ties_the_account_to_its_identities_and_severs_one() {
    let (server, client, _) = ready("sdk-tie-root").await;
    let alice = alice(&server, &client).await;
    let (first, _phrase) = client.portable().create("Alice").await.unwrap();
    let (second, _phrase) = client.portable().create("Alice too").await.unwrap();
    assert_eq!(alice.tie_info().await.unwrap(), []);
    alice.tie(first).await.unwrap();
    alice.tie(second).await.unwrap();
    let ties = alice.tie_info().await.unwrap();
    let ids: Vec<_> = ties.iter().map(|t| t.id).collect();
    assert!(
        ids.len() == 2 && ids.contains(&first) && ids.contains(&second),
        "{ties:?}"
    );
    assert!(
        ties.iter()
            .all(|t| t.tied_at > 0 && t.last_used_at.is_none())
    );
    alice.tie(first).await.unwrap();
    assert_eq!(alice.tie_info().await.unwrap(), ties);
    alice.untie(first).await.unwrap();
    let left: Vec<_> = alice
        .tie_info()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(left, [second]);
    assert!(matches!(
        alice.untie(first).await,
        Err(SdkError::NotFound(_))
    ));
}

/// A TV that never sees the root ties with the credential the phone gave
/// it; another account here cannot then take the same identity.
#[tokio::test]
async fn a_device_ties_with_its_credential_and_the_identity_is_taken_after() {
    let (server, tv, _) = ready("sdk-tie-device").await;
    let phone = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    let (identity, _phrase) = phone.portable().create("Alice").await.unwrap();
    let key = tv.portable().device_key(identity).await.unwrap();
    let credential = phone
        .portable()
        .issue_credential(identity, key, Some("TV"))
        .await
        .unwrap();
    tv.portable().install_credential(credential).await.unwrap();

    let alice = alice(&server, &tv).await;
    alice.tie(identity).await.unwrap();
    let tied: Vec<_> = alice
        .tie_info()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(tied, [identity]);

    let bob = phone
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    assert_eq!(bob.tie(identity).await, Err(SdkError::PortableIdTaken));
}

/// An admin makes an invite in the app (PX-44): after confirming it is
/// them, it is listed as made on this device, and a revoke takes it off
/// the list. A consumer is told it is an admin's.
#[tokio::test]
async fn an_admin_makes_and_revokes_an_invite_in_the_app() {
    use spoolframe_client_sdk::{InviteKind, InviteOrigin, InviteSpec};
    let (server, client, _) = ready("sdk-invites").await;
    server
        .store
        .set_role("alice", spoolframe_client_sdk::types::Role::Admin)
        .await
        .unwrap();
    let alice = alice(&server, &client).await;
    let spec = InviteSpec {
        kind: InviteKind::CreateUser,
        note: Some("Mum".into()),
        uses: Some(4),
        expires_in: Some(Duration::from_secs(2 * 24 * 3600)),
        role: None,
    };
    let made = alice.create_invite(spec.clone()).await.unwrap();
    assert_eq!(made.kind, InviteKind::CreateUser);
    assert_eq!(made.uses, 4);
    // PX-45: the share sheet's and Copy's link is the https form of the
    // QR code's, and reads as the same invite.
    assert!(
        made.link.starts_with("spoolframe://invite?"),
        "{}",
        made.link
    );
    assert!(
        made.share_link.starts_with("https://spoolframe.app/i#"),
        "{}",
        made.share_link
    );
    assert_eq!(made.copy_string, made.share_link);
    let parse = spoolframe_protocol::invite::parse_link;
    assert_eq!(parse(&made.share_link), parse(&made.link));
    for link in [&made.link, &made.share_link] {
        let read = client.read_invite(link).await.unwrap();
        assert!(read.has_code);
    }

    let listed = alice.invites().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, made.id);
    assert_eq!((listed[0].uses, listed[0].used), (4, 0));
    assert_eq!(listed[0].created_by.display_name, "Alice");
    assert_eq!(
        listed[0].created_from,
        InviteOrigin::Device {
            name: Some("living room".into()),
            platform: spoolframe_client_sdk::types::Platform::Tvos,
            this_device: true,
        }
    );
    alice.revoke_invite(&made.id).await.unwrap();
    assert!(alice.invites().await.unwrap().is_empty());
    assert!(matches!(
        alice.revoke_invite(&made.id).await,
        Err(SdkError::NotFound(_))
    ));

    let bob = client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    assert_eq!(bob.invites().await, Err(SdkError::AdminRequired));
    assert_eq!(bob.create_invite(spec).await, Err(SdkError::AdminRequired));
}

/// Past the recent window, making an invite asks for a confirmation; the
/// password gives it.
#[tokio::test]
async fn an_old_session_confirms_before_it_makes_an_invite() {
    use spoolframe_client_sdk::{InviteKind, InviteSpec};
    let (server, client, _) = ready("sdk-invites-confirm").await;
    server
        .store
        .set_role("alice", spoolframe_client_sdk::types::Role::Admin)
        .await
        .unwrap();
    let alice = alice(&server, &client).await;
    crate::recent_admin::age(&server.dir, "alice").await;
    let spec = InviteSpec {
        kind: InviteKind::PortableAccount,
        note: None,
        uses: None,
        expires_in: None,
        role: None,
    };
    assert_eq!(
        alice.create_invite(spec.clone()).await,
        Err(SdkError::RecentSignInRequired)
    );
    alice.confirm_password("correct horse").await.unwrap();
    let made = alice.create_invite(spec).await.unwrap();
    assert_eq!(made.kind, InviteKind::PortableAccount);
    assert_eq!(
        client.read_invite(&made.link).await.unwrap().kind,
        spoolframe_client_sdk::InviteLinkKind::PortableAccount
    );
}

/// What an item's page shows comes through the SDK as the server sends
/// it: a movie's year, release date and cast, a show's last airing, an
/// episode's year and air date.
#[tokio::test]
async fn an_item_s_dates_and_cast_come_through_the_sdk() {
    let (server, client, _) = ready("item-page").await;
    let alice = alice(&server, &client).await;
    let Item::Movie(m) = alice.item(movie().id()).await.unwrap().item else {
        panic!("not a movie");
    };
    assert_eq!(
        (m.year, m.release_date),
        (Some(1979), CalendarDate::new(1979, 5, 25))
    );
    let cast: Vec<_> = m
        .cast
        .iter()
        .map(|c| (c.id.to_string(), c.role, c.character.as_deref()))
        .collect();
    assert_eq!(
        cast,
        [
            (
                "plex:actor-13434".to_owned(),
                PersonRole::Actor,
                Some("Ripley")
            ),
            ("plex:director-20469".to_owned(), PersonRole::Director, None),
        ]
    );
    let Item::Show(s) = alice.item(show().id()).await.unwrap().item else {
        panic!("not a show");
    };
    assert_eq!(s.last_aired, CalendarDate::new(2022, 4, 8));
    let Item::Episode(e) = alice
        .item(episode("15", "14", 2, 1).id())
        .await
        .unwrap()
        .item
    else {
        panic!("not an episode");
    };
    assert_eq!(
        (e.year, e.air_date),
        (Some(2015), CalendarDate::new(2015, 11, 23))
    );
    client.close().await;
    server.stop().await;
}

/// PX-40: two devices of one user see each other's pins and edits as
/// events; an edit made on a revision the other overtook is a typed
/// conflict; an item's details carry its playlists.
#[tokio::test]
async fn two_devices_see_each_other_s_playlist_changes() {
    use spoolframe_client_sdk::{Kinds, PlaylistChange, PlaylistEdit, Visibility};
    let (server, phone, _) = ready("playlists-two-devices").await;
    let laptop = client_on(&server, &Arc::new(MemoryStorage::default())).await;
    let on_phone = alice(&server, &phone).await;
    let on_laptop = alice(&server, &laptop).await;
    let episodes = Kinds {
        movies: false,
        episodes: true,
        tracks: false,
    };
    let made = on_phone
        .create_playlist("Heists", episodes, Visibility::Personal)
        .await
        .unwrap();
    let revision = on_phone
        .edit_playlist(
            &spoolframe_protocol::PlaylistId::from(made.id.as_str()),
            made.revision,
            vec![PlaylistEdit::Add {
                id: show().id().clone(),
                before: None,
            }],
        )
        .await
        .unwrap()
        .revision;
    // The laptop shows its playlists, and so is told of changes.
    assert_eq!(on_laptop.playlists().await.unwrap().playlists.len(), 1);
    let mut laptop_events = laptop.playlist_events();
    let mut phone_events = phone.playlist_events();
    on_phone
        .pin_playlist(&spoolframe_protocol::PlaylistId::from(made.id.as_str()), 0)
        .await
        .unwrap();
    let told = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = laptop_events.recv().await.unwrap();
            if event.change == PlaylistChange::PinsChanged {
                return event;
            }
        }
    })
    .await
    .expect("the laptop was not told of the pin");
    assert_eq!(told.server, id(&server));
    let listed = on_laptop.playlists().await.unwrap();
    assert_eq!(listed.playlists[0].pinned, Some(0));

    let page = on_laptop
        .playlist(
            &spoolframe_protocol::PlaylistId::from(made.id.as_str()),
            0,
            10,
        )
        .await
        .unwrap();
    let first = page.entries[0].entry;
    on_laptop
        .edit_playlist(
            &spoolframe_protocol::PlaylistId::from(made.id.as_str()),
            revision,
            vec![PlaylistEdit::Remove { entry: first }],
        )
        .await
        .unwrap();
    let changed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let PlaylistChange::Changed { id, .. } = phone_events.recv().await.unwrap().change {
                return id;
            }
        }
    })
    .await
    .expect("the phone was not told of the edit");
    assert_eq!(changed, made.id.as_str());
    let refused = on_phone
        .edit_playlist(
            &spoolframe_protocol::PlaylistId::from(made.id.as_str()),
            revision,
            vec![PlaylistEdit::Move {
                entry: first,
                before: None,
            }],
        )
        .await;
    assert!(
        matches!(refused, Err(SdkError::PlaylistConflict { revision: now }) if now > revision),
        "{refused:?}"
    );
    let detail = on_phone.item(show().id()).await.unwrap();
    assert_eq!(detail.playlists.len(), 1);
    phone.close().await;
    laptop.close().await;
    server.stop().await;
}

/// PX-43: a session has Liked and All, first; `like` and `unlike` change Liked, and an album's details
/// carry its heart and its liked tracks.
#[tokio::test]
async fn the_sdk_likes_an_album_and_reads_its_hearts() {
    use spoolframe_client_sdk::{Builtin, Liked};
    use spoolframe_types::{MediaId, MediaKind, Namespace};
    let (server, phone, _) = ready("liked-sdk").await;
    server.catalog.serve_music();
    let session = alice(&server, &phone).await;
    let album = MediaId::new(Namespace::Plex, MediaKind::Album, "31").unwrap();
    let track = MediaId::new(Namespace::Plex, MediaKind::Track, "32").unwrap();
    let liked = session.like(std::slice::from_ref(&album)).await.unwrap();
    assert_eq!(liked.builtin, Some(Builtin::Liked));
    let listed = session.playlists().await.unwrap().playlists;
    assert_eq!(listed[0].builtin, Some(Builtin::Liked));
    assert_eq!(listed[1].builtin, Some(Builtin::All));
    let detail = session.item(&album).await.unwrap();
    assert_eq!(detail.liked, Some(Liked::All));
    assert_eq!(detail.liked_children.len(), 2);
    session.unlike(std::slice::from_ref(&track)).await.unwrap();
    let detail = session.item(&album).await.unwrap();
    assert_eq!(detail.liked, Some(Liked::Some));
    phone.close().await;
    server.stop().await;
}

/// An app with `ClientOptions`' defaults, which name no feature, has
/// playlists and Liked: they are base protocol.
#[tokio::test]
async fn an_app_with_the_default_options_has_playlists_and_liked() {
    let server = TestServer::start("default-options").await;
    server.catalog.serve_music();
    server
        .add_user("alice", "correct horse", Some("Alice"))
        .await;
    let options = spoolframe_client_sdk::ClientOptions {
        lan_discovery: false,
        ..spoolframe_client_sdk::ClientOptions::default()
    };
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        device(mkv_capabilities()),
        options,
    )
    .await
    .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    pin(&client, &server).await;
    let session = alice(&server, &client).await;
    let builtins: Vec<_> = session
        .playlists()
        .await
        .unwrap()
        .playlists
        .iter()
        .map(|p| p.builtin)
        .collect();
    assert_eq!(
        builtins,
        [
            Some(spoolframe_client_sdk::Builtin::Liked),
            Some(spoolframe_client_sdk::Builtin::All)
        ]
    );
    client.close().await;
    server.stop().await;
}

/// The Apple app's path, end to end: the SDK's managed playback of an
/// HLS conversion with a subtitle file beside the film picked (a
/// download), served by the HLS bridge with the item's every subtitle as
/// its menu. The master AVPlayer reads has one option per track, the
/// picked one the server's rendition, and no closed captions.
#[tokio::test]
async fn the_bridge_master_of_an_external_pick_has_an_option_per_track() {
    use spoolframe_client_sdk::types::SubtitleFormat;
    use spoolframe_hls_bridge::{Bridge, Kind, MenuEntry, Stream};
    let capabilities = ClientCapabilities {
        subtitles: [SubtitleFormat::WebVtt].into(),
        ..support::hls_capabilities()
    };
    let (server, client, alice) = converting("sdk-bridge-menu", capabilities, false).await;
    const SRT: &str = "1\n00:00:01,000 --> 00:00:02,000\nOne\n\n";
    server.add_text_track(SRT, "subrip");
    std::fs::write(server.media.with_extension("en.srt"), SRT).unwrap();
    let tracks = alice.tracks(movie().id()).await.unwrap();
    assert_eq!(tracks.subtitles.len(), 2, "{tracks:?}");
    let external = tracks.subtitles.iter().position(|s| s.external).unwrap() as u32;
    let playback = alice
        .open_playback(
            movie().id(),
            Some(Selection {
                audio: Some(0),
                subtitle: Some(external),
            }),
            PlaybackOptions::default(),
        )
        .await
        .unwrap();

    let bridge = Bridge::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let serving = bridge.clone();
    tokio::spawn(async move { serving.serve(listener).await });
    let token = bridge
        .register(Stream::new(
            AppSource(playback.clone()),
            Kind::hls(),
            Some(external),
            Default::default(),
        ))
        .unwrap();
    let menu = tracks
        .subtitles
        .iter()
        .enumerate()
        .map(|(index, track)| MenuEntry {
            index: index as u32,
            name: track
                .title
                .clone()
                .unwrap_or_else(|| format!("Track {index}")),
            language: track.language.clone(),
            forced: track.forced,
        })
        .collect();
    assert!(bridge.set_menu(&token, menu));
    let master = reqwest::get(format!("http://{addr}/{token}/master.m3u8"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let options: Vec<&str> = master
        .lines()
        .filter(|l| l.starts_with("#EXT-X-MEDIA:TYPE=SUBTITLES"))
        .collect();
    assert_eq!(options.len(), tracks.subtitles.len(), "{master}");
    for (index, option) in options.iter().enumerate() {
        let playing = index as u32 == external;
        assert_eq!(option.contains("DEFAULT=YES"), playing, "{master}");
        assert_eq!(
            option.contains("URI=\"subtitles.m3u8\""),
            playing,
            "{master}"
        );
    }
    assert!(
        master
            .lines()
            .filter(|l| l.starts_with("#EXT-X-STREAM-INF:"))
            .all(|l| l.contains("CLOSED-CAPTIONS=NONE")),
        "{master}"
    );
    let cues = reqwest::get(format!("http://{addr}/{token}/subs1.vtt"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(cues.contains("One"), "{cues}");
    playback.close().await.unwrap();
    client.close().await;
    server.stop().await;
}

/// The bridge's source over the SDK's managed playback, as the app's
/// (`spoolframe_hls_bridge::SdkSource`) reads playlists and subtitle
/// segments. Not that type itself: its `sdk` feature here would put the
/// SDK in the server's own build. Media segments are not read through it.
struct AppSource(spoolframe_client_sdk::ManagedPlayback);

impl spoolframe_hls_bridge::Source for AppSource {
    type Snapshot = spoolframe_client_sdk::Playback;
    type Segment = NoSegment;

    fn changes(&self) -> tokio::sync::watch::Receiver<Self::Snapshot> {
        self.0.changes()
    }

    fn replanned(&self) -> bool {
        false
    }

    async fn read(&self, _: u64, _: u64) -> Result<Vec<u8>, spoolframe_hls_bridge::Error> {
        Err(not_read())
    }

    async fn manifest(
        &self,
        kind: spoolframe_hls_bridge::ManifestKind,
        variant: u32,
    ) -> Result<String, spoolframe_hls_bridge::Error> {
        let kind = match kind {
            spoolframe_hls_bridge::ManifestKind::Multivariant => ManifestKind::Multivariant,
            spoolframe_hls_bridge::ManifestKind::Media => ManifestKind::Media,
            spoolframe_hls_bridge::ManifestKind::Subtitles => ManifestKind::Subtitles,
        };
        self.0
            .manifest(kind, variant)
            .await
            .map_err(|e| spoolframe_hls_bridge::Error::Other(e.to_string()))
    }

    async fn read_segment(
        &self,
        _: u32,
        _: u32,
        _: u64,
        _: u64,
    ) -> Result<spoolframe_hls_bridge::Chunk, spoolframe_hls_bridge::Error> {
        Err(not_read())
    }

    async fn segment_stream(
        &self,
        _: u32,
        _: u32,
        _: u64,
        _: u64,
    ) -> Result<NoSegment, spoolframe_hls_bridge::Error> {
        Err(not_read())
    }

    async fn read_subtitle_segment(
        &self,
        n: u32,
    ) -> Result<spoolframe_hls_bridge::Subtitle, spoolframe_hls_bridge::Error> {
        loop {
            match self.0.read_subtitle_segment(n).await {
                Ok(subtitle) => {
                    return Ok(spoolframe_hls_bridge::Subtitle {
                        bytes: subtitle.bytes,
                    });
                }
                Err(SdkError::SubtitleNotReady { .. }) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(spoolframe_hls_bridge::Error::Other(e.to_string())),
            }
        }
    }
}

fn not_read() -> spoolframe_hls_bridge::Error {
    spoolframe_hls_bridge::Error::Other("media is not read in this test".into())
}

/// No media segment is read through [`AppSource`].
struct NoSegment;

impl spoolframe_hls_bridge::Segment for NoSegment {
    fn sent(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        0
    }

    fn complete(&self) -> bool {
        true
    }

    fn epoch(&self) -> u32 {
        0
    }

    async fn next(&mut self) -> Result<Option<Vec<u8>>, spoolframe_hls_bridge::Error> {
        Ok(None)
    }

    async fn reopen(&self, _: u64) -> Result<Self, spoolframe_hls_bridge::Error> {
        Err(not_read())
    }
}

/// "Confirm it's you" for a user with no app passkey is their password,
/// and the password confirms them.
#[tokio::test]
async fn a_user_with_no_passkey_confirms_with_their_password() {
    let (server, client, _) = ready("sdk-reauth").await;
    let alice = alice(&server, &client).await;
    assert_eq!(
        alice.reauth_options().await.unwrap(),
        spoolframe_client_sdk::Reauth::Password
    );
    alice.confirm_password("correct horse").await.unwrap();
    client.close().await;
    server.stop().await;
}

/// A profile says whether its user is the server's admin: kept at
/// sign-in, so "Who's watching" shows it offline too, and again when the
/// device next asks the server who they are.
#[tokio::test]
async fn a_saved_profile_knows_its_user_is_the_admin() {
    let (server, client, _) = ready("sdk-admin-profile").await;
    server
        .store
        .set_role("alice", spoolframe_types::Role::Admin)
        .await
        .unwrap();
    alice(&server, &client).await;
    client
        .sign_in(&id(&server), "bob", "battery staple", false)
        .await
        .unwrap();
    let admins = |profiles: Vec<spoolframe_client_sdk::SavedProfile>| {
        profiles
            .into_iter()
            .map(|p| (p.username, p.admin))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        admins(client.saved_profiles(&id(&server)).await.unwrap()),
        [("alice".to_owned(), true), ("bob".to_owned(), false)]
    );
    let watching = client.whos_watching(&id(&server)).await.unwrap();
    let rows: Vec<_> = watching
        .profiles
        .iter()
        .map(|p| (p.username.as_str(), p.admin))
        .collect();
    assert_eq!(rows, [("alice", true), ("bob", false)]);

    // Bob is made admin and Alice not: the device learns it when it asks.
    server
        .store
        .set_role("bob", spoolframe_types::Role::Admin)
        .await
        .unwrap();
    server
        .store
        .set_role("alice", spoolframe_types::Role::Consumer)
        .await
        .unwrap();
    client.profiles(&id(&server)).await.unwrap();
    assert_eq!(
        admins(client.saved_profiles(&id(&server)).await.unwrap()),
        [("alice".to_owned(), false), ("bob".to_owned(), true)]
    );
    client.close().await;
    server.stop().await;
}

/// A playback's audio changed through the SDK is planned again and kept
/// as the person's pick: the next start of the item plays it.
#[tokio::test]
async fn an_audio_change_through_the_sdk_is_kept_for_the_next_start() {
    use spoolframe_client_sdk::TrackReason;
    let (server, first, _) = ready("sdk-audio-change").await;
    first.close().await;
    server.write_episode("15");
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    capabilities
        .audio
        .extend([AudioCodec::Aac, AudioCodec::Ac3]);
    let client = client_with(&server, &Arc::default(), capabilities).await;
    let alice = alice(&server, &client).await;
    let id = episode("15", "14", 2, 1).id().clone();
    let playback = alice
        .open_playback(&id, None, PlaybackOptions::default())
        .await
        .unwrap();
    let started = playback.snapshot();
    let other = match started.chosen.as_ref().and_then(|c| c.selection.audio) {
        Some(0) => 1,
        _ => 0,
    };
    let changed = playback
        .change_audio(other, BitmapSubtitles::Auto, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        changed.chosen.as_ref().and_then(|c| c.selection.audio),
        Some(other)
    );
    playback.close().await.unwrap();

    let again = alice.start_playback(&id, None).await.unwrap();
    let chosen = again.chosen.expect("chosen tracks");
    assert_eq!(chosen.selection.audio, Some(other));
    assert_eq!(chosen.audio, TrackReason::Override);
    client.close().await;
    server.stop().await;
}

/// An app that did not name `spoolframe:change-audio` is told so by the
/// SDK, and nothing is sent.
#[tokio::test]
async fn an_audio_change_without_the_feature_is_feature_off() {
    use spoolframe_protocol::Feature;
    let (server, first, _) = ready("sdk-audio-change-off").await;
    first.close().await;
    server.write_episode("15");
    let mut capabilities = mkv_capabilities();
    capabilities.video.insert(VideoCodec::H264);
    let options = spoolframe_client_sdk::ClientOptions {
        lan_discovery: false,
        features: spoolframe_client_sdk::default_features() - Feature::ChangeAudio,
        ..spoolframe_client_sdk::ClientOptions::default()
    };
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        device(capabilities),
        options,
    )
    .await
    .unwrap();
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id(&server), addrs).unwrap();
    pin(&client, &server).await;
    let alice = alice(&server, &client).await;
    let id = episode("15", "14", 2, 1).id().clone();
    let playback = alice
        .open_playback(&id, None, PlaybackOptions::default())
        .await
        .unwrap();
    let refused = playback
        .change_audio(1, BitmapSubtitles::Auto, Duration::ZERO)
        .await;
    assert!(
        matches!(
            refused,
            Err(SdkError::FeatureOff {
                feature: Feature::ChangeAudio
            })
        ),
        "{refused:?}"
    );
    client.close().await;
    server.stop().await;
}
