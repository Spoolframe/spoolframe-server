//! `Prober` with stand-in ffprobe scripts, so timeouts, failures and the
//! cache can be tested without real media.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use spoolframe_media::sandbox::Tool;
use spoolframe_media::{ProbeError, Prober, SubtitleSource};

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"))
}

/// A fresh media directory for one test, in a directory of its own under
/// a random name (removed when the first value is dropped), so runs at
/// once never share one. The stand-in ffprobe and its call log live in its
/// `bin` sibling, so they never change the media directory the cache
/// watches.
async fn scratch(test: &str) -> (spoolframe_test_dir::TestDir, PathBuf) {
    let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-prober-{test}")).await;
    let root = tmp.as_ref();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join("media")).unwrap();
    let media = root.join("media");
    (tmp, media)
}

fn bin(dir: &Path) -> PathBuf {
    dir.parent().unwrap().join("bin")
}

/// Writes an executable script. The text goes to a plain file first and
/// `install` makes the script from it, so this process never holds the
/// script open for writing: a child another test forks at that moment
/// would inherit the handle, and running the script would then fail with
/// "Text file busy" (ETXTBSY).
fn write_script(path: &Path, text: &str) {
    let source = path.with_extension("txt");
    std::fs::write(&source, text).unwrap();
    let status = std::process::Command::new("install")
        .args(["-m", "755"])
        .arg(&source)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "install {} failed", path.display());
}

/// A stand-in ffprobe: logs each path it is asked about to `calls`, then
/// runs `body` with the path in `$path`.
fn fake_ffprobe(dir: &Path, body: &str) -> PathBuf {
    let script = bin(dir).join("ffprobe");
    let calls = bin(dir).join("calls");
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nfor path; do :; done\necho \"$path\" >> '{}'\n{body}\n",
            calls.display()
        ),
    );
    script
}

/// Answers with the forced-subtitle MKV for media and the SRT fixture for
/// `.srt` files.
fn ffprobe_with_fixtures(dir: &Path) -> PathBuf {
    fake_ffprobe(
        dir,
        &format!(
            "case \"$path\" in *.srt) cat '{}' ;; *) cat '{}' ;; esac",
            fixture("external-srt"),
            fixture("mkv-forced-subs")
        ),
    )
}

