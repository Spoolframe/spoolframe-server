//! Subtitles read ahead of a play: a show's next episode as an episode
//! starts, an item as its details are opened. With real ffmpeg, ffprobe
//! and tesseract, on files with an ASS or a PGS track that a SubRip-only
//! client has read as text.

use crate::support;

use std::time::{Duration, Instant};

use spoolframe_protocol::{
    BitmapSubtitles, Error, PlaybackHandle, Reply, Request, Response, SessionId,
};
use spoolframe_types::{
    AudioCodec, ClientCapabilities, Container, MediaId, MediaKind, Namespace, SubtitleFormat,
    SubtitleMode, TrackPreferences, VideoCodec,
};
use support::{ServerOptions, TestClient, TestServer, fresh_dir};

const SRT: &str = "1\n00:00:01,000 --> 00:00:03,500\nHello there\n\n\
                   2\n00:00:05,000 --> 00:00:07,250\nGeneral Kenobi\n\n";

fn episode(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key).unwrap()
}

/// The track the episodes' files have.
#[derive(Clone, Copy)]
enum Track {
    Ass,
    Pgs,
}

/// A server whose show's first two episodes (12, then 13) are files with
/// an English `track`; and alice, who wants English subtitles always, on
/// a client that plays the files directly and takes SubRip only.
async fn ready(test: &str, track: Track) -> (TestServer, TestClient, SessionId) {
    ready_with(test, track, ServerOptions::default()).await
}

