//! Picture subtitles read as text in the background
//! ([`spoolframe_server::ocr_ahead`]): every bitmap track, newest items
//! first, waiting while anything converts or a playback's OCR runs, taken
//! over by a playback, and not read again after a restart. With real
//! ffmpeg, ffprobe and tesseract, or a tesseract that never ends.

use crate::support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use spoolframe_protocol::{BitmapSubtitles, Reply, Request, Response};
use spoolframe_server::ocr_ahead::OcrAheadState;
use spoolframe_server::subtitles::OcrMode;
use spoolframe_types::{
    AudioCodec, ClientCapabilities, Container, MediaId, MediaKind, Namespace, SubtitleFormat,
    VideoCodec,
};
use support::{ServerOptions, TestServer, fresh_dir};

const CUES: [(&str, u64, u64); 2] = [
    ("Hello there", 1_000, 3_500),
    ("General Kenobi", 5_000, 7_250),
];

fn movie() -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap()
}

/// A tesseract that lists English and never reads anything.
fn endless_tesseract(dir: &std::path::Path) -> PathBuf {
    let tesseract = dir.join("endless-tesseract");
    support::write_script(
        &tesseract,
        "#!/bin/sh\n\
         if [ \"$1\" = --list-langs ]; then\n\
         printf 'List of available languages (1):\\neng\\n'\n\
         exit 0\n\
         fi\n\
         exec sleep 600\n",
    );
    tesseract
}

/// A server whose movie has an English PGS track, its background OCR
/// off until the test turns it on, in `mode`, reading with `tesseract`
/// (the real one if `None`).
async fn ready(test: &str, mode: OcrMode, tesseract: Option<PathBuf>) -> TestServer {
    let dir = fresh_dir(test).await;
    std::fs::create_dir_all(&dir).unwrap();
    let tesseract = tesseract.unwrap_or_else(|| PathBuf::from("tesseract"));
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: mode,
            tesseract,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.add_pgs(&CUES);
    server
}

/// Wait up to `secs` for `what` of the background's counts to hold.
async fn until(
    server: &TestServer,
    secs: u64,
    what: impl Fn(&spoolframe_server::ocr_ahead::OcrAheadCounts) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let counts = server.ocr_ahead.counts();
        if what(&counts) {
            return;
        }
        assert!(Instant::now() < deadline, "not in time: {counts:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The texts in the subtitle cache with `extension`.
fn cached(server: &TestServer, extension: &str) -> usize {
    std::fs::read_dir(server.dir.join("cache").join("subtitles"))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == extension))
        .count()
}

/// The track is read once, as SubRip and WebVTT both, with no one
/// asking: a playback of either kind finds it in the cache.
#[tokio::test]
async fn a_picture_track_is_read_in_the_background_as_both_text_formats() {
    let server = ready("ocr-bg-reads", OcrMode::IfNotSupported, None).await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.done == 1).await;
    assert_eq!((cached(&server, "srt"), cached(&server, "vtt")), (1, 1));
    assert_eq!(server.ocr_ahead.counts().settled, 1);
    until(&server, 10, |c| c.state == OcrAheadState::Idle).await;
    server.stop().await;
}

/// With `subtitles.ocr = "never"` the background, started as a server
/// starts it, is off and reads nothing; the same server switched to
/// `always` reads the track, so it was there to be read.
#[tokio::test]
async fn in_never_nothing_is_read_in_the_background() {
    let dir = fresh_dir("ocr-bg-never").await;
    std::fs::create_dir_all(&dir).unwrap();
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Never,
            ocr_ahead: true,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.add_pgs(&CUES);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!(
        (counts.done, counts.failed, counts.state.clone()),
        (0, 0, OcrAheadState::Off),
        "{counts:?}"
    );
    assert_eq!(cached(&server, "srt"), 0);
    server.debug.subtitles.set_mode(OcrMode::Always);
    until(&server, 60, |c| c.done == 1).await;
    server.stop().await;
}

/// A tesseract with no language data can read no track: the background
/// is off, rather than walking and probing every file again and again.
#[tokio::test]
async fn with_no_ocr_language_the_background_is_off() {
    let dir = fresh_dir("ocr-bg-no-language").await;
    std::fs::create_dir_all(&dir).unwrap();
    let tesseract = dir.join("languageless-tesseract");
    support::write_script(
        &tesseract,
        "#!/bin/sh\n\
         printf 'List of available languages (0):\\n'\n\
         exit 0\n",
    );
    let server = ready(
        "ocr-bg-no-language-run",
        OcrMode::IfNotSupported,
        Some(tesseract),
    )
    .await;
    assert!(server.debug.subtitles.ocr().languages().is_empty());
    server.ocr_ahead.set_on(true);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!(counts.state, OcrAheadState::Off, "{counts:?}");
    assert_eq!(server.ocr_ahead.queued(), 0, "{counts:?}");
    server.stop().await;
}

