//! Deleting a download writes what is on disk when it lets go, not what
//! it read when it began: a hold or a watch written meanwhile stays.

use std::sync::Arc;

use futures_util::FutureExt;

use super::*;
use crate::storage::MemoryStorage;
use crate::test_fixtures::{device, movie};

const ALICE: &str = "local:alice";

/// The server the downloads are of.
fn server() -> spoolframe_protocol::EndpointKey {
    crate::test_fixtures::key_of("server")
}
const BOB: &str = "local:bob";

/// A client keeping downloads in a directory of `test`'s own, with a
/// finished film alice downloaded; and the film's key.
async fn downloaded(test: &str) -> (Client, String) {
    let dir = std::env::temp_dir().join(format!("sf-sdk-release-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = crate::ClientOptions {
        lan_discovery: false,
        downloads_dir: Some(dir),
        ..crate::ClientOptions::default()
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device(), options)
        .await
        .unwrap();
    let m = film();
    client.inner.downloads.store().unwrap().write(&m).unwrap();
    (client, m.key)
}

/// A finished film alice downloaded.
fn film() -> Manifest {
    let mut m = Store::manifest(
        EntryKind::Film,
        "f11e".into(),
        server(),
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

/// Alice's delete, held up before it writes; `meanwhile` changes the
/// download as another writer would, then the delete goes on.
async fn delete_while(client: &Client, key: &str, meanwhile: impl FnOnce(&mut Manifest)) {
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let writing = shared.manifests.lock().await;
    let downloads = client.downloads();
    let mut deleting = std::pin::pin!(downloads.delete(key));
    assert!((&mut deleting).now_or_never().is_none());
    let mut m = store.find(key).unwrap();
    meanwhile(&mut m);
    store.write(&m).unwrap();
    drop(writing);
    deleting.await.unwrap();
}

/// Bob takes the file on while alice's delete is under way: it stays,
/// his.
#[tokio::test]
async fn a_hold_taken_while_a_delete_is_under_way_stays() {
    let (client, key) = downloaded("hold").await;
    delete_while(&client, &key, |m| {
        m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)))
    })
    .await;
    let left = client.inner.downloads.store().unwrap().find(&key);
    assert!(
        left.is_some_and(|m| m.held_by(&spoolframe_protocol::UserId::from(BOB))
            && !m.held_by(&spoolframe_protocol::UserId::from(ALICE)))
    );
    client.close().await;
}

/// Alice's delete, its caller gone while it waits to write (an app
/// dropping the call): it goes on, holding the download's claim until
/// the file is gone, so nothing takes the download on meanwhile.
#[tokio::test]
async fn a_delete_its_caller_stops_waiting_for_finishes_under_its_claim() {
    let (client, key) = downloaded("dropped").await;
    let shared = client.inner.downloads.clone();
    let writing = shared.manifests.lock().await;
    {
        let downloads = client.downloads();
        let mut deleting = std::pin::pin!(downloads.delete(&key));
        assert!((&mut deleting).now_or_never().is_none());
    }
    // The delete's own task, run up to the manifests' lock (past its
    // read of the manifest, on the blocking pool), where it finds nothing
    // else holds the film; then up to the lock again, to write, under the
    // claim it took between.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(writing);
    let writing = shared.manifests.lock().await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let claim = shared.claim(&key);
    let claimed_meanwhile = claim.try_lock().is_err();
    drop(writing);
    let finished = tokio::time::timeout(std::time::Duration::from_secs(5), claim.lock()).await;
    let gone = shared.store().unwrap().find(&key).is_none();
    assert_eq!(
        (claimed_meanwhile, finished.is_ok(), gone),
        (true, true, true)
    );
    client.close().await;
}

/// A download whose manifest cannot be read when the delete writes is
/// not taken as deleted: its file may still be there.
#[tokio::test]
async fn a_delete_that_cannot_read_the_download_again_fails() {
    let (client, key) = downloaded("unreadable").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let dir = store.dir(&store.find(&key).unwrap());
    let mut events = client.download_events();
    let writing = shared.manifests.lock().await;
    let downloads = client.downloads();
    let mut deleting = std::pin::pin!(downloads.delete(&key));
    assert!((&mut deleting).now_or_never().is_none());
    std::fs::write(
        dir.join("manifest.json"),
        b"{\"version\": 2, \"kind\": \"film\"",
    )
    .unwrap();
    drop(writing);
    let deleted = deleting.await;
    let removed = std::iter::from_fn(|| events.try_recv().ok())
        .any(|e| matches!(e, DownloadEvent::Removed { .. }));
    assert!(
        deleted.is_err() && !removed,
        "{deleted:?}, removed: {removed}"
    );
    client.close().await;
}

