//! A done download read back from the disk: damaged, it is downloaded
//! again (and fails the second time); whole, it is read back once, across
//! restarts; it gives way while the device is busy, reads only the copy
//! it opened, and never writes over a download changed or removed
//! meanwhile.

use super::*;
use crate::downloads::AppState;
use crate::downloads::store::tests::manifest;
use spoolframe_protocol::downloads::DownloadFile;

const FILM: &[u8] = b"the whole film, every byte of it";

fn dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sf-sdk-reread-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A film of more than two steps, so a read back of it stops between
/// steps.
fn big_film() -> Vec<u8> {
    (0..(2 * STEP + 1234)).map(|i| (i % 251) as u8).collect()
}

/// Download `key`, done with `on_disk` as its file and `film`'s SHA-256,
/// checked only as it was written.
fn done_as(store: &Store, key: &str, film: &[u8], on_disk: &[u8]) -> Manifest {
    let mut m = manifest(key, 1);
    m.file = Some(DownloadFile {
        container: spoolframe_types::Container::Matroska,
        tracks: Default::default(),
    });
    m.size = Some(film.len() as u64);
    m.offset = film.len() as u64;
    m.sha256 = Some(hex(&sha2::Sha256::digest(film)));
    m.phase = DownloadPhase::Done;
    m.unverified = true;
    let media = store.media(&m).unwrap();
    std::fs::create_dir_all(media.parent().unwrap()).unwrap();
    std::fs::write(&media, on_disk).unwrap();
    store.write(&m).unwrap();
    m
}

fn done(store: &Store, key: &str, on_disk: &[u8]) -> Manifest {
    done_as(store, key, FILM, on_disk)
}

/// Every event told so far.
fn told(events: &mut tokio::sync::broadcast::Receiver<DownloadEvent>) -> Vec<DownloadEvent> {
    let mut told = Vec::new();
    while let Ok(event) = events.try_recv() {
        told.push(event);
    }
    told
}

/// The reread of what is queued, in a task of its own.
fn reread_queued(shared: &Arc<Shared>) -> tokio::task::JoinHandle<()> {
    let shared = shared.clone();
    tokio::spawn(async move {
        let store = shared.store().unwrap().clone();
        check_due(&shared, &store, &mut Gate::of(&shared))
            .await
            .unwrap();
    })
}

/// A byte changed on the disk after the download was done: read back,
/// the file is found damaged, it goes, and the download starts again.
/// The app is told it changed (preparing), then that it was damaged, in
/// that order.
#[tokio::test]
async fn a_byte_changed_on_disk_after_done_downloads_it_again() {
    let shared = Shared::new(Some(dir("damaged")));
    let store = shared.store().unwrap().clone();
    let mut bad = FILM.to_vec();
    bad[7] ^= 0x20;
    let m = done(&store, "ab12", &bad);
    let media = store.media(&m).unwrap();
    let mut events = shared.events.subscribe();
    shared.reread_later("ab12");
    check_due(&shared, &store, &mut Gate::of(&shared))
        .await
        .unwrap();
    let now = store.find("ab12").unwrap();
    let told = told(&mut events);
    let in_order = matches!(
        told.as_slice(),
        [DownloadEvent::Changed(changed), DownloadEvent::Damaged { key }]
            if key == "ab12"
                && changed.phase == DownloadPhase::Preparing { server: DownloadState::Waiting }
    );
    assert_eq!(
        (
            now.phase,
            now.offset,
            now.rereads_failed,
            media.exists(),
            store.active(),
            in_order
        ),
        (
            DownloadPhase::Preparing {
                server: DownloadState::Waiting
            },
            0,
            1,
            false,
            vec!["ab12".to_owned()],
            true
        ),
        "{told:?}"
    );
}

/// Codex #8: a done film found damaged no longer comes up in the offline
/// search while it is downloaded again: it cannot be played.
#[tokio::test]
async fn a_film_found_damaged_leaves_the_offline_search() {
    let shared = Shared::new(Some(dir("search")));
    let store = shared.store().unwrap().clone();
    let mut bad = FILM.to_vec();
    bad[0] ^= 1;
    let m = done(&store, "ab9a", &bad);
    let found = |shared: &Shared| {
        let request = spoolframe_protocol::SearchRequest {
            query: "Alien".into(),
            limit: 10,
            scope: spoolframe_types::SearchScope::All,
            kind: None,
            library: None,
        };
        let results =
            crate::downloads::offline_search::search(shared, &m.server, &m.user_id, request)
                .unwrap();
        results.top.is_some()
    };
    let before = found(&shared);
    shared.reread_later("ab9a");
    check_due(&shared, &store, &mut Gate::of(&shared))
        .await
        .unwrap();
    assert_eq!((before, found(&shared)), (true, false));
}