/// While anything converts, the background does not even probe a file:
/// ffprobe is disk and CPU too. Once the conversion ends, it does.
#[tokio::test]
async fn the_background_probes_nothing_while_anything_converts() {
    let dir = fresh_dir("ocr-bg-no-probe").await;
    std::fs::create_dir_all(&dir).unwrap();
    let probes = dir.join("probes.log");
    let ffprobe = dir.join("logging-ffprobe");
    support::write_script(
        &ffprobe,
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec ffprobe \"$@\"\n",
            probes.display()
        ),
    );
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            real_ffprobe: Some(ffprobe),
            ocr: true,
            ocr_mode: OcrMode::Always,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.add_pgs(&CUES);
    let probed = || std::fs::read_to_string(&probes).map_or(0, |log| log.lines().count());
    let converting = server.jobs.encoding().begin();
    let before = probed();
    server.ocr_ahead.set_on(true);
    until(&server, 10, |c| c.state == OcrAheadState::Waiting).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(probed(), before, "probed while a conversion ran");
    drop(converting);
    until(&server, 60, |c| c.done == 1).await;
    assert!(probed() > before);
    server.stop().await;
}

/// Switched to `never` while it waits, the background says it is off,
/// not waiting.
#[tokio::test]
async fn switched_to_never_the_background_is_off() {
    let server = ready("ocr-bg-off", OcrMode::Always, None).await;
    let _converting = server.jobs.encoding().begin();
    server.ocr_ahead.set_on(true);
    until(&server, 10, |c| c.state == OcrAheadState::Waiting).await;
    server.debug.subtitles.set_mode(OcrMode::Never);
    until(&server, 10, |c| c.state == OcrAheadState::Off).await;
    server.stop().await;
}

/// A track that cannot be read leaves its file to be looked at again on
/// the next walk, rather than passed over until the server restarts.
#[tokio::test]
async fn a_file_with_a_failed_track_is_looked_at_again() {
    let dir = fresh_dir("ocr-bg-failed").await;
    std::fs::create_dir_all(&dir).unwrap();
    let tesseract = dir.join("failing-tesseract");
    support::write_script(
        &tesseract,
        "#!/bin/sh\n\
         if [ \"$1\" = --list-langs ]; then\n\
         printf 'List of available languages (1):\\neng\\n'\n\
         exit 0\n\
         fi\n\
         exit 1\n",
    );
    let server = ready("ocr-bg-failed-track", OcrMode::Always, Some(tesseract)).await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.failed == 1).await;
    until(&server, 10, |c| c.state == OcrAheadState::Idle).await;
    assert_eq!(server.ocr_ahead.counts().settled, 0);
    server.stop().await;
}

/// The catalog's newest go first: an episode just added is read before
/// the movie the library walk lists.
#[tokio::test]
async fn the_newest_item_is_read_first() {
    let server = ready("ocr-bg-newest", OcrMode::Always, None).await;
    let episode = MediaId::new(Namespace::Plex, MediaKind::Episode, "12").unwrap();
    std::fs::copy(
        &server.media,
        spoolframe_server::test_support::episode_media(&server.media, &episode),
    )
    .unwrap();
    server
        .catalog
        .set_newest(vec![spoolframe_server::test_support::episode(
            "12", "11", 1, 1,
        )]);
    server.ocr_ahead.set_on(true);
    let deadline = Instant::now() + Duration::from_secs(60);
    let first = loop {
        if let OcrAheadState::Reading(id) = server.ocr_ahead.counts().state {
            break id;
        }
        assert!(Instant::now() < deadline, "nothing read");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(first, episode);
    server.stop().await;
}

/// Nothing is read while a conversion runs (or a playback is being
/// prepared); once it ends, the track is.
#[tokio::test]
async fn the_background_waits_while_anything_converts() {
    let server = ready("ocr-bg-converting", OcrMode::Always, None).await;
    let converting = server.jobs.encoding().begin();
    server.ocr_ahead.set_on(true);
    until(&server, 10, |c| c.state == OcrAheadState::Waiting).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!(
        (counts.done, counts.state.clone()),
        (0, OcrAheadState::Waiting),
        "{counts:?}"
    );
    drop(converting);
    until(&server, 60, |c| c.done == 1).await;
    server.stop().await;
}

/// A playback asking for the track the background is reading takes it
/// over, read at once at the normal priority; the background then waits
/// while that playback's OCR runs, rather than read anything beside it.
#[tokio::test]
async fn a_playback_takes_over_the_track_and_the_background_waits_for_it() {
    let dir = fresh_dir("ocr-bg-taken-over").await;
    std::fs::create_dir_all(&dir).unwrap();
    let tesseract = endless_tesseract(&dir);
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Always,
            tesseract,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.add_pgs(&CUES);
    server.ocr_ahead.set_on(true);
    until(&server, 30, |c| c.state == OcrAheadState::Reading(movie())).await;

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
    let response = client
        .call(
            Some(&session),
            Request::StartPlayback {
                id: movie(),
                selection: Some(spoolframe_protocol::Selection {
                    audio: Some(0),
                    subtitle: Some(0),
                }),
                start_ms: None,
                bitmap: BitmapSubtitles::Text,
                quality: Default::default(),
                display: None,
                capabilities: None,
                onward_share: None,
                source: None,
            },
        )
        .await;
    assert!(
        matches!(response, Response::Ok(Reply::PlaybackStarted { .. })),
        "{response:?}"
    );
    until(&server, 10, |c| c.state == OcrAheadState::Waiting).await;
    // The playback's read is the track's now, and it waits on nothing.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!(counts.state, OcrAheadState::Waiting, "{counts:?}");
    assert_eq!((counts.done, counts.failed), (0, 0));
    client.close().await;
    server.stop().await;
}

/// What was read before a restart is found in the cache after it, and
/// not read again.
#[tokio::test]
async fn after_a_restart_what_was_read_is_not_read_again() {
    let server = ready("ocr-bg-restart", OcrMode::Always, None).await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.done == 1).await;
    let dir = server.dir.clone();
    server.stop().await;
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Always,
            ..ServerOptions::default()
        },
    )
    .await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.cached == 1).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!((counts.done, counts.failed), (0, 0), "{counts:?}");
    server.stop().await;
}