/// Alice's last offline watch, written while her delete is under way, is
/// kept for the next sync.
#[tokio::test]
async fn a_watch_written_while_a_delete_is_under_way_is_kept_to_send() {
    let (client, key) = downloaded("watch").await;
    delete_while(&client, &key, |m| {
        m.watches.insert(
            ALICE.into(),
            LocalWatch {
                position: Some(std::time::Duration::from_secs(60)),
                pending: true,
                ..LocalWatch::default()
            },
        );
    })
    .await;
    let carried = client
        .inner
        .downloads
        .store()
        .unwrap()
        .carried(
            &server().to_string(),
            &spoolframe_protocol::UserId::from(ALICE),
        )
        .unwrap();
    assert_eq!(carried.len(), 1, "{carried:?}");
    client.close().await;
}

/// The final review of 0.21.2: opening the downloads does not wait on
/// deleting what a removal cut short left; it goes once they have
/// started.
#[tokio::test]
async fn a_removal_cut_short_goes_after_the_downloads_open_not_while_they_do() {
    let dir = std::env::temp_dir().join(format!("sf-sdk-release-sweep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir.clone());
    let m = film();
    store.write(&m).unwrap();
    let tomb = store.dir(&m).with_file_name(".gone-f11e-1-0");
    std::fs::rename(store.dir(&m), &tomb).unwrap();
    let shared = Shared::new(Some(dir.clone()));
    let after_open = tomb.exists();
    shared.start(std::sync::Weak::new());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tomb.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    shared.close().await;
    assert_eq!((after_open, tomb.exists()), (true, false));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Alice started the film, Bob took it on too, and it is still on its
/// way: Alice deleting hers hands what is left to Bob, prepared anew as
/// his, not left to fetch with her session.
#[tokio::test]
async fn the_fetcher_letting_go_of_a_shared_unfinished_download_hands_it_on() {
    let (client, key) = downloaded("hand-on").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let mut m = store.find(&key).unwrap();
    m.phase = DownloadPhase::Transferring;
    m.id = Some("alice-s-download".into());
    m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)));
    store.write(&m).unwrap();
    client.downloads().delete(&key).await.unwrap();
    let left = store.find(&key).unwrap();
    assert_eq!(
        (
            left.user_id.as_str(),
            left.id
                .as_ref()
                .map(spoolframe_protocol::DownloadId::as_str),
            left.held_by(&spoolframe_protocol::UserId::from(ALICE)),
            left.held_by(&spoolframe_protocol::UserId::from(BOB)),
            // Prepared anew; the manager may have moved it on since (this
            // test's server is no server, so it fails there).
            left.phase == DownloadPhase::Transferring,
        ),
        (BOB, None, false, true, false),
        "{left:?}"
    );
    client.close().await;
}

const CAROL: &str = "local:carol";

/// Codex review of 0.21.3: bob, its fetcher, and carol let go of a
/// finished film at once, each having read the other's hold: the last to
/// write sees no hold left and takes it off the disk, not left with none.
#[tokio::test]
async fn two_holders_letting_go_at_once_leave_no_file_held_by_none() {
    let (client, key) = downloaded("together").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let mut m = store.find(&key).unwrap();
    m.holds = vec![
        Hold::download(&spoolframe_protocol::UserId::from(BOB)),
        Hold::download(&spoolframe_protocol::UserId::from(CAROL)),
    ];
    m.user_id = BOB.into();
    store.write(&m).unwrap();
    let downloads = client.downloads();
    let writing = shared.manifests.lock().await;
    let mut deletes = Vec::new();
    for user in [BOB, CAROL] {
        downloads.set_profile(&server(), &spoolframe_protocol::UserId::from(user));
        deletes.push(tokio::spawn({
            let (downloads, key) = (downloads.clone(), key.clone());
            async move { downloads.delete(&key).await }
        }));
        // Each delete run up to the manifests' lock, past what it read.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    drop(writing);
    for delete in deletes {
        delete.await.unwrap().unwrap();
    }
    let left = store.find(&key);
    assert!(left.is_none(), "{left:?}");
    client.close().await;
}

/// An audio add-on of `m` on its way, prepared on the server as
/// `server_id`.
fn audio_on_its_way(server_id: &str) -> addons::StoredAddon {
    let mut a = addons::StoredAddon::from(DownloadAddon {
        kind: AddonKind::Audio,
        place: 1,
        path: None,
        format: AddonFormat::M4a,
        language: None,
        state: AddonState::Transferring { done_percent: None },
        received: 0,
        size: None,
    });
    a.id = Some(server_id.into());
    a
}

/// Codex review of 0.21.3: the film is here, an audio add-on of it is
/// still coming as alice's; alice lets go and bob still holds it. The
/// add-on is bob's to fetch now, prepared anew as his, not left to her
/// session.
#[tokio::test]
async fn the_fetcher_letting_go_of_a_finished_film_hands_its_add_ons_on() {
    let (client, key) = downloaded("addons-on").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let mut m = store.find(&key).unwrap();
    m.addons.push(audio_on_its_way("alice-s-addon"));
    m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)));
    store.write(&m).unwrap();
    client.downloads().delete(&key).await.unwrap();
    let left = store.find(&key).unwrap();
    assert_eq!(
        (
            left.user_id.as_str(),
            left.phase == DownloadPhase::Done,
            left.addons[0]
                .id
                .as_ref()
                .map(spoolframe_protocol::DownloadId::as_str),
            matches!(left.addons[0].addon.state, AddonState::Transferring { .. }),
        ),
        (BOB, true, None, false),
        "{left:?}"
    );
    client.close().await;
}