/// Damaged again after it was downloaded again: the download fails,
/// saying why, and is not downloaded a third time by itself.
#[tokio::test]
async fn a_file_damaged_twice_in_a_row_fails() {
    let shared = Shared::new(Some(dir("damaged-twice")));
    let store = shared.store().unwrap().clone();
    let mut bad = FILM.to_vec();
    bad[3] ^= 1;
    let mut m = done(&store, "ab34", &bad);
    m.rereads_failed = 1;
    store.write(&m).unwrap();
    let mut events = shared.events.subscribe();
    shared.reread_later("ab34");
    check_due(&shared, &store, &mut Gate::of(&shared))
        .await
        .unwrap();
    let now = store.find("ab34").unwrap();
    let damaged_told = told(&mut events)
        .iter()
        .any(|e| matches!(e, DownloadEvent::Damaged { .. }));
    assert_eq!(
        (now.phase, store.active().is_empty(), damaged_told),
        (
            DownloadPhase::Failed {
                reason: DAMAGED_AGAIN.to_owned(),
                cause: DownloadFailure::Other,
            },
            true,
            false
        )
    );
}

/// What is queued after the last download a reread found.
fn queued(shared: &Shared) -> Vec<String> {
    shared.reread_queue.lock().iter().cloned().collect()
}

/// A download whose file passes is read back once: queued again after
/// a restart before it was read, and not after one once it passed.
#[tokio::test]
async fn a_reread_resumes_after_a_restart_and_does_not_run_twice() {
    let dir = dir("once");
    let first = Shared::new(Some(dir.clone()));
    done(first.store().unwrap(), "cd34", FILM);
    drop(first);

    let again = Shared::new(Some(dir.clone()));
    let store = again.store().unwrap().clone();
    queue_left(&again, &store).await.unwrap();
    let after_restart = queued(&again);
    check_due(&again, &store, &mut Gate::of(&again))
        .await
        .unwrap();
    drop(again);

    let third = Shared::new(Some(dir));
    let store = third.store().unwrap().clone();
    queue_left(&third, &store).await.unwrap();
    let m = store.find("cd34").unwrap();
    let kept = store.media(&m).unwrap().exists();
    assert_eq!(
        (after_restart, queued(&third), m.phase, m.unverified, kept),
        (
            vec!["cd34".to_owned()],
            Vec::<String>::new(),
            DownloadPhase::Done,
            false,
            true
        )
    );
}

/// Codex P1-1: a file deleted and downloaded again while it was read
/// back (the same key and SHA-256, a new copy) is not judged by what was
/// read of the old copy: the old one's damaged first step does not
/// remove the new, whole copy, which is read back whole and passes.
#[tokio::test]
async fn a_copy_replaced_mid_read_is_read_back_whole_on_its_own() {
    let shared = Shared::new(Some(dir("replaced")));
    let store = shared.store().unwrap().clone();
    let film = big_film();
    let mut bad = film.clone();
    bad[10] ^= 1;
    let m = done_as(&store, "ef56", &film, &bad);
    let media = store.media(&m).unwrap();
    shared.holds.reread_stepped.hold();
    shared.reread_later("ef56");
    let task = reread_queued(&shared);
    shared.holds.reread_stepped.until_at_it(1).await;
    // Another copy in its place, whole: written beside it, renamed over.
    let beside = media.with_extension("new");
    std::fs::write(&beside, &film).unwrap();
    std::fs::rename(&beside, &media).unwrap();
    shared.holds.reread_stepped.let_go();
    task.await.unwrap();
    let now = store.find("ef56").unwrap();
    assert_eq!(
        (
            now.phase,
            now.unverified,
            std::fs::read(&media).ok() == Some(film)
        ),
        (DownloadPhase::Done, false, true)
    );
}