fn calls(dir: &Path) -> usize {
    std::fs::read_to_string(bin(dir).join("calls"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn media(dir: &Path) -> PathBuf {
    let path = dir.join("Movie.mkv");
    std::fs::write(&path, b"not really a movie").unwrap();
    path
}

fn prober(ffprobe: PathBuf) -> Prober {
    Prober::new(Tool::unconfined(ffprobe), Duration::from_secs(10))
}

#[tokio::test]
async fn a_subtitle_file_beside_the_media_is_added_with_its_name_s_language() {
    let (_tmp, dir) = scratch("external").await;
    let movie = media(&dir);
    std::fs::write(dir.join("Movie.en.forced.srt"), b"").unwrap();
    let d = prober(ffprobe_with_fixtures(&dir))
        .describe(&movie)
        .await
        .unwrap();
    let last = d.subtitles.last().unwrap();
    assert_eq!(
        last.source,
        SubtitleSource::External {
            path: dir.join("Movie.en.forced.srt")
        }
    );
    assert_eq!(last.codec, "subrip");
    assert_eq!(last.language.as_deref(), Some("en"));
    assert!(last.forced);
    assert!(d.tracks().subtitles.last().unwrap().external);
}

#[tokio::test]
async fn an_sdh_subtitle_file_gets_the_sdh_role() {
    let (_tmp, dir) = scratch("external-sdh").await;
    let movie = media(&dir);
    std::fs::write(dir.join("Movie.en.sdh.srt"), b"").unwrap();
    let d = prober(ffprobe_with_fixtures(&dir))
        .describe(&movie)
        .await
        .unwrap();
    let last = d.subtitles.last().unwrap();
    assert_eq!(last.role, spoolframe_types::SubtitleRole::Sdh);
    assert_eq!(last.language.as_deref(), Some("en"));
}

/// PX-02: a downloaded subtitle, a file of the server's own, is listed
/// after the file's own subtitles without being probed, until it is taken
/// away; the file's own keep their places.
#[tokio::test]
async fn an_added_subtitle_comes_after_the_file_s_own_until_taken_away() {
    let (_tmp, dir) = scratch("added").await;
    let movie = media(&dir);
    let prober = prober(ffprobe_with_fixtures(&dir));
    let own = prober.describe(&movie).await.unwrap().subtitles.clone();
    let downloaded = spoolframe_media::SubtitleStream {
        source: SubtitleSource::External {
            path: PathBuf::from("/state/subtitles/downloaded/d1.srt"),
        },
        codec: "subrip".into(),
        kind: spoolframe_media::SubtitleKind::Text,
        language: Some("en".into()),
        title: Some("English (OpenSubtitles)".into()),
        forced: false,
        default: false,
        role: spoolframe_types::SubtitleRole::Full,
    };
    prober.set_added_subtitles(&movie, vec![downloaded.clone()]);
    let with = prober.describe(&movie).await.unwrap();
    assert_eq!(with.subtitles[..own.len()], own[..]);
    assert_eq!(with.subtitles.last(), Some(&downloaded));
    assert_eq!(with.subtitles.len(), own.len() + 1);
    prober.set_added_subtitles(&movie, Vec::new());
    assert_eq!(prober.describe(&movie).await.unwrap().subtitles, own);
    // Probed once: the added file never was.
    assert_eq!(calls(&dir), 1);
}

#[tokio::test]
async fn an_unchanged_file_is_probed_once() {
    let (_tmp, dir) = scratch("cache-hit").await;
    let movie = media(&dir);
    let prober = prober(ffprobe_with_fixtures(&dir));
    let first = prober.describe(&movie).await.unwrap();
    let second = prober.describe(&movie).await.unwrap();
    assert_eq!(calls(&dir), 1);
    assert_eq!(first, second);
}

#[tokio::test]
async fn a_changed_file_is_probed_again() {
    let (_tmp, dir) = scratch("cache-size").await;
    let movie = media(&dir);
    let prober = prober(ffprobe_with_fixtures(&dir));
    prober.describe(&movie).await.unwrap();
    std::fs::write(&movie, b"a different, longer movie").unwrap();
    prober.describe(&movie).await.unwrap();
    assert_eq!(calls(&dir), 2);
}

#[tokio::test]
async fn a_new_subtitle_file_is_noticed() {
    let (_tmp, dir) = scratch("cache-new-subtitle").await;
    let movie = media(&dir);
    let prober = prober(ffprobe_with_fixtures(&dir));
    let before = prober.describe(&movie).await.unwrap().subtitles.len();
    std::fs::write(dir.join("Movie.srt"), b"").unwrap();
    let after = prober.describe(&movie).await.unwrap().subtitles.len();
    assert_eq!(after, before + 1);
}

/// Answers with the forced-subtitle MKV for media, and with the SRT
/// fixture for an `.srt` file only when it has something in it: an empty
/// one is not a subtitle.
fn ffprobe_reading_srt_contents(dir: &Path) -> PathBuf {
    fake_ffprobe(
        dir,
        &format!(
            "case \"$path\" in *.srt) [ -s \"$path\" ] || exit 1; cat '{}' ;; *) cat '{}' ;; esac",
            fixture("external-srt"),
            fixture("mkv-forced-subs")
        ),
    )
}

fn external_count(d: &spoolframe_media::MediaDescriptor) -> usize {
    d.subtitles
        .iter()
        .filter(|s| matches!(s.source, SubtitleSource::External { .. }))
        .count()
}

/// A subtitle file rewritten where it is (which leaves its directory's
/// mtime as it was) is described again: an empty one that was no
/// subtitle is one once it has a text.
#[tokio::test]
async fn a_rewritten_subtitle_file_is_noticed() {
    let (_tmp, dir) = scratch("cache-rewritten-subtitle").await;
    let movie = media(&dir);
    let srt = dir.join("Movie.en.srt");
    std::fs::write(&srt, b"").unwrap();
    let prober = prober(ffprobe_reading_srt_contents(&dir));
    assert_eq!(external_count(&prober.describe(&movie).await.unwrap()), 0);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&srt)
        .unwrap()
        .write_all(b"1\n00:00:01,000 --> 00:00:02,000\nHello\n")
        .unwrap();
    assert_eq!(external_count(&prober.describe(&movie).await.unwrap()), 1);
}

/// A subtitle file taken away is gone from the next description.
#[tokio::test]
async fn a_removed_subtitle_file_is_noticed() {
    let (_tmp, dir) = scratch("cache-removed-subtitle").await;
    let movie = media(&dir);
    std::fs::write(dir.join("Movie.en.srt"), b"x").unwrap();
    let prober = prober(ffprobe_reading_srt_contents(&dir));
    assert_eq!(external_count(&prober.describe(&movie).await.unwrap()), 1);
    std::fs::remove_file(dir.join("Movie.en.srt")).unwrap();
    assert_eq!(external_count(&prober.describe(&movie).await.unwrap()), 0);
}

/// Another file in the film's directory (an `.nfo`, a download's part)
/// is no reason to run ffprobe again: only the film and its subtitle
/// files are.
#[tokio::test]
async fn another_file_beside_the_media_is_no_reason_to_probe_again() {
    let (_tmp, dir) = scratch("cache-other-file").await;
    let movie = media(&dir);
    let prober = prober(ffprobe_with_fixtures(&dir));
    prober.describe(&movie).await.unwrap();
    std::fs::write(dir.join("Movie.nfo"), b"<movie/>").unwrap();
    prober.describe(&movie).await.unwrap();
    assert_eq!(calls(&dir), 1);
}

#[tokio::test]
async fn a_hung_ffprobe_is_stopped_and_named_by_path() {
    let (_tmp, dir) = scratch("timeout").await;
    let movie = media(&dir);
    let prober = Prober::new(
        Tool::unconfined(fake_ffprobe(&dir, "sleep 30")),
        Duration::from_millis(200),
    );
    let err = prober.describe(&movie).await.unwrap_err();
    assert!(matches!(err, ProbeError::TimedOut { .. }), "{err}");
    assert!(err.to_string().contains(movie.to_str().unwrap()), "{err}");
}

#[tokio::test]
async fn a_failing_ffprobe_reports_its_stderr_and_the_path() {
    let (_tmp, dir) = scratch("failure").await;
    let movie = media(&dir);
    let err = prober(fake_ffprobe(&dir, "echo 'Invalid data found' >&2; exit 1"))
        .describe(&movie)
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("Invalid data found"), "{text}");
    assert!(text.contains(movie.to_str().unwrap()), "{text}");
}

#[tokio::test]
async fn a_missing_ffprobe_is_named() {
    let (_tmp, dir) = scratch("no-ffprobe").await;
    let movie = media(&dir);
    let err = prober(dir.join("no-such-ffprobe"))
        .describe(&movie)
        .await
        .unwrap_err();
    assert!(matches!(err, ProbeError::Spawn { .. }), "{err}");
    assert!(err.to_string().contains("no-such-ffprobe"), "{err}");
}

#[tokio::test]
async fn garbage_output_is_an_error_not_an_empty_descriptor() {
    let (_tmp, dir) = scratch("garbage").await;
    let movie = media(&dir);
    let err = prober(fake_ffprobe(&dir, "echo 'not json'"))
        .describe(&movie)
        .await
        .unwrap_err();
    assert!(matches!(err, ProbeError::Unreadable { .. }), "{err}");
}

/// The MP4 fixture with the format's `field` (a time in seconds) set to
/// `seconds`.
fn mp4_with_format_time(dir: &Path, field: &str, seconds: &str) -> PathBuf {
    let json = std::fs::read_to_string(fixture("mp4-h264-aac")).unwrap();
    // The streams have the same start_time and duration; the format's are
    // the ones at its indent, before its size.
    let (old, new) = match field {
        "start_time" => (
            "\n        \"start_time\": \"0.000000\",\n        \"duration\"".to_owned(),
            format!("\n        \"start_time\": \"{seconds}\",\n        \"duration\""),
        ),
        "duration" => (
            "\"duration\": \"6638.677167\",\n        \"size\"".to_owned(),
            format!("\"duration\": \"{seconds}\",\n        \"size\""),
        ),
        _ => unreachable!("not a format time: {field}"),
    };
    assert!(json.contains(&old), "the fixture's {field} moved");
    let out = bin(dir).join("probe.json");
    std::fs::write(&out, json.replacen(&old, &new, 1)).unwrap();
    fake_ffprobe(dir, &format!("cat '{}'", out.display()))
}

// PX-10's ffprobe_json fuzzing: a time past `Duration`'s range made the
// parse panic (`Duration::from_secs_f64`) instead of failing.
#[tokio::test]
async fn a_duration_too_long_for_a_duration_is_an_error_not_a_panic() {
    let (_tmp, dir) = scratch("huge-duration").await;
    let movie = media(&dir);
    let ffprobe = mp4_with_format_time(&dir, "duration", "88888888888888888000");
    let err = prober(ffprobe).describe(&movie).await.unwrap_err();
    assert!(matches!(err, ProbeError::Unreadable { .. }), "{err}");
}

#[tokio::test]
async fn a_start_time_too_late_for_a_duration_is_an_error_not_a_panic() {
    let (_tmp, dir) = scratch("huge-start").await;
    let movie = media(&dir);
    let ffprobe = mp4_with_format_time(&dir, "start_time", "88888888888888888888");
    let err = prober(ffprobe).describe(&movie).await.unwrap_err();
    assert!(matches!(err, ProbeError::Unreadable { .. }), "{err}");
}

#[tokio::test]
async fn an_infinite_duration_is_an_error_not_a_panic() {
    let (_tmp, dir) = scratch("infinite-duration").await;
    let movie = media(&dir);
    let ffprobe = mp4_with_format_time(&dir, "duration", "inf");
    let err = prober(ffprobe).describe(&movie).await.unwrap_err();
    assert!(matches!(err, ProbeError::Unreadable { .. }), "{err}");
}

#[tokio::test]
async fn a_file_with_no_audio_or_video_is_an_error() {
    let (_tmp, dir) = scratch("no-media").await;
    let movie = media(&dir);
    let err = prober(fake_ffprobe(
        &dir,
        &format!("cat '{}'", fixture("external-srt")),
    ))
    .describe(&movie)
    .await
    .unwrap_err();
    assert!(matches!(err, ProbeError::NoMedia { .. }), "{err}");
}

#[tokio::test]
async fn a_broken_subtitle_file_is_skipped() {
    let (_tmp, dir) = scratch("broken-subtitle").await;
    let movie = media(&dir);
    std::fs::write(dir.join("Movie.srt"), b"").unwrap();
    let ffprobe = fake_ffprobe(
        &dir,
        &format!(
            "case \"$path\" in *.srt) exit 1 ;; *) cat '{}' ;; esac",
            fixture("mkv-forced-subs")
        ),
    );
    let d = prober(ffprobe).describe(&movie).await.unwrap();
    assert!(
        d.subtitles
            .iter()
            .all(|s| matches!(s.source, SubtitleSource::Embedded { .. }))
    );
}

#[tokio::test]
async fn a_missing_media_file_is_named() {
    let (_tmp, dir) = scratch("missing-media").await;
    let err = prober(ffprobe_with_fixtures(&dir))
        .describe(&dir.join("Gone.mkv"))
        .await
        .unwrap_err();
    assert!(matches!(err, ProbeError::Stat { .. }), "{err}");
    assert!(err.to_string().contains("Gone.mkv"), "{err}");
}

/// Finding 51 (G-2): ffprobe's stdout was read whole into the server. A
/// crafted file can make it print gigabytes. Past the cap the run is
/// stopped and refused. 70 MB is past the 64 MiB cap.
#[tokio::test]
async fn a_description_past_the_output_cap_is_refused() {
    let (_tmp, dir) = scratch("describe-too-much").await;
    let movie = media(&dir);
    let err = prober(fake_ffprobe(&dir, "head -c 70000000 /dev/zero"))
        .describe(&movie)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("more than"), "{err}");
}

