//! The SDK's downloads (PX-38): its manager and offline store against a
//! server with real ffmpeg and ffprobe. A Linux device downloads the
//! film as it is, checks it whole, goes on after being cut off, keeps
//! what it needs to show and play it with no server, and sends what was
//! watched offline.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use spoolframe_client_sdk::types::{ClientCapabilities, Item, MediaId, Platform};
use spoolframe_client_sdk::{
    Client, ClientOptions, Device, DownloadEvent, DownloadPhase, DownloadSource, DownloadTracks,
    LaunchTarget, LocalDownload, MemoryStorage, NetworkKind, ProfileOpens, RunCancel, RunEnd,
    SdkError, Session, SkipReason, SkippedChild,
};
use spoolframe_protocol::{Hello, PROTOCOL_VERSION, Reply, Request, Response};
use spoolframe_test_dir::TestDir;
use spoolframe_types::{AudioCodec, Container, VideoCodec};

use crate::support::{
    ServerOptions, TestServer, episode, fresh_dir, movie, pinned_sdk_client, show,
};

const PASSWORD: &str = "correct horse";

/// A server with real ffmpeg and ffprobe, posters, and alice; its film
/// written as 8 s of H.264 noise and AAC in Matroska: about 60 MB, eight
/// reads.
async fn server(test: &str, options: ServerOptions) -> TestServer {
    let server = TestServer::start_with(
        fresh_dir(test).await,
        ServerOptions {
            real_media: true,
            ..options
        },
    )
    .await;
    server.add_user("alice", PASSWORD, None).await;
    server.catalog.show_posters();
    write_noise_film(&server.media);
    server
}

fn write_noise_film(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let status = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=640x360:rate=25,geq=random(1)*255:128:128",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
        .args([
            "-map", "0:v", "-map", "1:a", "-t", "8", "-pix_fmt", "yuv420p",
        ])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-qp", "8"])
        .args(["-c:a", "aac"])
        .arg(path)
        .status()
        .expect("ffmpeg runs");
    assert!(status.success(), "ffmpeg could not make the film");
}

/// The Linux app: it plays the film's H.264 and AAC in Matroska.
fn linux() -> Device {
    Device {
        name: "Den PC".into(),
        client_name: "sdk-test".into(),
        client_version: "0".into(),
        platform: Platform::Linux,
        capabilities: ClientCapabilities {
            video: [VideoCodec::H264].into(),
            audio: [AudioCodec::Aac].into(),
            containers: [Container::Matroska].into(),
            ..ClientCapabilities::default()
        },
    }
}

fn options(downloads: &Path, relays: bool) -> ClientOptions {
    ClientOptions {
        lan_discovery: false,
        relays,
        downloads_dir: Some(downloads.to_path_buf()),
        ..ClientOptions::default()
    }
}

/// The device over `storage` keeping downloads in `downloads`, told
/// where `server` is; it has pinned it once.
async fn device(server: &TestServer, storage: &Arc<MemoryStorage>, downloads: &Path) -> Client {
    pinned_sdk_client(server, storage, linux(), options(downloads, false)).await
}

async fn alice(server: &TestServer, client: &Client) -> Session {
    client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            "alice",
            PASSWORD,
            false,
        )
        .await
        .unwrap()
}

async fn start(client: &Client, session: &Session) -> LocalDownload {
    client
        .downloads()
        .start(
            session,
            movie().id(),
            DownloadSource::Original,
            DownloadTracks::All,
        )
        .await
        .unwrap()
}