/// Codex P1-2: a download removed while its result was being decided
/// (by another client on the same directory) is not made again. (Its
/// file went with it, which the copy's identity catches before the
/// write; [`a_download_changed_meanwhile_is_not_written_over`] is the
/// write's own test.)
#[tokio::test]
async fn a_download_removed_meanwhile_is_not_made_again() {
    let dir = dir("removed");
    let shared = Shared::new(Some(dir.clone()));
    let store = shared.store().unwrap().clone();
    let m = done(&store, "ab78", FILM);
    shared.holds.reread_deciding.hold();
    shared.reread_later("ab78");
    let task = reread_queued(&shared);
    shared.holds.reread_deciding.until_at_it(1).await;
    let other = Store::new(dir);
    other.remove(&m).unwrap();
    shared.holds.reread_deciding.let_go();
    task.await.unwrap();
    assert_eq!(
        (store.find("ab78").is_none(), store.dir(&m).exists()),
        (true, false)
    );
}

/// Codex P1-2: what a read back found is written only over the manifest
/// it read. Another client on the same directory that changes the
/// download meanwhile keeps its change, and the pass is written over it
/// (Codex P2-4, 0.22 final).
#[tokio::test]
async fn a_download_changed_meanwhile_keeps_the_change_and_the_pass() {
    let dir = dir("changed");
    let shared = Shared::new(Some(dir.clone()));
    let store = shared.store().unwrap().clone();
    let m = done(&store, "cd90", FILM);
    shared.holds.reread_deciding.hold();
    shared.reread_later("cd90");
    let task = reread_queued(&shared);
    shared.holds.reread_deciding.until_at_it(1).await;
    let other = Store::new(dir);
    let mut theirs = m.clone();
    theirs.username = "renamed elsewhere".into();
    other.write(&theirs).unwrap();
    shared.holds.reread_deciding.let_go();
    task.await.unwrap();
    let now = store.find("cd90").unwrap();
    assert_eq!(
        (now.username.as_str(), now.unverified),
        ("renamed elsewhere", false)
    );
}

/// Codex P2-4 (0.22 final): a file found damaged whose manifest another
/// client changed meanwhile (a rename) is not left Done and playable: the
/// manifest is read again, and it is downloaded again with the change
/// kept.
#[tokio::test]
async fn a_damaged_download_changed_meanwhile_is_still_downloaded_again() {
    let dir = dir("damaged-changed");
    let shared = Shared::new(Some(dir.clone()));
    let store = shared.store().unwrap().clone();
    let mut bad = FILM.to_vec();
    bad[5] ^= 1;
    let m = done(&store, "cd91", &bad);
    let media = store.media(&m).unwrap();
    shared.holds.reread_deciding.hold();
    shared.reread_later("cd91");
    let task = reread_queued(&shared);
    shared.holds.reread_deciding.until_at_it(1).await;
    let other = Store::new(dir);
    let mut theirs = m.clone();
    theirs.username = "renamed elsewhere".into();
    other.write(&theirs).unwrap();
    shared.holds.reread_deciding.let_go();
    task.await.unwrap();
    let now = store.find("cd91").unwrap();
    assert_eq!(
        (now.username.as_str(), now.phase, media.exists()),
        (
            "renamed elsewhere",
            DownloadPhase::Preparing {
                server: DownloadState::Waiting
            },
            false
        )
    );
}

