//! Downloads' core (PX-38, before the wire): files written with real
//! ffmpeg, ffprobe and tesseract from films made at test time, through
//! the server's own `Downloads`. Which file a request becomes is tested
//! in `downloads::plan`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use spoolframe_media::MediaDescriptor;
use spoolframe_media::sandbox::Tool;
use spoolframe_server::downloads::plan::{Decision, Source, Tracks};
use spoolframe_server::downloads::{
    DeviceClass, DownloadError, DownloadState, FailureCause, PrepareRequest, Prepared,
};
use spoolframe_server::optimized::Deleted;
use spoolframe_server::principal::Principal;
use spoolframe_server::store::optimized::CopyTarget;
use spoolframe_types::BitmapPreference;

use crate::support::{ServerOptions, TestServer, fresh_dir, movie};

/// Who prepares the downloads.
fn alice() -> Principal {
    "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c"
        .parse()
        .unwrap()
}

/// A server with real ffmpeg and ffprobe, as `options` say otherwise.
async fn server(test: &str, options: ServerOptions) -> TestServer {
    TestServer::start_with(
        fresh_dir(test).await,
        ServerOptions {
            real_media: true,
            ..options
        },
    )
    .await
}

/// Write the movie: 2 s of H.264 with an AAC and an AC-3 track, and
/// English, French and German SubRip subtitles, in Matroska.
pub(crate) fn write_film(server: &TestServer) {
    let dir = server.media.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y"]
        .map(String::from)
        .to_vec();
    args.extend(
        [
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
        ]
        .map(String::from),
    );
    for (i, word) in ["Hello", "Bonjour", "Hallo"].iter().enumerate() {
        let srt = dir.join(format!("sub-{i}.srt"));
        std::fs::write(&srt, format!("1\n00:00:00,500 --> 00:00:01,500\n{word}\n")).unwrap();
        args.extend(["-i".into(), srt.display().to_string()]);
    }
    for map in ["0:v", "1:a", "2:a", "3:s", "4:s", "5:s"] {
        args.extend(["-map".into(), map.into()]);
    }
    args.extend(
        [
            "-t",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-c:a:0",
            "aac",
            "-c:a:1",
            "ac3",
            "-ac",
            "2",
            "-c:s",
            "srt",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:1",
            "language=fre",
            "-metadata:s:s:2",
            "language=ger",
        ]
        .map(String::from),
    );
    args.push(server.media.display().to_string());
    let status = std::process::Command::new("ffmpeg")
        .args(&args)
        .status()
        .expect("ffmpeg runs");
    assert!(status.success(), "ffmpeg could not make the film");
}

async fn describe(media: &Path) -> MediaDescriptor {
    let prober = spoolframe_media::Prober::new(
        Tool::unconfined("ffprobe"),
        spoolframe_media::Prober::DEFAULT_TIMEOUT,
    );
    (*prober.describe(media).await.unwrap()).clone()
}

/// `tracks` of the movie for a `class` device, from `source`, the viewer
/// wanting picture subtitles as `bitmap`.
async fn prepare(
    server: &TestServer,
    class: DeviceClass,
    source: Source,
    tracks: Tracks,
    bitmap: BitmapPreference,
) -> Prepared {
    let descriptor = describe(&server.media).await;
    let media_id = movie().id().clone();
    server
        .downloads
        .prepare(PrepareRequest {
            principal: alice(),
            media_id: &media_id,
            media: &server.media,
            descriptor: &descriptor,
            class,
            capabilities: None,
            source,
            tracks,
            bitmap,
            default_subtitle: None,
        })
        .await
        .unwrap()
}

/// The first audio track and the first two subtitles.
fn one_audio_two_subtitles() -> Tracks {
    Tracks::Chosen {
        audio: vec![0],
        subtitles: vec![0, 1],
    }
}

/// The first audio track alone.
fn first_audio() -> Tracks {
    Tracks::Chosen {
        audio: vec![0],
        subtitles: Vec::new(),
    }
}