/// Finding 51 (G-2): one line per packet, so a file of tiny packets makes
/// the keyframe listing as long as it likes.
#[tokio::test]
async fn a_keyframe_listing_past_the_output_cap_is_refused() {
    let (_tmp, dir) = scratch("keyframes-too-much").await;
    let movie = media(&dir);
    let err = prober(fake_ffprobe(&dir, "yes 0.000000,K__ | head -c 70000000"))
        .keyframes(&movie)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("more than"), "{err}");
}

/// This process's nice value, as /proc gives it.
fn own_nice() -> String {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    // After the command's name, which may hold spaces, in brackets.
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    after.split(' ').nth(16).unwrap().to_owned()
}

/// A description for work no one waits on runs ffprobe at the lowest
/// priority; one a playback waits on, as the server runs.
#[tokio::test]
async fn an_idle_description_runs_ffprobe_at_the_lowest_priority() {
    let (_tmp, dir) = scratch("idle").await;
    let movie = media(&dir);
    let nice = bin(&dir).join("nice");
    let ffprobe = fake_ffprobe(
        &dir,
        &format!(
            "stat=$(cat /proc/$$/stat); stat=${{stat##*) }}; \
             echo \"$stat\" | cut -d' ' -f17 >> '{}'; cat '{}'",
            nice.display(),
            fixture("mkv-forced-subs")
        ),
    );
    let prober = prober(ffprobe);
    prober.describe_idle(&movie).await.unwrap();
    // Another file, not kept: run again, as a playback's.
    let other = dir.join("Other.mkv");
    std::fs::write(&other, b"not really a movie either").unwrap();
    prober.describe(&other).await.unwrap();
    let seen = std::fs::read_to_string(&nice).unwrap();
    let seen: Vec<&str> = seen.lines().collect();
    assert_eq!(seen, ["19", own_nice().as_str()]);
}