/// Codex P2-1 (0.22 final): another client on the same directory (a share
/// extension) that adds a hold while a read back's pass is swapped in,
/// between the compare and the rename, keeps its hold: it waits for the
/// directory's lock, then changes the manifest as the pass left it.
#[tokio::test]
async fn a_hold_added_by_another_client_inside_the_swap_is_kept() {
    use std::sync::mpsc;
    let dir = dir("hold-in-swap");
    let shared = Shared::new(Some(dir.clone()));
    let store = shared.store().unwrap().clone();
    let m = done(&store, "cd92", FILM);
    let manifest = store.dir(&m).join("manifest.json");
    let bob = spoolframe_protocol::UserId::from("bob");
    // The other client: its own lock file descriptor, as another process
    // has; it finds the lock held, or takes it and adds its hold at once.
    let (said, heard) = mpsc::channel();
    let other: Arc<parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::default();
    let lock_path = dir.join(".manifests.lock");
    let (other_dir, other_bob, slot) = (dir.clone(), bob.clone(), other.clone());
    crate::storage::files::before_rename::set(manifest, move || {
        let writer = std::thread::spawn(move || {
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .unwrap();
            let raced = lock.try_lock().is_ok();
            said.send(raced).unwrap();
            if !raced {
                lock.lock().unwrap();
            }
            let other = Store::new(other_dir);
            let mut theirs = other.find("cd92").unwrap();
            theirs.add_hold(&crate::downloads::store::Hold::download(&other_bob));
            other.write(&theirs).unwrap();
        });
        // Back to the swap once the other client wrote (it raced in), or
        // once it waits for the lock.
        if heard.recv().unwrap() {
            writer.join().unwrap();
        } else {
            *slot.lock() = Some(writer);
        }
    });
    shared.reread_later("cd92");
    reread_queued(&shared).await.unwrap();
    let waiting = other.lock().take();
    if let Some(writer) = waiting {
        tokio::task::spawn_blocking(move || writer.join().unwrap())
            .await
            .unwrap();
    }
    let now = shared.store().unwrap().find("cd92").unwrap();
    assert_eq!((now.held_by(&bob), now.unverified), (true, false));
}

/// The app in the background holds the read back before its next step,
/// through the reread's own loop; back in the foreground, it goes on and
/// passes.
#[tokio::test]
async fn the_app_in_the_background_holds_the_reread_back() {
    let shared = Shared::new(Some(dir("background")));
    let store = shared.store().unwrap().clone();
    done(&store, "cd78", FILM);
    shared.set_app_state(AppState::Background);
    shared.holds.reread_waiting.hold();
    shared.reread_later("cd78");
    let task = reread_queued(&shared);
    shared.holds.reread_waiting.until_at_it(1).await;
    shared.set_app_state(AppState::Foreground);
    shared.holds.reread_waiting.let_go();
    task.await.unwrap();
    assert!(!store.find("cd78").unwrap().unverified);
}

/// Never told, the app is in the foreground: nothing holds a reread.
#[test]
fn the_app_is_taken_for_the_foreground_until_told() {
    let shared = Shared::new(None);
    assert!(shared.is_quiet());
}

/// A step looks at the device on its own thread, before it reads and
/// between its MiB pieces: busy before, it reads nothing; busy after the
/// first piece, it stops there, to go on from that byte.
#[test]
fn a_step_stops_on_its_own_thread_when_the_device_is_busy() {
    let dir = dir("step");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("media.mkv");
    std::fs::write(&path, vec![7u8; 3 << 20]).unwrap();
    let mut busy_at_once = Reading::open(path.clone()).unwrap();
    let at_once = (busy_at_once.step(|| false).unwrap(), busy_at_once.at);
    let mut busy_after = Reading::open(path).unwrap();
    let looks = std::cell::Cell::new(0);
    // Quiet at the step's look and before the first piece, busy after.
    let stepped = busy_after
        .step(|| {
            looks.set(looks.get() + 1);
            looks.get() <= 2
        })
        .unwrap();
    assert_eq!(
        (at_once, (stepped, busy_after.at)),
        ((Stepped::Paused, 0), (Stepped::Paused, 1 << 20))
    );
}

/// Codex #12: the client dropped without a close, its read back ends:
/// no task is left reading for a client that is gone.
#[tokio::test]
async fn a_dropped_client_s_read_back_ends() {
    let options = crate::ClientOptions {
        lan_discovery: false,
        relays: false,
        downloads_dir: Some(dir("dropped")),
        ..crate::ClientOptions::default()
    };
    let device = crate::Device {
        name: "den".into(),
        client_name: "sdk-reread-test".into(),
        client_version: "0".into(),
        platform: crate::types::Platform::Linux,
        capabilities: crate::types::ClientCapabilities::default(),
    };
    let client = crate::Client::open_with_options(
        Arc::new(crate::MemoryStorage::default()),
        device,
        options,
    )
    .await
    .unwrap();
    let shared = client.inner.downloads.clone();
    let rereader = shared.rereader.lock().take().expect("the reread runs");
    drop(client);
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), rereader).await;
    assert!(
        matches!(ended, Ok(Ok(()))),
        "the reread outlived its client"
    );
}