/// Download `id`'s state once it has one of `done`'s, for at most 60 s.
async fn until(
    server: &TestServer,
    id: &str,
    done: impl Fn(&DownloadState) -> bool,
) -> DownloadState {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = server
            .downloads
            .state(&alice(), &spoolframe_protocol::DownloadId::from(id))
            .await
            .unwrap()
            .expect("the download is there");
        if done(&state) {
            return state;
        }
        assert!(Instant::now() < deadline, "the download stays {state:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Download `id`'s file once ready: where it is, and its SHA-256.
async fn ready(server: &TestServer, id: &str) -> (PathBuf, String) {
    let state = until(server, id, |s| {
        matches!(
            s,
            DownloadState::Ready { .. } | DownloadState::Failed { .. }
        )
    })
    .await;
    let DownloadState::Ready { sha256, .. } = state else {
        panic!("the download failed: {state:?}");
    };
    let read = server
        .downloads
        .open_read(&alice(), &spoolframe_protocol::DownloadId::from(id))
        .await
        .unwrap();
    (read.path.clone(), sha256)
}

/// What ffprobe says of `entries` in `file`, a line each.
fn probe(file: &Path, entries: &str) -> Vec<String> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(file)
        .output()
        .expect("ffprobe runs");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| l.trim_end_matches(',').trim_matches('"').to_owned())
        .collect()
}

#[tokio::test]
async fn an_apple_download_of_one_audio_and_two_subtitles_is_an_mp4_with_exactly_those() {
    let server = server("downloads-apple-tracks", ServerOptions::default()).await;
    write_film(&server);
    let prepared = prepare(
        &server,
        DeviceClass::Apple,
        Source::Original,
        one_audio_two_subtitles(),
        BitmapPreference::AsText,
    )
    .await;
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    assert_eq!(
        (
            probe(&file, "format=format_name"),
            probe(&file, "stream=codec_name"),
            probe(&file, "stream_tags=language")
        ),
        (
            vec!["mov,mp4,m4a,3gp,3g2,mj2".to_owned()],
            ["h264", "aac", "mov_text", "mov_text"]
                .map(String::from)
                .to_vec(),
            ["und", "und", "eng", "fre"].map(String::from).to_vec()
        )
    );
    server.stop().await;
}

/// sf-ios, 2026-10-21: a subtitle from OpenSubtitles (a file of its own,
/// its language in two letters) says its language in the Apple file, and
/// the viewer's pick is the one default track: not the file's own
/// default.
#[tokio::test]
async fn an_apple_download_names_every_subtitle_s_language_and_marks_the_viewer_s_pick_default() {
    let server = server("downloads-apple-pick", ServerOptions::default()).await;
    write_film(&server);
    let mut descriptor = describe(&server.media).await;
    let srt = server.media.with_file_name("opensubtitles-en.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:01,500\nHello\n").unwrap();
    descriptor.subtitles[0].default = true;
    descriptor.subtitles.push(spoolframe_media::SubtitleStream {
        source: spoolframe_media::SubtitleSource::External { path: srt },
        language: Some("en".into()),
        title: Some("OpenSubtitles".into()),
        default: false,
        ..descriptor.subtitles[0].clone()
    });
    let media_id = movie().id().clone();
    let prepared = server
        .downloads
        .prepare(PrepareRequest {
            principal: alice(),
            media_id: &media_id,
            media: &server.media,
            descriptor: &descriptor,
            class: DeviceClass::Apple,
            capabilities: None,
            source: Source::Original,
            tracks: Tracks::Chosen {
                audio: vec![0],
                subtitles: vec![0, 3],
            },
            bitmap: BitmapPreference::AsText,
            default_subtitle: Some(3),
        })
        .await
        .unwrap();
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    assert_eq!(
        (
            probe(&file, "stream=codec_name"),
            probe(&file, "stream_tags=language"),
            probe(&file, "stream_disposition=default"),
        ),
        (
            ["h264", "aac", "mov_text", "mov_text"]
                .map(String::from)
                .to_vec(),
            ["und", "und", "eng", "eng"].map(String::from).to_vec(),
            ["1", "1", "0", "1"].map(String::from).to_vec(),
        )
    );
    server.stop().await;
}