/// Download `key` once nothing is left to move, within 2 minutes.
async fn settled(client: &Client, key: &str) -> LocalDownload {
    crate::support::settled(client).await;
    client.downloads().get(key).unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The film arrives whole as the film's own bytes, its SHA-256 checked,
/// and the server is told it finished: it no longer has the download.
#[tokio::test]
async fn a_download_arrives_whole_checked_and_the_server_lets_it_go() {
    let server = server("sdk-downloads-whole", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-whole").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let started = start(&client, &session).await;
    let done = settled(&client, &started.key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    let path = done
        .file_path
        .clone()
        .expect("a done download has its file");
    assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mkv"));
    let film = std::fs::read(&server.media).unwrap();
    let kept = std::fs::read(&path).unwrap();
    assert_eq!(
        (kept.len(), sha256(&kept), done.received, done.size),
        (
            film.len(),
            sha256(&film),
            film.len() as u64,
            Some(film.len() as u64)
        )
    );
    assert_eq!(
        done.file_url.as_deref(),
        Some(url::Url::from_file_path(&path).unwrap().as_str())
    );
    // Told after Done, which does not wait for it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let rows = server.store.downloads().await.unwrap();
        if rows.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the server still has the download: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.close().await;
    server.stop().await;
}

/// Codex P2: Done does not wait for the server to hear the download
/// finished. Held between the two, the download is Done here while the
/// server still has it.
#[tokio::test]
async fn done_comes_before_the_server_is_told_the_download_finished() {
    let server = server("sdk-downloads-done-first", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-done-first").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let downloads = client.downloads();
    downloads.holds().done.hold();
    let session = alice(&server, &client).await;
    let started = start(&client, &session).await;
    downloads.holds().done.until_at_it(1).await;
    let phase = downloads.get(&started.key).unwrap().phase;
    let rows = server.store.downloads().await.unwrap().len();
    downloads.holds().done.let_go();
    assert_eq!((phase, rows), (DownloadPhase::Done, 1));
    client.close().await;
    server.stop().await;
}

/// FD-113: a done download's read back waits while another download is
/// transferring (the manager's transfer holds it back), and goes on once
/// it is over.
#[tokio::test]
async fn a_transfer_holds_back_the_read_back_of_a_done_download() {
    let server = server("sdk-downloads-reread-waits", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-reread-waits").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let downloads = client.downloads();
    let holds = downloads.holds();
    holds.reread_starting.hold();
    let session = alice(&server, &client).await;
    let first = start(&client, &session).await;
    assert_eq!(
        settled(&client, &first.key).await.phase,
        DownloadPhase::Done
    );
    holds.reread_starting.until_at_it(1).await;
    // Another download of the same film, its own file: held part way.
    holds.transfer_piece.hold();
    let second = downloads
        .start(
            &session,
            movie().id(),
            DownloadSource::Original,
            DownloadTracks::Chosen {
                audio: vec![0],
                subtitles: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_ne!(second.key, first.key);
    holds.transfer_piece.until_at_it(1).await;
    holds.reread_waiting.hold();
    holds.reread_starting.let_go();
    holds.reread_waiting.until_at_it(1).await;
    holds.reread_waiting.let_go();
    holds.transfer_piece.let_go();
    assert_eq!(
        settled(&client, &second.key).await.phase,
        DownloadPhase::Done
    );
    client.close().await;
    server.stop().await;
}

/// Cut off part way (the app quit), the transfer goes on from what it
/// had when the device opens again: the server sends only the rest.
#[tokio::test]
async fn a_transfer_cut_off_part_way_goes_on_from_where_it_stopped() {
    let server = server("sdk-downloads-resume", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-resume").await;
    let storage = Arc::new(MemoryStorage::default());
    let size = std::fs::metadata(&server.media).unwrap().len();
    let first = device(&server, &storage, &dir).await;
    let session = alice(&server, &first).await;
    let mut events = first.download_events();
    let started = start(&first, &session).await;
    // The first piece is here: quit. The manager lets go after the read
    // under way, long before the rest could come.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("no piece arrived")
            .unwrap();
        if let DownloadEvent::Changed(d) = event
            && d.key == started.key
            && d.phase == DownloadPhase::Transferring
            && d.received > 0
        {
            break;
        }
    }
    first.close().await;
    let sent_before = server.downloads.sent();

    let again = device(&server, &storage, &dir).await;
    let cut = again.downloads().get(&started.key).unwrap();
    assert_eq!(cut.phase, DownloadPhase::Transferring);
    assert!(
        cut.received > 0 && cut.received < size,
        "{} of {size} bytes kept",
        cut.received
    );
    let done = settled(&again, &started.key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    let film = std::fs::read(&server.media).unwrap();
    assert_eq!(
        sha256(&std::fs::read(done.file_path.unwrap()).unwrap()),
        sha256(&film)
    );
    // Only what was missing was read again.
    assert_eq!(server.downloads.sent() - sent_before, size - cut.received);
    again.close().await;
    server.stop().await;
}

/// FD-113: a done download whose file changes on the disk is caught when
/// the file is read back: the app is told it was damaged, it is
/// downloaded again, Done, and its new file reads back whole. The read
/// back is held before it starts, so the byte is changed first.
#[tokio::test]
async fn a_download_damaged_on_disk_after_done_is_downloaded_again() {
    let server = server("sdk-downloads-damaged", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-damaged").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let downloads = client.downloads();
    let holds = downloads.holds();
    holds.reread_starting.hold();
    let session = alice(&server, &client).await;
    let started = start(&client, &session).await;
    let done = settled(&client, &started.key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    let path = done.file_path.expect("a done download has its file");
    holds.reread_starting.until_at_it(1).await;

    let mut damaged = std::fs::read(&path).unwrap();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 0xff;
    std::fs::write(&path, &damaged).unwrap();
    let mut events = client.download_events();
    holds.reread_starting.release();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("the damage was not told")
            .unwrap();
        if event
            == (DownloadEvent::Damaged {
                key: started.key.clone(),
            })
        {
            break;
        }
    }

    let again = settled(&client, &started.key).await;
    // The new file's read back, held at its start, then let through to
    // its end.
    holds.reread_starting.until_at_it(1).await;
    holds.reread_decided.hold();
    holds.reread_starting.let_go();
    holds.reread_decided.until_at_it(1).await;
    let film = std::fs::read(&server.media).unwrap();
    let kept = std::fs::read(again.file_path.as_ref().unwrap()).unwrap();
    assert_eq!(
        (again.phase, sha256(&kept), unverified(&dir, &started.key)),
        (DownloadPhase::Done, sha256(&film), Some(false))
    );
    holds.reread_decided.let_go();
    client.close().await;
    server.stop().await;
}

/// Whether download `key`'s manifest under `dir` still has its file to
/// read back; `None` with no manifest of it.
fn unverified(dir: &Path, key: &str) -> Option<bool> {
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(at) = dirs.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|n| n == "manifest.json")
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == key)
            {
                let manifest: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                return Some(manifest["unverified"].as_bool().unwrap_or(false));
            }
        }
    }
    None
}

/// With the server gone, a new start of the app lists the download with
/// all it needs: the film's details and tracks, its poster, and its file.
/// (The film has no markers here; they are kept as the item's details
/// gave them.)
#[tokio::test]
async fn with_no_server_the_list_has_the_details_artwork_and_file() {
    let server = server("sdk-downloads-offline", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-offline").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    client.close().await;
    let film = std::fs::read(&server.media).unwrap();
    server.stop().await;

    let offline = Client::open_with_options(storage.clone(), linux(), options(&dir, false))
        .await
        .unwrap();
    let listed = offline.downloads().list();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let d = &listed[0];
    let Item::Movie(film_item) = &d.item else {
        panic!("not the film: {:?}", d.item);
    };
    assert_eq!(
        (film_item.title.as_str(), d.username.as_str()),
        ("Alien", "alice")
    );
    assert_eq!(d.tracks.audio.len(), 1, "{:?}", d.tracks);
    assert_eq!(d.artwork.len(), 1, "{:?}", d.artwork);
    let poster = std::fs::read(&d.artwork[0].path).unwrap();
    assert!(!poster.is_empty());
    assert_eq!(
        std::fs::read(d.file_path.as_ref().unwrap()).unwrap().len(),
        film.len()
    );
    offline.close().await;
}

/// A relay on loopback, and its URL.
async fn relay() -> (iroh_relay::server::Server, url::Url) {
    use iroh_relay::server::{RelayConfig, ServerConfig};
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((std::net::Ipv4Addr::LOCALHOST, 0)));
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let addr = relay.http_addr().expect("served over HTTP");
    (relay, url::Url::parse(&format!("http://{addr}")).unwrap())
}

/// A device that knows the server only by a link naming its relay, no
/// address, downloads the film whole: dialled through the relay first.
#[tokio::test]
async fn a_server_known_only_by_its_relay_sends_the_download_whole() {
    let (relay, url) = relay().await;
    let server = server(
        "sdk-downloads-relay",
        ServerOptions {
            relays: vec![spoolframe_server::network::Relay::Custom(url.clone())],
            ..ServerOptions::default()
        },
    )
    .await;
    let home = tokio::time::timeout(Duration::from_secs(10), async {
        let url = iroh::RelayUrl::from(url.clone());
        while !server.server.addr().relay_urls().any(|u| *u == url) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(home.is_ok(), "the server never homed on the relay");
    let dir = TestDir::new("spoolframe-sdk-downloads-relay").await;
    let client = Client::open_with_options(
        Arc::new(MemoryStorage::default()),
        linux(),
        options(&dir, true),
    )
    .await
    .unwrap();
    let link = spoolframe_protocol::invite::Invite {
        relays: server.server.told().relays(),
        ..spoolframe_protocol::invite::Invite::new(spoolframe_kernel::identity::endpoint_key(
            &server.server.id(),
        ))
    }
    .link();
    client.connect_invite(&link).await.unwrap();
    client.save_invite_server(&link).await.unwrap();
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    let done = settled(&client, &key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    assert_eq!(
        sha256(&std::fs::read(done.file_path.unwrap()).unwrap()),
        sha256(&std::fs::read(&server.media).unwrap())
    );
    client.close().await;
    server.stop().await;
    drop(relay);
}

/// Where the film's playback stands on the server, for alice.
async fn on_server(session: &Session) -> spoolframe_client_sdk::types::PlaybackState {
    match session.item(movie().id()).await.unwrap().item {
        Item::Movie(m) => m.playback,
        other => panic!("not the film: {other:?}"),
    }
}

/// Watched to the end offline (past the film's 8 s), the film is watched
/// on the server once the app is open again with a session there: sent
/// by itself.
#[tokio::test]
async fn what_was_watched_offline_reaches_the_server_on_the_next_start() {
    let server = server("sdk-downloads-watch", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-watch").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    assert!(!on_server(&session).await.watched);
    client.close().await;

    // Watched with the app offline.
    let offline = Client::open_with_options(storage.clone(), linux(), options(&dir, false))
        .await
        .unwrap();
    let watched = offline
        .downloads()
        .record_position(&key, Duration::from_secs(600))
        .await
        .unwrap();
    assert!(watched.watch.pending);
    offline.close().await;

    let back = device(&server, &storage, &dir).await;
    let session = back
        .profiles(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
        )
        .await
        .unwrap()
        .remove(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !on_server(&session).await.watched {
        assert!(
            tokio::time::Instant::now() < deadline,
            "never sent: {:?}",
            on_server(&session).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while back.downloads().get(&key).unwrap().watch.pending {
        assert!(tokio::time::Instant::now() < deadline, "still pending");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    back.close().await;
    server.stop().await;
}

/// Watched offline before the user marked the film watched on another
/// device: the server keeps the newer, and the download shows it once it
/// is sent, by itself, as the device is back with a session.
#[tokio::test]
async fn an_older_offline_watch_loses_to_the_newer_one_on_the_server() {
    let server = server("sdk-downloads-older", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-older").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    client.close().await;

    // A position mid-way, with the app offline: not watched here.
    let offline = Client::open_with_options(storage.clone(), linux(), options(&dir, false))
        .await
        .unwrap();
    offline
        .downloads()
        .record_position(&key, Duration::from_secs(3))
        .await
        .unwrap();
    offline.close().await;
    // Seconds are what both sides count in: the mark is a whole second
    // and more later, whatever second boundary the two cross.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let other = server.client().await;
    let hello = Hello {
        protocol_version: PROTOCOL_VERSION,
        client_name: "test".into(),
        client_version: "0".into(),
        platform: Platform::Tvos,
        device_name: None,
        capabilities: None,
        experimental: Vec::new(),
        features: spoolframe_protocol::Features::empty(),
        language: None,
    };
    other.call(None, Request::Hello(hello)).await;
    let token = other.login("alice", PASSWORD).await;
    assert!(matches!(
        other
            .call(
                Some(&token),
                Request::MarkWatched {
                    id: movie().id().clone()
                }
            )
            .await,
        Response::Ok(Reply::Done)
    ));

    let back = device(&server, &storage, &dir).await;
    let mut events = back.download_events();
    let session = alice(&server, &back).await;
    synced(&mut events).await;
    let state = on_server(&session).await;
    assert!(state.watched, "{state:?}");
    let watch = back.downloads().get(&key).unwrap().watch;
    assert_eq!((watch.watched, watch.pending), (Some(true), false));
    back.close().await;
    server.stop().await;
}

/// The next `WatchSynced` on `events`, within 30 s: what was sent.
async fn synced(events: &mut tokio::sync::broadcast::Receiver<DownloadEvent>) -> Vec<MediaId> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(DownloadEvent::WatchSynced { items, .. })) => return items,
            Ok(Ok(_)) => {}
            other => panic!("no WatchSynced: {other:?}"),
        }
    }
}

/// Watched here with a session about, the watch reaches the server by
/// itself, and the app is told: no sync of its own, no waiting.
#[tokio::test]
async fn a_watch_made_with_a_session_here_is_sent_by_itself() {
    let server = server("sdk-downloads-wake", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-wake").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    let mut events = client.download_events();
    client.downloads().set_watched(&key, true).await.unwrap();
    assert_eq!(synced(&mut events).await, [movie().id().clone()]);
    assert!(on_server(&session).await.watched);
    assert!(!client.downloads().get(&key).unwrap().watch.pending);
    client.close().await;
    server.stop().await;
}

/// Paused, a download stays where it got to, and nothing is left to
/// move; resumed, it arrives whole.
#[tokio::test]
async fn a_paused_download_waits_and_once_resumed_arrives_whole() {
    let server = server("sdk-downloads-pause", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-pause").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    let paused = client.downloads().pause(&key).await.unwrap();
    assert_eq!(paused.phase, DownloadPhase::Paused);
    let still = settled(&client, &key).await;
    assert_eq!(still.phase, DownloadPhase::Paused);
    assert_eq!(still.file_path, None);
    client.downloads().resume(&key).await.unwrap();
    let done = settled(&client, &key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    assert_eq!(
        sha256(&std::fs::read(done.file_path.unwrap()).unwrap()),
        sha256(&std::fs::read(&server.media).unwrap())
    );
    client.close().await;
    server.stop().await;
}

/// Deleted, a download is gone from the device, files and all, and the
/// app is told.
#[tokio::test]
async fn a_deleted_download_leaves_nothing_on_the_device() {
    let server = server("sdk-downloads-delete", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-delete").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    let file = settled(&client, &key).await.file_path.unwrap();
    let mut events = client.download_events();
    client.downloads().delete(&key).await.unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DownloadEvent::Removed { key: key.clone() }
    );
    assert!(client.downloads().list().is_empty());
    assert!(!file.exists());
    assert!(client.downloads().space().unwrap().used < 1 << 20);
    client.close().await;
    server.stop().await;
}

/// Two profiles download the same film: one file, each one's download.
/// Each sees only theirs; the first one deleting it leaves it for the
/// other.
#[tokio::test]
async fn two_profiles_share_one_file_and_each_sees_their_own() {
    let server = server("sdk-downloads-shared", ServerOptions::default()).await;
    server.add_user("bob", PASSWORD, None).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-shared").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let alice = alice(&server, &client).await;
    let bob = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            "bob",
            PASSWORD,
            false,
        )
        .await
        .unwrap();
    let key = start(&client, &alice).await.key;
    let file = settled(&client, &key).await.file_path.unwrap();
    assert_eq!(start(&client, &bob).await.key, key);
    let downloads = client.downloads();
    let id = crate::support::key(server.server.id());
    downloads.set_profile(&id, &bob.user().user_id);
    assert_eq!(downloads.list().len(), 1);
    downloads.set_profile(
        &id,
        &spoolframe_protocol::UserId::from("local:someone-else"),
    );
    assert!(downloads.list().is_empty());
    assert!(downloads.get(&key).is_err());

    downloads.set_profile(&id, &alice.user().user_id);
    downloads.delete(&key).await.unwrap();
    assert!(downloads.list().is_empty());
    assert!(file.exists(), "bob's download went with alice's");
    downloads.set_profile(&id, &bob.user().user_id);
    let left = downloads.list();
    assert_eq!(
        (left.len(), left[0].phase.clone()),
        (1, DownloadPhase::Done)
    );
    downloads.delete(&key).await.unwrap();
    assert!(!file.exists());
    client.close().await;
    server.stop().await;
}

/// A profile the server refuses does not take on a download another
/// profile made here: the start fails, and the profile has none.
#[tokio::test]
async fn a_profile_the_server_refuses_takes_no_other_profile_s_download() {
    let server = server("sdk-downloads-refused", ServerOptions::default()).await;
    server.add_user("bob", PASSWORD, None).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-refused").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let alice = alice(&server, &client).await;
    let bob = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            "bob",
            PASSWORD,
            false,
        )
        .await
        .unwrap();
    let key = start(&client, &alice).await.key;
    settled(&client, &key).await;
    server.store.disable_user("bob").await.unwrap();
    let refused = client
        .downloads()
        .start(
            &bob,
            movie().id(),
            DownloadSource::Original,
            DownloadTracks::All,
        )
        .await;
    assert!(refused.is_err(), "{refused:?}");
    let downloads = client.downloads();
    downloads.set_profile(
        &crate::support::key(server.server.id()),
        &bob.user().user_id,
    );
    assert!(downloads.list().is_empty());
    client.close().await;
    server.stop().await;
}

/// Alice's download runs while bob is shown: his list is empty, but the
/// running count is every profile's, so an app does not quit on it. The
/// watch steps 0, 1, 0. Held on a mobile network, it stays under way
/// until Wi-Fi.
#[tokio::test]
async fn a_download_runs_for_one_profile_while_another_is_shown() {
    let server = server("sdk-downloads-running", ServerOptions::default()).await;
    server.add_user("bob", PASSWORD, None).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-running").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let alice = alice(&server, &client).await;
    let bob = client
        .sign_in(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
            "bob",
            PASSWORD,
            false,
        )
        .await
        .unwrap();
    let downloads = client.downloads();
    let id = crate::support::key(server.server.id());
    let mut running = downloads.watch_running();
    assert_eq!(*running.borrow_and_update(), 0);
    downloads.set_network(NetworkKind::Cellular);
    downloads.set_profile(&id, &alice.user().user_id);
    let key = start(&client, &alice).await.key;
    let steps = |want: usize| {
        let mut running = running.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(120), running.wait_for(|n| *n == want))
                .await
                .unwrap_or_else(|_| panic!("the count never got to {want}"))
                .map(|n| *n)
                .unwrap()
        }
    };
    assert_eq!(steps(1).await, 1);

    downloads.set_profile(&id, &bob.user().user_id);
    assert_eq!((downloads.list().len(), downloads.running()), (0, 1));
    downloads.set_network(NetworkKind::Unmetered);
    assert_eq!(steps(0).await, 0);
    downloads.set_profile(&id, &alice.user().user_id);
    assert_eq!(downloads.get(&key).unwrap().phase, DownloadPhase::Done);
    client.close().await;
    server.stop().await;
}

/// The PIN asked for on this device locks the profile's downloads with no
/// server, as it locks the profile online, until its PIN is given (PX-60).
#[tokio::test]
async fn offline_a_profile_whose_pin_is_asked_here_opens_only_with_it() {
    let server = server("sdk-downloads-locked", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-locked").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let first = alice(&server, &client).await;
    first.set_pin("1234", None).await.unwrap();
    first.set_pin_required(None, true).await.unwrap();
    // Signed in again, the profile starts locked; its PIN opens it.
    let session = alice(&server, &client).await;
    session.unlock("1234").await.unwrap();
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    let user_id = session.user().user_id.clone();
    client.close().await;
    let id = crate::support::key(server.server.id());
    server.stop().await;

    let offline = Client::open_with_options(storage.clone(), linux(), options(&dir, false))
        .await
        .unwrap();
    let downloads = offline.downloads();
    downloads.set_profile(&id, &user_id);
    assert!(downloads.profile_locked());
    assert!(downloads.list().is_empty());
    assert!(matches!(
        downloads.get(&key),
        Err(spoolframe_client_sdk::SdkError::ProfileLocked)
    ));
    assert!(matches!(
        downloads.unlock_offline("0000").await,
        Err(spoolframe_client_sdk::SdkError::InvalidCredentials)
    ));
    downloads.unlock_offline("1234").await.unwrap();
    assert_eq!(downloads.list().len(), 1);
    assert!(downloads.get(&key).unwrap().file_path.is_some());
    offline.close().await;
}

/// A PIN changed on another device is told to this one as a profile
/// event, and the profile shown here locks again, its old PIN no longer
/// kept for offline; a call answered that the session ended is told too.
#[tokio::test]
async fn a_pin_changed_elsewhere_locks_the_profile_here_again() {
    use spoolframe_client_sdk::{PinProof, ProfileChange, ProfileEvent, SdkError};
    let server = TestServer::start("sdk-profile-events").await;
    server.add_user("alice", PASSWORD, None).await;
    let phone_dir = TestDir::new("spoolframe-sdk-profile-events-phone").await;
    let laptop_dir = TestDir::new("spoolframe-sdk-profile-events-laptop").await;
    let phone = device(&server, &Arc::new(MemoryStorage::default()), &phone_dir).await;
    let laptop = device(&server, &Arc::new(MemoryStorage::default()), &laptop_dir).await;
    let first = alice(&server, &phone).await;
    first.set_pin("1234", None).await.unwrap();
    first.set_pin_required(None, true).await.unwrap();
    let on_phone = alice(&server, &phone).await;
    let id = crate::support::key(server.server.id());
    let user = on_phone.user().user_id.clone();
    let downloads = phone.downloads();
    downloads.set_profile(&id, &user);
    on_phone.unlock("1234").await.unwrap();
    assert!(!downloads.profile_locked());
    let mut events = phone.profile_events();

    let on_laptop = alice(&server, &laptop).await;
    let proof = PinProof::Pin { pin: "1234".into() };
    on_laptop.set_pin("5678", Some(proof)).await.unwrap();

    let told = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the phone was not told of the PIN")
        .unwrap();
    assert_eq!(
        told,
        ProfileEvent {
            server: id,
            change: ProfileChange::PinChanged {
                user: spoolframe_protocol::UserId::from(user.to_string()),
                required: true,
            },
        }
    );
    assert!(downloads.profile_locked());
    assert!(matches!(
        downloads.unlock_offline("1234").await,
        Err(SdkError::NoOfflinePin)
    ));

    server.store.disable_user("alice").await.unwrap();
    assert_eq!(
        on_phone.libraries().await.unwrap_err(),
        SdkError::SignInRequired
    );
    let ended = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the phone was not told the session ended")
        .unwrap();
    assert!(
        matches!(&ended.change, ProfileChange::SessionEnded { user: u, .. } if *u == user),
        "{ended:?}"
    );
    phone.close().await;
    laptop.close().await;
    server.stop().await;
}

/// A run an app stops from elsewhere (a UniFFI binding, whose task
/// cancellation never reaches the future) ends as cancelled with the
/// download still moving, and a later run takes it to the end. The done
/// download is serde, so an app keeps or passes it on as it is: it reads
/// back the same.
#[tokio::test]
async fn a_cancelled_run_stops_and_the_download_goes_on_later() {
    let server = server("sdk-downloads-run-cancel", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-run-cancel").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let started = start(&client, &session).await;
    let cancel = RunCancel::new();
    let run = {
        let downloads = client.downloads();
        let cancel = cancel.clone();
        tokio::spawn(async move { downloads.run_until_cancelled(&cancel).await })
    };
    cancel.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("a cancelled run returns at once")
        .unwrap()
        .unwrap();
    assert_eq!(ended, RunEnd::Cancelled);
    let done = settled(&client, &started.key).await;
    assert_eq!(done.phase, DownloadPhase::Done);
    let json = serde_json::to_string(&done).unwrap();
    assert_eq!(serde_json::from_str::<LocalDownload>(&json).unwrap(), done);
    client.close().await;
    server.stop().await;
}

/// On a mobile network downloads may not use, a run ends at once as
/// held, not waiting for nothing, and nothing is worth a background run;
/// on Wi-Fi again the download goes on and arrives.
#[tokio::test]
async fn with_cellular_held_a_run_ends_at_once_and_wi_fi_takes_it_on() {
    let server = server("sdk-downloads-held", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-held").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let downloads = client.downloads();
    downloads.set_network(NetworkKind::Cellular);
    let started = start(&client, &session).await;
    let ended = tokio::time::timeout(
        Duration::from_secs(10),
        downloads.run_until_cancelled(&RunCancel::new()),
    )
    .await
    .expect("a held run returns at once")
    .unwrap();
    let worth = downloads.worth_background();
    downloads.set_network(NetworkKind::Unmetered);
    let done = settled(&client, &started.key).await;
    assert_eq!(
        (ended, worth, done.phase),
        (RunEnd::Held, false, DownloadPhase::Done)
    );
    client.close().await;
    server.stop().await;
}

/// The fake show's episodes, by season and episode: the special (season
/// 0) first.
fn the_shows_episodes() -> [MediaId; 4] {
    [
        episode("21", "20", 0, 1).id().clone(),
        episode("12", "11", 1, 1).id().clone(),
        episode("13", "11", 1, 2).id().clone(),
        episode("15", "14", 2, 1).id().clone(),
    ]
}

/// A show's plan is every episode of every season, by season and
/// episode, but one watched when only the unwatched are asked for.
#[tokio::test]
async fn a_show_plans_its_episodes_in_order_but_the_watched() {
    let server = server("sdk-downloads-plan", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-plan").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let [special, e12, e13, e15] = the_shows_episodes();
    session.mark_watched(&e13).await.unwrap();
    let plan = client
        .downloads()
        .plan_children(&session, show().id(), true)
        .await
        .unwrap();
    let planned: Vec<_> = plan.to_start.iter().map(|i| i.id().clone()).collect();
    assert_eq!(
        (planned, plan.skipped, plan.failed.len()),
        (
            vec![special, e12, e15],
            vec![SkippedChild {
                item: e13,
                reason: SkipReason::Watched
            }],
            0
        )
    );
    client.close().await;
    server.stop().await;
}

#[tokio::test]
async fn a_film_has_no_episodes_to_download() {
    let server = server("sdk-downloads-plan-film", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-plan-film").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let planned = client
        .downloads()
        .plan_children(&session, movie().id(), false)
        .await;
    assert!(
        matches!(planned, Err(SdkError::InvalidInput(_))),
        "{planned:?}"
    );
    client.close().await;
    server.stop().await;
}

/// Watched offline, the watch reaches the server in a background
/// refresh, and nothing is left for the next one.
#[tokio::test]
async fn a_background_refresh_sends_what_was_watched_offline() {
    let server = server("sdk-downloads-refresh", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-refresh").await;
    let storage = Arc::new(MemoryStorage::default());
    let client = device(&server, &storage, &dir).await;
    let session = alice(&server, &client).await;
    let key = start(&client, &session).await.key;
    settled(&client, &key).await;
    client.close().await;

    let offline = Client::open_with_options(storage.clone(), linux(), options(&dir, false))
        .await
        .unwrap();
    offline.downloads().set_watched(&key, true).await.unwrap();
    offline.close().await;

    let back = device(&server, &storage, &dir).await;
    let report = back.downloads().refresh_all().await.unwrap();
    let session = back
        .profiles(
            &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
        )
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        (
            report.missed,
            on_server(&session).await.watched,
            back.downloads().needs_refresh(),
            back.downloads().refresh_hint(),
        ),
        (Vec::new(), true, false, None)
    );
    back.close().await;
    server.stop().await;
}

/// The profile browsed last opens at start; locked, it waits on "Who's
/// watching" for its PIN, unless that PIN unlocked its downloads offline a
/// moment ago: then that PIN opens it online too, not asked for again.
#[tokio::test]
async fn a_pin_given_offline_opens_the_profile_once_the_server_is_back() {
    let server = server("sdk-downloads-pin-carried", ServerOptions::default()).await;
    let dir = TestDir::new("spoolframe-sdk-downloads-pin-carried").await;
    let storage = Arc::new(MemoryStorage::default());
    let id = crate::support::key(server.server.id());
    let client = device(&server, &storage, &dir).await;
    let first = alice(&server, &client).await;
    first.set_pin("1234", None).await.unwrap();
    first.set_pin_required(None, true).await.unwrap();
    let session = alice(&server, &client).await;
    session.unlock("1234").await.unwrap();
    let user_id = session.user().user_id.clone();
    client.remember_last(&id, "alice").await.unwrap();
    client.close().await;

    let back = device(&server, &storage, &dir).await;
    let before = back.whos_watching(&id).await.unwrap().launch_target(true);
    back.downloads().set_profile(&id, &user_id);
    back.downloads().unlock_offline("1234").await.unwrap();
    let watching = back.whos_watching(&id).await.unwrap();
    let alice = watching.get("alice").unwrap();
    let ProfileOpens::Session(session) = &alice.opens else {
        panic!("not signed in: {:?}", alice.opens);
    };
    assert_eq!(
        (
            before,
            alice.locked,
            alice.last,
            watching.launch_target(true)
        ),
        (
            LaunchTarget::Pick,
            true,
            true,
            LaunchTarget::Open {
                username: "alice".into()
            }
        )
    );
    assert!(session.unlock_as_offline().await.unwrap());
    session.libraries().await.unwrap();
    // Once: the PIN is not held after.
    assert!(!session.unlock_as_offline().await.unwrap());
    back.close().await;
    server.stop().await;
}
