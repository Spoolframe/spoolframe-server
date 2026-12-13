//! Deleting a download writes what is on disk when it lets go, not what
//! it read when it began: a hold or a watch written meanwhile stays.

use std::sync::Arc;

use futures_util::FutureExt;

use super::*;
use crate::storage::MemoryStorage;
use crate::test_fixtures::{device, movie};

const ALICE: &str = "local:alice";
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
        "server".into(),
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
    delete_while(&client, &key, |m| m.add_hold(&Hold::download(BOB))).await;
    let left = client.inner.downloads.store().unwrap().find(&key);
    assert!(left.is_some_and(|m| m.held_by(BOB) && !m.held_by(ALICE)));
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
    // The delete's own task, run up to the manifests' lock.
    tokio::task::yield_now().await;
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
        .carried("server", ALICE);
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