#[tokio::test]
async fn a_linux_download_is_matroska() {
    let server = server("downloads-linux", ServerOptions::default()).await;
    write_film(&server);
    let prepared = prepare(
        &server,
        DeviceClass::Linux,
        Source::Original,
        one_audio_two_subtitles(),
        BitmapPreference::AsText,
    )
    .await;
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    assert_eq!(
        probe(&file, "stream=codec_name"),
        ["h264", "aac", "subrip", "subrip"]
    );
    server.stop().await;
}

/// Matroska with every track, for Linux: the film itself, byte for byte.
#[tokio::test]
async fn a_file_sent_as_it_is_is_the_film_itself() {
    let server = server("downloads-as-is", ServerOptions::default()).await;
    write_film(&server);
    let prepared = prepare(
        &server,
        DeviceClass::Linux,
        Source::Original,
        Tracks::All,
        BitmapPreference::AsText,
    )
    .await;
    let (file, sha) = ready(&server, prepared.id.as_str()).await;
    let film = std::fs::read(&server.media).unwrap();
    let film_sha: String = <sha2::Sha256 as sha2::Digest>::digest(&film)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        (prepared.decision, file, sha),
        (Decision::AsIs, server.media.clone(), film_sha)
    );
    server.stop().await;
}

/// Prepared as it is for Linux with every track, and ready.
async fn ready_as_is(server: &TestServer) -> Prepared {
    let prepared = prepare(
        server,
        DeviceClass::Linux,
        Source::Original,
        Tracks::All,
        BitmapPreference::AsText,
    )
    .await;
    ready(server, prepared.id.as_str()).await;
    assert_eq!(prepared.decision, Decision::AsIs);
    prepared
}

/// The media file rewritten with a byte more: another size and SHA-256.
fn change_media(server: &TestServer) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&server.media)
        .unwrap();
    file.write_all(&[0]).unwrap();
}

/// A special file in a ready download's place (here a FIFO with no
/// writer) is refused at once: its open does not wait for a writer, so
/// no thread of the blocking pool is pinned until one comes. The open
/// still runs on the blocking pool, but nothing a test can make stalls an
/// open with O_NONBLOCK; a hung network mount would, and is not made here.
#[tokio::test(flavor = "current_thread")]
async fn a_download_file_that_is_a_fifo_is_refused_at_once() {
    let server = server("downloads-open-fifo", ServerOptions::default()).await;
    write_film(&server);
    let prepared = ready_as_is(&server).await;
    std::fs::remove_file(&server.media).unwrap();
    let fifo = std::ffi::CString::new(server.media.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: mkfifo(3) reads the NUL-ended path, which outlives it.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        server.downloads.open_read(&alice(), &prepared.id),
    )
    .await;
    let Ok(read) = read else {
        // Let the open waiting on the blocking pool end, so the runtime
        // can shut down, then fail.
        let _writer = std::fs::OpenOptions::new().write(true).open(&server.media);
        panic!("the open waited for a writer");
    };
    assert!(
        matches!(read, Err(DownloadError::Open(_))),
        "{:?}",
        read.map(|r| r.size)
    );
    assert!(
        no_reader_waits(&server.media),
        "an open of the FIFO is still waiting"
    );
}

/// Whether nothing has `fifo` open to read: a writer's open that does not
/// wait fails with ENXIO then.
fn no_reader_waits(fifo: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt as _;
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo);
    matches!(opened, Err(e) if e.raw_os_error() == Some(libc::ENXIO))
}

