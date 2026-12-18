//! Starting a download that is on this device already: what it hands
//! back for a profile that is locked here.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_protocol::{SessionId, UserSummary};
use spoolframe_types::Role;

use super::*;
use crate::storage::MemoryStorage;
use crate::test_fixtures::{device, movie};

const ALICE: &str = "local:alice";

/// A client keeping downloads in a directory of `test`'s own.
async fn client(test: &str) -> Client {
    let dir = std::env::temp_dir().join(format!("sf-sdk-start-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = crate::ClientOptions {
        lan_discovery: false,
        downloads_dir: Some(dir),
        ..crate::ClientOptions::default()
    };
    Client::open_with_options(Arc::new(MemoryStorage::default()), device(), options)
        .await
        .unwrap()
}

/// Alice's session on a server no one answers for: whatever it asks the
/// server fails, as offline.
fn alice(client: &Client) -> Session {
    Session {
        client: client.clone(),
        server: iroh::SecretKey::generate().public(),
        token: SessionId::from("stub-session"),
        user: UserSummary {
            user_id: ALICE.into(),
            display_name: "alice".into(),
            username: "alice".into(),
            role: Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        },
        can_leave: true,
        remembered: None,
        password_change_required: Arc::default(),
    }
}

/// A finished film of alice's, held by her, on `session`'s server.
fn film(session: &Session) -> Manifest {
    let id: MediaId = "plex:movie:1".parse().unwrap();
    let server = session.server();
    let key = store::key_of(
        &server.to_string(),
        EntryKind::Film,
        &id,
        &DownloadSource::Original,
        &DownloadTracks::All,
    );
    let mut m = Store::manifest(
        EntryKind::Film,
        key,
        crate::client::parse_server_key(&server.to_string()).unwrap(),
        ALICE.into(),
        "alice".into(),
        movie("plex:movie:1", "Arrival"),
        MediaTracks::default(),
        DownloadSource::Original,
        DownloadTracks::All,
        LocalWatch::default(),
        1,
    );
    m.phase = DownloadPhase::Done;
    m
}

/// Alice's profile is shown and locked on this device, and she downloaded
/// the film before: starting it again is refused, as reading it is, not
/// answered with its file.
#[tokio::test]
async fn a_locked_profile_starting_its_own_download_again_gets_no_file() {
    let client = client("locked").await;
    let session = alice(&client);
    let m = film(&session);
    let shared = client.inner.downloads.clone();
    shared.store().unwrap().write(&m).unwrap();
    shared.locks.seen(
        &session.server(),
        &spoolframe_protocol::UserId::from(ALICE),
        true,
    );
    let downloads = client.downloads();
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    assert!(downloads.profile_locked());
    let started = tokio::time::timeout(
        Duration::from_secs(30),
        downloads.start(
            &session,
            m.item.id(),
            DownloadSource::Original,
            DownloadTracks::All,
        ),
    )
    .await
    .expect("refused without waiting on the server");
    assert!(
        matches!(started, Err(SdkError::ProfileLocked)),
        "{started:?}"
    );
    client.close().await;
}

/// Unlocked by its owner, the same profile has its download back.
#[tokio::test]
async fn an_unlocked_profile_starting_its_own_download_again_gets_it() {
    let client = client("unlocked").await;
    let session = alice(&client);
    let m = film(&session);
    let shared = client.inner.downloads.clone();
    shared.store().unwrap().write(&m).unwrap();
    shared.locks.seen(
        &session.server(),
        &spoolframe_protocol::UserId::from(ALICE),
        true,
    );
    let downloads = client.downloads();
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    downloads.unlock_offline_by_owner().unwrap();
    let started = downloads
        .start(
            &session,
            m.item.id(),
            DownloadSource::Original,
            DownloadTracks::All,
        )
        .await
        .unwrap();
    assert_eq!(started.key, m.key);
    client.close().await;
}

/// A client keeping downloads in a directory of `test`'s own, and the
/// catalog reads it makes.
async fn caching_client(test: &str) -> Client {
    let dir = std::env::temp_dir().join(format!("sf-sdk-start-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = crate::ClientOptions {
        lan_discovery: false,
        downloads_dir: Some(dir),
        catalog_cache: Some(crate::CacheConfig::default()),
        ..crate::ClientOptions::default()
    };
    Client::open_with_options(Arc::new(MemoryStorage::default()), device(), options)
        .await
        .unwrap()
}

/// Codex review of 0.21.3: what the catalog cache kept of the film is no
/// answer to whether the server has the profile locked now. Starting her
/// own download again asks the server (no server here, so nothing is
/// learnt of the film), not the cache, whose answer would be taken as the
/// server's and give her the watch it kept.
#[tokio::test]
async fn starting_ones_own_download_again_asks_the_server_not_the_cache() {
    use crate::catalog_cache::Value;
    let client = caching_client("uncached").await;
    let session = alice(&client);
    let mut m = film(&session);
    m.watches.clear();
    let shared = client.inner.downloads.clone();
    shared.store().unwrap().write(&m).unwrap();
    let detail = crate::ItemDetail {
        item: m.item.clone(),
        children: Vec::new(),
        markers: Vec::new(),
        playlists: Vec::new(),
        liked: None,
        liked_children: Vec::new(),
        copies: None,
        show_type: None,
    };
    session
        .cached(
            crate::CatalogKey::Item(m.item.id().clone()),
            move |_| {
                let detail = detail.clone();
                async move { Ok(detail) }
            },
            |detail| Value::Item(Box::new(detail)),
            |value| match value {
                Value::Item(detail) => Some(*detail),
                _ => None,
            },
        )
        .await
        .unwrap();
    client
        .downloads()
        .start(
            &session,
            m.item.id(),
            DownloadSource::Original,
            DownloadTracks::All,
        )
        .await
        .unwrap();
    let now = shared.store().unwrap().find(&m.key).unwrap();
    assert!(
        !now.watches
            .contains_key(&spoolframe_protocol::UserId::from(ALICE)),
        "{:?}",
        now.watches
    );
    client.close().await;
}

/// Codex review of 0.21.3: alice's profile, open when she starts her own
/// download again, is locked again (another profile chosen and hers
/// again) while the start waits on the server: the file is not handed
/// back.
#[tokio::test]
async fn a_profile_locked_while_a_start_waits_gets_no_file() {
    let client = client("relocked").await;
    let session = alice(&client);
    let m = film(&session);
    let shared = client.inner.downloads.clone();
    shared.store().unwrap().write(&m).unwrap();
    shared.locks.seen(
        &session.server(),
        &spoolframe_protocol::UserId::from(ALICE),
        true,
    );
    let downloads = client.downloads();
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    downloads.unlock_offline_by_owner().unwrap();
    // Held: the start waits, past its check on entry, before it writes.
    let writing = shared.manifests.lock().await;
    let starting = tokio::spawn({
        let (downloads, session, id) = (downloads.clone(), session.clone(), m.item.id().clone());
        async move {
            downloads
                .start(&session, &id, DownloadSource::Original, DownloadTracks::All)
                .await
        }
    });
    // The start, run up to its first wait: past its check on entry.
    tokio::time::sleep(Duration::from_millis(200)).await;
    downloads.set_profile(
        &session.server(),
        &spoolframe_protocol::UserId::from("local:bob"),
    );
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    assert!(downloads.profile_locked());
    drop(writing);
    let started = tokio::time::timeout(Duration::from_secs(30), starting)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(started, Err(SdkError::ProfileLocked)),
        "{started:?}"
    );
    client.close().await;
}

/// Opus review of 0.21.3: music started again by a profile locked here
/// is refused as a film's start is, not answered with its tracks' files.
#[tokio::test]
async fn a_locked_profile_starting_music_gets_no_files() {
    let client = client("locked-music").await;
    let session = alice(&client);
    let shared = client.inner.downloads.clone();
    shared.locks.seen(
        &session.server(),
        &spoolframe_protocol::UserId::from(ALICE),
        true,
    );
    let downloads = client.downloads();
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    let started = tokio::time::timeout(
        Duration::from_secs(30),
        downloads.start_music(
            &session,
            MusicTarget::Album {
                id: "plex:album:1".parse().unwrap(),
            },
        ),
    )
    .await
    .expect("refused without waiting on the server");
    assert!(
        matches!(started, Err(SdkError::ProfileLocked)),
        "{started:?}"
    );
    client.close().await;
}

/// Codex review of 0.21.3: alice starts her own film again, and while
/// the server is asked she lets go of it and bob keeps it. It is not hers
/// any more: taken on again only as anyone's is, with the server's word,
/// which this server never gives.
#[tokio::test]
async fn a_download_let_go_of_while_its_start_waits_is_not_taken_back_unasked() {
    let client = client("let-go").await;
    let session = alice(&client);
    let m = film(&session);
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    store.write(&m).unwrap();
    let downloads = client.downloads();
    let writing = shared.manifests.lock().await;
    let starting = tokio::spawn({
        let (downloads, session, id) = (downloads.clone(), session.clone(), m.item.id().clone());
        async move {
            downloads
                .start(&session, &id, DownloadSource::Original, DownloadTracks::All)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut now = store.find(&m.key).unwrap();
    now.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
        "local:bob",
    ))];
    store.write(&now).unwrap();
    drop(writing);
    let started = tokio::time::timeout(Duration::from_secs(60), starting)
        .await
        .unwrap()
        .unwrap();
    let left = store.find(&m.key).unwrap();
    assert!(
        started.is_err() && !left.held_by(&spoolframe_protocol::UserId::from(ALICE)),
        "{started:?}, holds {:?}",
        left.holds
    );
    client.close().await;
}

/// A new download whose start is cut off while it waits to be written
/// (the app gave up on the call) is still written, told and handed to
/// the manager: the manager, idle by then, would otherwise not move it
/// until something else woke it.
#[tokio::test]
async fn a_start_cut_off_before_its_write_still_tells_and_wakes() {
    let client = client("cut-off").await;
    let session = alice(&client);
    let mut m = film(&session);
    m.phase = DownloadPhase::Paused;
    let shared = client.inner.downloads.clone();
    let mut events = shared.events.subscribe();
    let writing = shared.manifests.lock().await;
    let committing = tokio::spawn({
        let (shared, m, session) = (shared.clone(), m.clone(), session.clone());
        async move { shared.commit_new(m, &session).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    committing.abort();
    assert!(committing.await.unwrap_err().is_cancelled());
    drop(writing);
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(DownloadEvent::Changed(d)) = events.recv().await
                && d.key == m.key
            {
                return;
            }
        }
    })
    .await;
    assert!(told.is_ok(), "the download cut off was never told");
    client.close().await;
}

/// A panic in work on the blocking pool is the caller's, not an error
/// the manager takes for a disk it cannot read and stops on.
#[tokio::test]
async fn a_panic_on_disk_goes_on_in_its_caller() {
    let caller = tokio::spawn(on_disk(|| -> () { panic!("the disk work broke") }));
    let e = caller.await.unwrap_err();
    assert!(e.is_panic());
    assert_eq!(
        *e.into_panic().downcast::<&str>().unwrap(),
        "the disk work broke"
    );
}

/// Bob and Alice start the same film at once: both found none, both
/// prepared it, and Bob's was written first. Alice's write holds it for
/// her too, and Bob's hold and watch stay.
#[tokio::test]
async fn two_profiles_starting_one_download_at_once_both_hold_it() {
    let client = client("both-start").await;
    let session = alice(&client);
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap().clone();
    let mut bob = film(&session);
    bob.phase = DownloadPhase::Paused;
    bob.user_id = "local:bob".into();
    bob.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
        "local:bob",
    ))];
    bob.watches = std::collections::BTreeMap::from([("local:bob".into(), LocalWatch::default())]);
    store.write(&bob).unwrap();
    let mut alice = film(&session);
    alice.phase = DownloadPhase::Paused;
    shared.commit_new(alice, &session).await.unwrap();
    let left = store.find(&bob.key).unwrap();
    let mut watching: Vec<&str> = left
        .watches
        .keys()
        .map(spoolframe_protocol::UserId::as_str)
        .collect();
    watching.sort();
    assert_eq!(
        (
            left.held_by(&spoolframe_protocol::UserId::from("local:bob")),
            left.held_by(&spoolframe_protocol::UserId::from(ALICE)),
            watching
        ),
        (true, true, vec![ALICE, "local:bob"])
    );
    client.close().await;
}