/// Codex review of 0.21.3: a paused download handed on stays paused: no
/// one asked for it to go on.
#[tokio::test]
async fn a_paused_download_handed_on_stays_paused() {
    let (client, key) = downloaded("paused-on").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let mut m = store.find(&key).unwrap();
    m.phase = DownloadPhase::Paused;
    m.id = Some("alice-s-download".into());
    m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)));
    store.write(&m).unwrap();
    client.downloads().delete(&key).await.unwrap();
    let left = store.find(&key).unwrap();
    assert_eq!(
        (
            left.user_id.as_str(),
            left.id
                .as_ref()
                .map(spoolframe_protocol::DownloadId::as_str),
            left.phase.clone()
        ),
        (BOB, None, DownloadPhase::Paused),
        "{left:?}"
    );
    client.close().await;
}

/// Codex review of 0.21.3: a delete that fails to write leaves the
/// manager free to move the download again, not told to let go of it for
/// good.
#[tokio::test]
async fn a_delete_that_fails_leaves_the_download_to_the_manager() {
    let (client, key) = downloaded("failed-stop").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let dir = store.dir(&store.find(&key).unwrap());
    let writing = shared.manifests.lock().await;
    let downloads = client.downloads();
    let mut deleting = std::pin::pin!(downloads.delete(&key));
    assert!((&mut deleting).now_or_never().is_none());
    std::fs::write(
        dir.join("manifest.json"),
        b"{\"version\": 2, \"kind\": \"film\"",
    )
    .unwrap();
    drop(writing);
    assert!(deleting.await.is_err());
    assert!(!shared.should_stop(&key));
    client.close().await;
}

/// Codex review of 0.21.3: a subtitle add-on cut off while it came (an
/// `add_tracks` dropped) is no add-on the manager prepares: handed on,
/// it stays as it was, shown as failed, not waiting for good.
#[tokio::test]
async fn a_subtitle_cut_off_stays_so_when_handed_on() {
    let (client, key) = downloaded("subtitle-on").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let mut m = store.find(&key).unwrap();
    let mut subtitle = audio_on_its_way("alice-s-subtitle");
    subtitle.addon.kind = AddonKind::Subtitle;
    subtitle.addon.format = AddonFormat::WebVtt;
    m.addons.push(subtitle);
    m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)));
    store.write(&m).unwrap();
    client.downloads().delete(&key).await.unwrap();
    let left = store.find(&key).unwrap();
    assert!(
        matches!(left.addons[0].addon.state, AddonState::Transferring { .. }),
        "{:?}",
        left.addons[0]
    );
    client.close().await;
}

/// Codex review of 0.21.3: a finished film handed on to bob is shown as
/// his, by the name his session here has, not as alice's.
#[tokio::test]
async fn a_finished_film_handed_on_is_named_for_its_next_holder() {
    let (client, key) = downloaded("named-on").await;
    let shared = client.inner.downloads.clone();
    let store = shared.store().unwrap();
    let old = store.find(&key).unwrap();
    store.remove(&old).unwrap();
    let bob = Session {
        client: client.clone(),
        server: iroh::SecretKey::generate().public(),
        token: spoolframe_protocol::SessionId::from("bob-session"),
        user: spoolframe_protocol::UserSummary {
            user_id: BOB.into(),
            display_name: "Bob".into(),
            username: "bob".into(),
            role: spoolframe_types::Role::Consumer,
            locked: false,
            pin: None,
            portable: Vec::new(),
        },
        can_leave: true,
        remembered: None,
        password_change_required: Arc::default(),
    };
    let mut m = film();
    m.server = crate::client::parse_server_key(&bob.server().to_string()).unwrap();
    m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(BOB)));
    store.write(&m).unwrap();
    shared.session_made(&bob);
    client.downloads().delete(&m.key).await.unwrap();
    let left = store.find(&m.key).unwrap();
    assert_eq!(
        (left.user_id.as_str(), left.username.as_str()),
        (BOB, "bob")
    );
    client.close().await;
}