/// Review 2026-10-20, finding 4: a file sent as it is is the media file
/// itself; once that changed, it is not served under the size and
/// SHA-256 it had, and the download fails, saying why.
#[tokio::test]
async fn a_file_sent_as_it_is_whose_media_changed_is_not_read() {
    let server = server("downloads-as-is-changed", ServerOptions::default()).await;
    write_film(&server);
    let prepared = ready_as_is(&server).await;
    change_media(&server);
    let read = server.downloads.open_read(&alice(), &prepared.id).await;
    let state = server
        .downloads
        .state(&alice(), &prepared.id)
        .await
        .unwrap();
    assert!(
        matches!(read, Err(DownloadError::NotReady)),
        "{:?}",
        read.map(|r| r.size)
    );
    assert!(
        matches!(
            &state,
            Some(DownloadState::Failed { reason, cause: FailureCause::SourceMissing })
                if reason.contains("changed")
        ),
        "{state:?}"
    );
    server.stop().await;
}

/// The same, found at start.
#[tokio::test]
async fn a_file_sent_as_it_is_whose_media_changed_fails_at_start() {
    let server = server("downloads-as-is-restart", ServerOptions::default()).await;
    write_film(&server);
    let prepared = ready_as_is(&server).await;
    change_media(&server);
    let server = server.restart().await;
    let state = server
        .downloads
        .state(&alice(), &prepared.id)
        .await
        .unwrap();
    assert!(
        matches!(
            &state,
            Some(DownloadState::Failed { reason, cause: FailureCause::SourceMissing })
                if reason.contains("changed")
        ),
        "{state:?}"
    );
    server.stop().await;
}

/// Review 2026-10-20, finding 1: the sweep removes only the files the
/// area writes; another file in its directory stays.
#[tokio::test]
async fn a_file_the_area_did_not_write_is_kept() {
    let server = server("downloads-foreign-file", ServerOptions::default()).await;
    let stray = server.downloads.dir().join("Alien (1979).mkv");
    std::fs::write(&stray, b"not the area's").unwrap();
    server.downloads.sweep().await.unwrap();
    assert!(stray.exists(), "the sweep removed a file it did not write");
    server.stop().await;
}