/// [`ready`], the server started with `options` otherwise.
async fn ready_with(
    test: &str,
    track: Track,
    options: ServerOptions,
) -> (TestServer, TestClient, SessionId) {
    let server = TestServer::start_with(
        fresh_dir(test).await,
        ServerOptions {
            real_media: true,
            ocr: matches!(track, Track::Pgs),
            ..options
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    match track {
        Track::Ass => server.add_text_track(SRT, "ass"),
        Track::Pgs => server.add_pgs(&[
            ("Hello there", 1_000, 3_500),
            ("General Kenobi", 5_000, 7_250),
        ]),
    }
    for key in ["12", "13"] {
        let path = spoolframe_server::test_support::episode_media(&server.media, &episode(key));
        std::fs::copy(&server.media, path).unwrap();
    }
    server.add_user("alice", "correct horse", None).await;
    let client = server.client().await;
    client
        .hello_with(
            None,
            Some(ClientCapabilities {
                video: [VideoCodec::H264].into(),
                audio: [AudioCodec::Aac].into(),
                containers: [Container::Matroska].into(),
                subtitles: [SubtitleFormat::Srt].into(),
                ..ClientCapabilities::default()
            }),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let mut preferences = TrackPreferences::default();
    preferences.subtitles.mode = SubtitleMode::Always;
    preferences.subtitles.languages = vec!["eng".into()];
    let response = client
        .call(Some(&session), Request::SetTrackPreferences { preferences })
        .await;
    assert_eq!(response, Response::Ok(Reply::Done));
    (server, client, session)
}

/// Tracks read ahead so far.
fn read_ahead(server: &TestServer) -> f64 {
    server
        .metrics
        .families()
        .iter()
        .find(|f| f.name == "spoolframe_subtitles_read_ahead_total")
        .and_then(|f| f.value(&[("outcome", "done")]))
        .expect("the read ahead's metric")
}

/// Wait until `done` tracks were read ahead.
async fn read_ahead_reaches(server: &TestServer, done: f64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while read_ahead(server) < done {
        assert!(Instant::now() < deadline, "not read ahead in time");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Start `id` with the tracks alice's preferences choose.
async fn start(client: &TestClient, session: &SessionId, id: MediaId) -> PlaybackHandle {
    match client
        .call(
            Some(session),
            Request::StartPlayback {
                id,
                selection: None,
                start_ms: None,
                bitmap: BitmapSubtitles::Auto,
                quality: Default::default(),
                display: None,
                capabilities: None,
                onward_share: None,
                source: None,
            },
        )
        .await
    {
        Response::Ok(Reply::PlaybackStarted { handle, .. }) => handle,
        other => panic!("playback did not start: {other:?}"),
    }
}

/// The subtitle's text at the first ask: there at once, from the cache.
async fn text_at_once(client: &TestClient, session: &SessionId, handle: &PlaybackHandle) -> String {
    match client
        .call(
            Some(session),
            Request::ReadSubtitle {
                handle: handle.clone(),
                offset: 0,
                version: None,
            },
        )
        .await
    {
        Response::Ok(Reply::SubtitleChunk { bytes, .. }) => String::from_utf8(bytes).unwrap(),
        Response::Err(Error::SubtitleNotReady { done_percent }) => {
            panic!("not read ahead: {done_percent}% read")
        }
        other => panic!("no subtitle: {other:?}"),
    }
}

/// An episode's playback reads its show's next episode's subtitle ahead,
/// as that episode will be played: then it is there at its first ask.
#[tokio::test]
async fn an_episode_s_playback_reads_the_next_episode_s_subtitle_ahead() {
    let (server, client, session) = ready("subtitle-ahead-next", Track::Ass).await;
    start(&client, &session, episode("12")).await;
    read_ahead_reaches(&server, 1.0).await;
    let next = start(&client, &session, episode("13")).await;
    assert_eq!(text_at_once(&client, &session, &next).await, SRT);
    client.close().await;
    server.stop().await;
}

/// An episode's playback wakes the next episode's disk: the start of its
/// file is read, once however often the episode starts.
#[tokio::test]
async fn an_episode_s_playback_wakes_the_next_episode_s_disk_once() {
    let (server, client, session) = ready("warm-up-next", Track::Ass).await;
    start(&client, &session, episode("12")).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while server.warm_up.counts().files < 1 {
        assert!(
            Instant::now() < deadline,
            "the next episode's disk not woken"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let size = std::fs::metadata(spoolframe_server::test_support::episode_media(
        &server.media,
        &episode("13"),
    ))
    .unwrap()
    .len();
    assert_eq!(
        server.warm_up.counts().bytes,
        size.min(spoolframe_server::warm_up::WARM_BYTES)
    );
    start(&client, &session, episode("12")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.warm_up.counts().files, 1, "read again at once");
    client.close().await;
    server.stop().await;
}

/// With `subtitles.read_ahead` off, nothing is read ahead, though the
/// next up is still told (the next episode's disk is woken).
#[tokio::test]
async fn with_the_read_ahead_off_no_subtitle_is_read_ahead() {
    let (server, client, session) = ready_with(
        "subtitle-ahead-off",
        Track::Ass,
        ServerOptions {
            subtitles_read_ahead: false,
            ..ServerOptions::default()
        },
    )
    .await;
    start(&client, &session, episode("12")).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while server.warm_up.counts().files < 1 {
        assert!(Instant::now() < deadline, "the next up was never told");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read_ahead(&server), 0.0);
    assert_eq!(server.warm_up.counts().files, 1);
    client.close().await;
    server.stop().await;
}

/// With `media.warm_next_episode` off, no disk is woken; the subtitle
/// is still read ahead.
#[tokio::test]
async fn with_the_warm_up_off_no_disk_is_woken() {
    let (server, client, session) = ready_with(
        "warm-up-off",
        Track::Ass,
        ServerOptions {
            warm_next_episode: false,
            ..ServerOptions::default()
        },
    )
    .await;
    start(&client, &session, episode("12")).await;
    read_ahead_reaches(&server, 1.0).await;
    assert_eq!(server.warm_up.counts(), Default::default());
    client.close().await;
    server.stop().await;
}

/// Opening an item's details wakes no disk: it may never be played.
#[tokio::test]
async fn an_item_s_details_wake_no_disk() {
    let (server, client, session) = ready("warm-up-details", Track::Ass).await;
    let opened = client
        .call(Some(&session), Request::Item { id: episode("13") })
        .await;
    assert!(matches!(opened, Response::Ok(Reply::Item { .. })));
    read_ahead_reaches(&server, 1.0).await;
    assert_eq!(server.warm_up.counts().files, 0);
    client.close().await;
    server.stop().await;
}

/// Opening an item's details reads its subtitle ahead; opening them
/// again looks nothing up: the catalog is not asked for its file again.
#[tokio::test]
async fn an_item_s_details_read_its_subtitle_ahead_once() {
    let (server, client, session) = ready("subtitle-ahead-details", Track::Ass).await;
    let id = episode("13");
    let open = || client.call(Some(&session), Request::Item { id: id.clone() });
    assert!(matches!(open().await, Response::Ok(Reply::Item { .. })));
    read_ahead_reaches(&server, 1.0).await;
    server.catalog.take_calls(&id);
    assert!(matches!(open().await, Response::Ok(Reply::Item { .. })));
    // The read ahead's look, if any, is a task of its own: given time
    // to ask for the file, as the first open's did well within this.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let looked = server.catalog.take_calls(&id);
    assert!(
        !looked.contains(&"media_path"),
        "looked up again: {looked:?}"
    );
    assert_eq!(read_ahead(&server), 1.0, "a cached track was read again");
    let handle = start(&client, &session, episode("13")).await;
    assert_eq!(text_at_once(&client, &session, &handle).await, SRT);
    client.close().await;
    server.stop().await;
}

/// A PGS track is read ahead too, with OCR: the Blu-ray remux's case,
/// where reading it took 68 s.
#[tokio::test]
async fn an_episode_s_playback_reads_the_next_episode_s_pgs_ahead() {
    let (server, client, session) = ready("subtitle-ahead-pgs", Track::Pgs).await;
    start(&client, &session, episode("12")).await;
    read_ahead_reaches(&server, 1.0).await;
    let next = start(&client, &session, episode("13")).await;
    assert_eq!(text_at_once(&client, &session, &next).await, SRT);
    client.close().await;
    server.stop().await;
}

/// Opening an item's details reads it from the catalog once: what a
/// track override applies to comes from the item the details show, not
/// from asking again.
#[tokio::test]
async fn an_item_s_details_are_read_once_for_its_read_ahead() {
    let (server, client, session) = ready("subtitle-ahead-catalog", Track::Ass).await;
    let id = episode("13");
    server.catalog.take_calls(&id);
    let opened = client
        .call(Some(&session), Request::Item { id: id.clone() })
        .await;
    assert!(matches!(opened, Response::Ok(Reply::Item { .. })));
    read_ahead_reaches(&server, 1.0).await;
    let items = server
        .catalog
        .take_calls(&id)
        .into_iter()
        .filter(|call| *call == "item")
        .count();
    assert_eq!(
        items, 1,
        "the read ahead asked the catalog for the item again"
    );
    client.close().await;
    server.stop().await;
}

/// A subtitle picked mid-play is the show's pick: the next episode,
/// looked at before with no subtitle, is looked at again with it and its
/// subtitle read ahead.
#[tokio::test]
async fn a_subtitle_picked_mid_play_is_read_ahead_for_the_next_episode() {
    let (server, client, session) = ready("subtitle-ahead-picked", Track::Ass).await;
    let response = client
        .call(
            Some(&session),
            Request::SetTrackPreferences {
                preferences: TrackPreferences::default(),
            },
        )
        .await;
    assert_eq!(response, Response::Ok(Reply::Done));
    let handle = start(&client, &session, episode("12")).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while server.warm_up.counts().files < 1 {
        assert!(Instant::now() < deadline, "the next up was never told");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(read_ahead(&server), 0.0, "read ahead with subtitles off");
    let changed = client
        .call(
            Some(&session),
            Request::ChangeSubtitle {
                handle,
                subtitle: Some(0),
                bitmap: BitmapSubtitles::Auto,
                position_ms: 0,
                display: None,
                onward_share: None,
            },
        )
        .await;
    assert!(
        matches!(changed, Response::Ok(Reply::PlaybackChanged { .. })),
        "{changed:?}"
    );
    read_ahead_reaches(&server, 1.0).await;
    let next = start(&client, &session, episode("13")).await;
    assert_eq!(text_at_once(&client, &session, &next).await, SRT);
    client.close().await;
    server.stop().await;
}