/// An event made for Alice's profile and still waiting when the app
/// shows Bob's is not given to Bob's view: the next one is Bob's own.
#[tokio::test]
async fn an_event_made_for_the_profile_before_a_switch_is_not_shown() {
    let client = client("switch-events").await;
    let session = alice(&client);
    let shared = client.inner.downloads.clone();
    let m = film(&session);
    shared.store().unwrap().write(&m).unwrap();
    let downloads = client.downloads();
    let mut shown = client.shown_download_events();
    downloads.set_profile(&session.server(), &spoolframe_protocol::UserId::from(ALICE));
    shared.emit(&m).await;
    downloads.set_profile(
        &session.server(),
        &spoolframe_protocol::UserId::from("local:bob"),
    );
    shared.send_now(DownloadEvent::Removed { key: "bob".into() });
    let next = tokio::time::timeout(Duration::from_secs(5), shown.recv()).await;
    assert_eq!(
        next.unwrap().unwrap(),
        DownloadEvent::Removed { key: "bob".into() }
    );
    client.close().await;
}

/// The shown profile's events end once the client is gone and what was
/// sent is read: the receiver does not keep the downloads that send
/// alive, and a watcher waiting on it is not left waiting for ever.
#[tokio::test]
async fn shown_events_end_once_the_client_is_gone() {
    let client = client("shown-ends").await;
    let mut shown = client.shown_download_events();
    client.close().await;
    drop(client);
    let next = tokio::time::timeout(Duration::from_secs(10), shown.recv()).await;
    assert_eq!(
        next.expect("the events end"),
        Err(broadcast::error::RecvError::Closed)
    );
}

/// What Alice's offline watch did on the server is not told while Bob's
/// profile is shown: the items say what she watched.
#[tokio::test]
async fn another_profile_s_synced_watch_is_not_told() {
    let client = client("synced-other").await;
    let session = alice(&client);
    let shared = client.inner.downloads.clone();
    let mut events = client.download_events();
    client.downloads().set_profile(
        &session.server(),
        &spoolframe_protocol::UserId::from("local:bob"),
    );
    shared.watch_synced(&session, vec!["plex:movie:1".parse().unwrap()]);
    shared.send_now(DownloadEvent::Removed { key: "bob".into() });
    assert_eq!(
        events.recv().await.unwrap(),
        DownloadEvent::Removed { key: "bob".into() }
    );
    client.close().await;
}