/// The folders a server from before the ownership mark has: the copy
/// pool's tracks in `optimized.dir`, the downloads area in its
/// `downloads`, neither marked and neither with a `making` (as a restored
/// backup can leave them). Both are adopted, their files kept.
#[tokio::test]
async fn a_pool_and_downloads_area_from_before_the_mark_are_adopted() {
    use spoolframe_server::store::optimized::{CopyState, CopyVideo, NewCopy};
    use spoolframe_types::VideoCodec;
    let server = server("downloads-adopt-layout", ServerOptions::default()).await;
    write_film(&server);
    let copy = server
        .pool()
        .request(NewCopy {
            media_id: movie().id().clone(),
            media_path: server.media.display().to_string(),
            source_stamp: spoolframe_server::files::stamp_text(&server.media)
                .await
                .unwrap(),
            target: CopyTarget::Profile("Mobile".into()),
            video: CopyVideo {
                codec: VideoCodec::H264,
                height: 144,
                max_bitrate: Some(200_000),
                tone_map: false,
                copied: false,
            },
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while server
        .pool()
        .progress(&copy.id)
        .await
        .unwrap()
        .unwrap()
        .state
        != CopyState::Ready
    {
        assert!(Instant::now() < deadline, "the copy is never made");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let tracks: Vec<PathBuf> = server
        .store
        .optimized_tracks()
        .await
        .unwrap()
        .iter()
        .map(|t| server.pool().track_file(&t.id))
        .collect();
    let (download, _) = ready(&server, linux_first_audio(&server).await.id.as_str()).await;
    let pool = server.dir.join("optimized");
    let area = pool.join("downloads");
    assert!(download.starts_with(&area) && !tracks.is_empty());
    let dir = server.dir.clone();
    server.stop().await;
    for folder in [&pool, &area] {
        std::fs::remove_file(folder.join(spoolframe_server::files::OWNED_MARK)).unwrap();
        std::fs::remove_dir_all(folder.join("making")).unwrap();
    }
    let server = TestServer::start_in(dir).await;
    assert_eq!(
        (
            pool.join(spoolframe_server::files::OWNED_MARK).exists(),
            area.join(spoolframe_server::files::OWNED_MARK).exists(),
            tracks.iter().all(|t| t.exists()),
            download.exists(),
        ),
        (true, true, true, true)
    );
    server.stop().await;
}

/// The file written again, after its download was cancelled and asked
/// for anew, is the same bytes: a device's SHA-256 check holds.
#[tokio::test]
async fn a_file_written_twice_has_the_same_sha256() {
    let server = server("downloads-twice", ServerOptions::default()).await;
    write_film(&server);
    let ask = || {
        prepare(
            &server,
            DeviceClass::Apple,
            Source::Original,
            one_audio_two_subtitles(),
            BitmapPreference::AsText,
        )
    };
    let first = ask().await;
    let (file, sha) = ready(&server, first.id.as_str()).await;
    assert!(server.downloads.cancel(&alice(), &first.id).await.unwrap());
    assert!(!file.exists(), "the file stayed after its download went");
    let again = ask().await;
    let (_, sha_again) = ready(&server, again.id.as_str()).await;
    assert_eq!(sha_again, sha);
    server.stop().await;
}

/// A remade stored video track (a GPU encode may not be the same bytes)
/// is another file: the device starts over rather than resuming.
#[tokio::test]
async fn a_remade_stored_video_track_gives_a_new_content_key() {
    let server = server("downloads-remade", ServerOptions::default()).await;
    write_film(&server);
    let ask = || {
        prepare(
            &server,
            DeviceClass::Apple,
            Source::Profile("Mobile (H.264)".into()),
            first_audio(),
            BitmapPreference::AsText,
        )
    };
    let first = ask().await;
    assert!(
        matches!(first.decision, Decision::Convert { .. }),
        "{first:?}"
    );
    ready(&server, first.id.as_str()).await;
    let copy = server
        .store
        .optimized_copies()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.target == CopyTarget::Profile("Mobile (H.264)".into()))
        .unwrap();
    assert_eq!(server.pool().delete(&copy.id).await.unwrap(), Deleted::Now);
    let again = ask().await;
    assert_ne!(again.content_key, first.content_key);
    server.stop().await;
}

/// The movie with an English PGS track (subtitle 0), for a server that
/// reads pictures as text.
async fn with_pgs(test: &str) -> TestServer {
    let server = server(
        test,
        ServerOptions {
            ocr: true,
            ..ServerOptions::default()
        },
    )
    .await;
    server.generate_media(4, "libx264", "aac");
    server.add_pgs(&[("Hello there", 500, 2_500)]);
    server
}

#[tokio::test]
async fn picture_subtitles_are_read_as_text_into_an_apple_download_with_text_chosen() {
    let server = with_pgs("downloads-ocr-text").await;
    let prepared = prepare(
        &server,
        DeviceClass::Apple,
        Source::Original,
        Tracks::All,
        BitmapPreference::AsText,
    )
    .await;
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    assert_eq!(
        (prepared.left_out, probe(&file, "stream=codec_name")),
        (
            Vec::new(),
            ["h264", "aac", "mov_text"].map(String::from).to_vec()
        )
    );
    server.stop().await;
}

#[tokio::test]
async fn picture_subtitles_are_left_out_of_an_apple_download_with_pictures_chosen() {
    let server = with_pgs("downloads-ocr-pictures").await;
    let prepared = prepare(
        &server,
        DeviceClass::Apple,
        Source::Original,
        Tracks::All,
        BitmapPreference::Pictures,
    )
    .await;
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    assert_eq!(
        (
            prepared
                .left_out
                .iter()
                .map(|(at, _)| *at)
                .collect::<Vec<_>>(),
            probe(&file, "stream=codec_name")
        ),
        (vec![0], ["h264", "aac"].map(String::from).to_vec())
    );
    server.stop().await;
}

/// The movie's first audio track for a Linux device.
async fn linux_first_audio(server: &TestServer) -> Prepared {
    prepare(
        server,
        DeviceClass::Linux,
        Source::Original,
        first_audio(),
        BitmapPreference::AsText,
    )
    .await
}

/// A restart keeps the id, and a ready file whose file is there is not
/// written again.
#[tokio::test]
async fn a_download_s_id_and_ready_file_survive_a_restart() {
    let server = server("downloads-restart", ServerOptions::default()).await;
    write_film(&server);
    let first = linux_first_audio(&server).await;
    let (file, _) = ready(&server, first.id.as_str()).await;
    let written = std::fs::metadata(&file).unwrap().modified().unwrap();
    let server = server.restart().await;
    let again = linux_first_audio(&server).await;
    assert_eq!(
        (
            again.id,
            matches!(again.state, DownloadState::Ready { .. }),
            std::fs::metadata(&file).unwrap().modified().unwrap()
        ),
        (first.id, true, written)
    );
    server.stop().await;
}

#[tokio::test]
async fn a_file_is_removed_a_day_after_its_last_read() {
    let server = server("downloads-expiry", ServerOptions::default()).await;
    write_film(&server);
    let prepared = prepare(
        &server,
        DeviceClass::Linux,
        Source::Original,
        first_audio(),
        BitmapPreference::AsText,
    )
    .await;
    let (file, _) = ready(&server, prepared.id.as_str()).await;
    server.clock.advance(Duration::from_secs(23 * 60 * 60));
    server.downloads.sweep().await.unwrap();
    let kept = file.exists();
    server.clock.advance(Duration::from_secs(2 * 60 * 60));
    server.downloads.sweep().await.unwrap();
    let state = server
        .downloads
        .state(&alice(), &prepared.id)
        .await
        .unwrap();
    assert_eq!(
        (
            kept,
            file.exists(),
            matches!(
                state,
                Some(DownloadState::Failed {
                    cause: FailureCause::Other,
                    ..
                })
            )
        ),
        (true, false, true)
    );
    server.stop().await;
}

/// With room for one file, a second waits until the first goes.
#[tokio::test]
async fn over_the_area_s_limit_a_new_file_waits() {
    let dir = fresh_dir("downloads-budget").await;
    let first_server = TestServer::start_with(
        dir.clone(),
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    write_film(&first_server);
    let film = std::fs::metadata(&first_server.media).unwrap().len();
    first_server.stop().await;
    let server = TestServer::start_with(
        dir,
        ServerOptions {
            real_media: true,
            downloads_max_size: film + film / 2,
            ..ServerOptions::default()
        },
    )
    .await;
    let first = prepare(
        &server,
        DeviceClass::Linux,
        Source::Original,
        first_audio(),
        BitmapPreference::AsText,
    )
    .await;
    ready(&server, first.id.as_str()).await;
    let second = prepare(
        &server,
        DeviceClass::Linux,
        Source::Original,
        one_audio_two_subtitles(),
        BitmapPreference::AsText,
    )
    .await;
    // Written, a file this small takes well under this.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let waited = server.downloads.state(&alice(), &second.id).await.unwrap();
    assert!(server.downloads.cancel(&alice(), &first.id).await.unwrap());
    let then = until(&server, second.id.as_str(), |s| {
        matches!(
            s,
            DownloadState::Ready { .. } | DownloadState::Failed { .. }
        )
    })
    .await;
    assert_eq!(
        (waited, matches!(then, DownloadState::Ready { .. })),
        (Some(DownloadState::Waiting), true)
    );
    server.stop().await;
}