/// A PGS file put beside a film after the background settled it (it had
/// nothing to read) is read on the next walk: the settled film is known
/// by its subtitle files too, not by the film alone.
#[tokio::test]
async fn a_sidecar_added_after_a_film_was_settled_is_read() {
    let dir = fresh_dir("ocr-bg-new-sidecar").await;
    std::fs::create_dir_all(&dir).unwrap();
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Always,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.ocr_ahead.set_on(true);
    until(&server, 30, |c| {
        c.settled == 1 && c.state == OcrAheadState::Idle
    })
    .await;
    assert_eq!(server.ocr_ahead.counts().done, 0);
    server.write_pgs_sidecar(&CUES);
    // The next walk, the film itself as it was.
    server.ocr_ahead.walk().walk_again();
    until(&server, 60, |c| c.done == 1).await;
    server.stop().await;
}

/// A track whose SubRip is cached but not its WebVTT (a cache from
/// before one read made both, or a trim that took one) is read again,
/// so an HLS play finds it too.
#[tokio::test]
async fn a_track_cached_in_one_format_only_is_read_again() {
    let server = ready("ocr-bg-one-format", OcrMode::Always, None).await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.done == 1).await;
    let dir = server.dir.clone();
    server.stop().await;
    for entry in std::fs::read_dir(dir.join("cache").join("subtitles"))
        .unwrap()
        .flatten()
    {
        if entry.path().extension().is_some_and(|x| x == "vtt") {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Always,
            ..ServerOptions::default()
        },
    )
    .await;
    server.ocr_ahead.set_on(true);
    until(&server, 60, |c| c.done == 1 || c.cached == 1).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!((counts.done, counts.cached), (1, 0), "{counts:?}");
    assert_eq!((cached(&server, "srt"), cached(&server, "vtt")), (1, 1));
    server.stop().await;
}

/// The background stops at nine tenths of `subtitles.cache_mb` rather
/// than push out what is there: with 1 MiB, nine tenths of it taken,
/// nothing is read and the cache keeps what it had.
#[tokio::test]
async fn the_background_stops_at_nine_tenths_of_the_cache() {
    let dir = fresh_dir("ocr-bg-cache-full").await;
    // Filled before the server starts, as after a restart: the server
    // counts the cache at start and as it writes, not on every track.
    let kept = dir.join("cache").join("subtitles").join("kept.srt");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, vec![b'x'; 950 * 1024]).unwrap();
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            ocr: true,
            ocr_mode: OcrMode::Always,
            subtitle_cache_bytes: 1 << 20,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(10, "libx264", "aac");
    server.add_pgs(&CUES);
    server.ocr_ahead.set_on(true);
    until(&server, 30, |c| c.state == OcrAheadState::CacheFull).await;
    let counts = server.ocr_ahead.counts();
    assert_eq!((counts.done, counts.failed), (0, 0), "{counts:?}");
    assert!(kept.exists());
    server.stop().await;
}
