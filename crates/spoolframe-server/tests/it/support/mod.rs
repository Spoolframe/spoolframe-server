//! A server with a fake catalog, and in-process Iroh client endpoints that
//! talk `spoolframe/client/1` to it, relays off. Shared by the integration
//! tests (and P1-13's LAN test).

// Each test file uses part of this module.
#![allow(dead_code)]

pub mod idp;

pub use spoolframe_server::test_support::{
    A_TITLE_OVER_A_FRAME, FakeCatalog, episode, fake_ffprobe, library, markers, movie, poster,
    show, write_script,
};

use parking_lot::Mutex;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, RelayMode};
use serde::Serialize;
use spoolframe_catalog::Catalog;
use spoolframe_media::Prober;
use spoolframe_media::ocr::Ocr;
use spoolframe_media::sandbox::{GpuDevices, Mode, Sandbox, Tool};
use spoolframe_protocol::codec::{read_frame, write_frame};
use spoolframe_protocol::streams::bi;
use spoolframe_protocol::{ArtworkRequest, ArtworkResponse, ArtworkSize};
use spoolframe_protocol::{
    CLIENT_ALPN, Hello, LoginPassword, PROTOCOL_VERSION, Reply, Request, RequestEnvelope, Response,
    SessionId,
};
use spoolframe_protocol::{MediaRead, MediaReadResponse, PlaybackHandle, ServerInfo};
use spoolframe_server::artwork::ArtworkCache;
use spoolframe_server::auth::{Auth, hash_password};
use spoolframe_server::clock::Clock;
use spoolframe_server::encode::job::Jobs;
use spoolframe_server::encode::{JobLimits, Units};
use spoolframe_server::identity;
use spoolframe_server::network::{EndpointOptions, Server, ServerName, Services};
use spoolframe_server::playback::Playbacks;
use spoolframe_server::previews::{PreviewSettings, PreviewSources, Previews, When};
use spoolframe_server::store::Store;
use spoolframe_server::subtitles::{OcrSettings, Subtitles};
use spoolframe_server::transcode::Transcoding;
use spoolframe_server::watch::{Watch, WatchRules};
use spoolframe_types::{ArtworkId, ClientCapabilities, SearchScope};
use tokio::io::AsyncWriteExt;

/// An SDK client that does not listen on the LAN (PX-10). A developer's
/// own server announces itself there, and a client that hears it lists it
/// in `Client::servers`, so a test's result would depend on the network.
/// The test servers are dialled at the addresses a test gives. Only the
/// LAN tests, in their private network namespace, listen.
pub async fn sdk_client(
    storage: Arc<dyn spoolframe_client_sdk::Storage>,
    device: spoolframe_client_sdk::Device,
) -> Result<spoolframe_client_sdk::Client, spoolframe_client_sdk::SdkError> {
    let options = spoolframe_client_sdk::ClientOptions {
        lan_discovery: false,
        ..spoolframe_client_sdk::ClientOptions::default()
    };
    spoolframe_client_sdk::Client::open_with_options(storage, device, options).await
}

/// Transcoding that has not detected anything: the software baseline.
/// No test runs a real ffmpeg.
pub fn transcoding() -> Arc<Transcoding> {
    Arc::new(Transcoding::new(
        Tool::unconfined("/nonexistent/ffmpeg"),
        Vec::new(),
        std::env::temp_dir(),
    ))
}

/// Transcoding with the software encoders real ffmpeg has, as a server
/// detects them, and no GPU.
pub async fn detected_transcoding() -> Arc<Transcoding> {
    let transcoding =
        Transcoding::new(Tool::unconfined("ffmpeg"), Vec::new(), std::env::temp_dir());
    transcoding.detect().await;
    Arc::new(transcoding)
}

/// The media tools' sandbox for a server on `dir`, as the server's own
/// (PX-11 finding 34), but for what it hides: the tests' films are in the
/// state directory, so the database, the key and the secrets beside them
/// are hidden rather than the whole of it; and the synced subtitles
/// (PX-03), which ffmpeg reads through their directory, as it must where
/// the whole state directory is hidden.
pub fn media_sandbox(dir: &Path) -> Sandbox {
    Sandbox::new(
        Mode::Required,
        vec![
            dir.join("spoolframe.db"),
            dir.join("endpoint.key"),
            dir.join("secrets"),
            dir.join("subtitles"),
        ],
        GpuDevices::default(),
    )
    .expect("this kernel has Landlock")
}

/// A real tool (a bare name, looked up in `PATH`) confined in `sandbox`; a
/// stand-in script (a path) as it is: it lives in the state directory,
/// and is a shell script whose tools a confined shell cannot start.
pub fn tool(program: &Path, sandbox: &Sandbox) -> Tool {
    if program.components().count() == 1 {
        Tool::new(program, sandbox.clone())
    } else {
        Tool::unconfined(program)
    }
}

/// The server's binary. `CARGO_BIN_EXE_*` is where cargo built it, fixed
/// at compile time; a test run from a nextest archive (CI builds the tests
/// once, and each third runs them elsewhere) has it where nextest
/// extracted it, which nextest says at run time.
pub fn server_binary() -> std::path::PathBuf {
    [
        "NEXTEST_BIN_EXE_spoolframe-server",
        "NEXTEST_BIN_EXE_spoolframe_server",
    ]
    .iter()
    .find_map(std::env::var_os)
    .map_or_else(
        || env!("CARGO_BIN_EXE_spoolframe-server").into(),
        std::path::PathBuf::from,
    )
}

/// The server's own binary as its subtitle decoder (finding 45), confined
/// in `sandbox` as the server confines it.
pub fn decoder(sandbox: &Sandbox) -> Tool {
    Tool::new(server_binary(), sandbox.clone())
}

/// A search of everything for `query`, up to 10 per group.
pub fn search(query: &str) -> spoolframe_protocol::SearchRequest {
    spoolframe_protocol::SearchRequest {
        query: query.into(),
        limit: 10,
        scope: SearchScope::All,
        kind: None,
        library: None,
    }
}

/// The playback timings of a test server. Idling out is the server's
/// own limit (30 minutes): a test that needs a playback idle moves
/// [`TestServer::clock`] on, so a slow machine never idles one out
/// mid-test. Rechecks stay short, for the requests a test makes in real
/// time.
pub const PLAYBACK_IDLE: Duration = spoolframe_server::playback::IDLE;
pub const PLAYBACK_RECHECK: Duration = Duration::from_millis(300);

/// A Linux-client-like device that takes a progressive stream: H.264 and
/// AAC in Matroska, so an AC-3 file needs its audio converted.
pub fn progressive_capabilities() -> ClientCapabilities {
    use spoolframe_types::{AudioCodec, Container, Delivery, VideoCodec};
    ClientCapabilities {
        video: [VideoCodec::H264].into(),
        audio: [AudioCodec::Aac].into(),
        containers: [Container::Matroska].into(),
        delivery: vec![Delivery::Progressive],
        ..ClientCapabilities::default()
    }
}

/// An Apple-like device that takes HLS: H.264 and AAC in MP4, so an AC-3
/// file has its audio converted and its video copied.
/// Marks the copy of a test that [`alone`] runs.
const ALONE: &str = "SPOOLFRAME_TEST_ALONE";

/// Run `test` (as `--exact` names it: `refusals::a_test`) again in a
/// process where no other test runs, and assert it passed there. `true`
/// in that copy, which runs the body; `false` here.
///
/// A test that reads the server's log ([`Warnings`], [`LogCapture`])
/// needs it. tracing decides once per call site, for every thread,
/// whether a line there is wanted at all. While the test's subscriber is
/// the only one, a call site another test's server reaches first is asked
/// of that thread's subscriber, which is none, and stays off for the test
/// too: its line is never logged.
pub fn alone(test: &str) -> bool {
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{test} alone:\n{log}");
    assert!(log.contains("1 passed"), "{test} did not run:\n{log}");
    false
}

/// A capture of the log is sound only in a test run [`alone`].
fn assert_alone() {
    assert!(
        std::env::var_os(ALONE).is_some(),
        "a test that reads the log runs alone: see `support::alone`"
    );
}

/// The server's log at WARN and above, as text, for as long as the guard
/// is held. Captured on this thread only: a `#[tokio::test]` runtime runs
/// the server's tasks on the test's own thread. Only in a test run
/// [`alone`].
#[derive(Clone, Default)]
pub struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Warnings {
    pub fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        assert_alone();
        let warnings = Self::default();
        let writer = warnings.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (warnings, tracing::subscriber::set_default(subscriber))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }
}

impl std::io::Write for Warnings {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One event the server logged, with its fields as text (`message` among
/// them), or one span it opened.
#[derive(Debug, Clone)]
pub struct Logged {
    pub level: tracing::Level,
    pub target: String,
    pub fields: std::collections::BTreeMap<String, String>,
}

impl Logged {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

/// Everything the server logs at every level, events and spans, field by
/// field, for as long as the guard is held. Captured on this thread only,
/// as [`Warnings`] is. Only in a test run [`alone`].
#[derive(Clone, Default)]
pub struct LogCapture(Arc<Mutex<Vec<Logged>>>);

/// The target of the refused-request log (finding 46).
pub const REFUSED: &str = "spoolframe::refused";

impl LogCapture {
    pub fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt as _;
        assert_alone();
        let capture = Self::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        (capture, tracing::subscriber::set_default(subscriber))
    }

    /// Every line of the refused-request log so far.
    pub fn refused(&self) -> Vec<Logged> {
        self.0
            .lock()
            .iter()
            .filter(|line| line.target == REFUSED)
            .cloned()
            .collect()
    }

    /// What was captured, as text: what a secret must never be in. That
    /// is every line at DEBUG and above (`-v`), and the server's own at
    /// every level. Libraries' TRACE (`-vv`) is left out: jsonrpsee's
    /// prints whole requests, headers and parameters included.
    pub fn text(&self) -> String {
        let logged = self.0.lock();
        let lines: Vec<&Logged> = logged
            .iter()
            .filter(|line| {
                line.level <= tracing::Level::DEBUG || line.target.starts_with("spoolframe")
            })
            .collect();
        format!("{lines:?}")
    }

    /// Every event so far whose message is `message`.
    pub fn saying(&self, message: &str) -> Vec<Logged> {
        self.0
            .lock()
            .iter()
            .filter(|line| line.field("message") == Some(message))
            .cloned()
            .collect()
    }

    /// Every event so far, with a message: lines, not spans.
    pub fn saying_anything(&self) -> Vec<Logged> {
        self.0
            .lock()
            .iter()
            .filter(|line| line.field("message").is_some())
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        self.0.lock().clear();
    }

    /// The first event whose message is `message`, once there: within
    /// 20 s, or the test fails.
    pub async fn once(&self, message: &str) -> Logged {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(line) = self.saying(message).into_iter().next() {
                    return line;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {message:?} within 20 s"))
    }
}

struct Fields<'a>(&'a mut std::collections::BTreeMap<String, String>);

impl tracing::field::Visit for Fields<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = std::collections::BTreeMap::new();
        event.record(&mut Fields(&mut fields));
        self.0.lock().push(Logged {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields,
        });
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut fields = std::collections::BTreeMap::new();
        attrs.record(&mut Fields(&mut fields));
        self.0.lock().push(Logged {
            level: *attrs.metadata().level(),
            target: attrs.metadata().target().to_owned(),
            fields,
        });
    }
}

pub fn hls_capabilities() -> ClientCapabilities {
    use spoolframe_types::{AudioCodec, Container, Delivery, VideoCodec};
    ClientCapabilities {
        video: [VideoCodec::H264].into(),
        audio: [AudioCodec::Aac].into(),
        containers: [Container::Mp4, Container::MpegTs].into(),
        delivery: vec![Delivery::Hls],
        ..ClientCapabilities::default()
    }
}

/// What the stand-in media needs: the formats of the forced-subtitle MKV.
pub fn mkv_capabilities() -> ClientCapabilities {
    use spoolframe_types::{AudioCodec, Container, SubtitleFormat, VideoCodec};
    ClientCapabilities {
        video: [VideoCodec::Hevc].into(),
        audio: [AudioCodec::Eac3].into(),
        containers: [Container::Matroska].into(),
        subtitles: [SubtitleFormat::Srt].into(),
        ..ClientCapabilities::default()
    }
}

/// How a [`TestServer`] runs. Off the LAN by default: only the tests about
/// discovery announce themselves.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub name: String,
    pub port: Option<u16>,
    /// `network.ipv6`: on unless a test is about turning it off.
    pub ipv6: bool,
    pub mdns: bool,
    /// Real ffprobe and ffmpeg, on a file made with [`TestServer::generate_media`],
    /// for converted playback (P2-03). Off: the stand-in ffprobe and its
    /// fixtures.
    pub real_media: bool,
    /// The encode budget (`transcode.max_jobs`, in units): an audio-only
    /// conversion of the generated media weighs [`Units::quarters`]`(1)`.
    pub budget: Units,
    pub max_remux: usize,
    pub max_gpu_jobs: usize,
    /// The most all conversions may write together, in bytes.
    pub scratch_limit: u64,
    pub read_ahead: Duration,
    /// How long an encode may make no progress before it is ended; tests
    /// of a stalled encode shorten it.
    pub stalled_after: Duration,
    /// The encoder jobs run: real ffmpeg, or a stand-in script.
    pub ffmpeg: PathBuf,
    /// With `real_media`, the ffprobe run instead of `ffprobe` (a script
    /// around it, say).
    pub real_ffprobe: Option<PathBuf>,
    /// Read bitmap subtitles as text with real tesseract (P2-07). Off: the
    /// server cannot.
    pub ocr: bool,
    /// `subtitles.ocr`; `Always` if left out, as the tests before its
    /// modes read every picture subtitle as text.
    pub ocr_mode: spoolframe_server::subtitles::OcrMode,
    /// The tesseract that reads them: the real one, or a stand-in script.
    pub tesseract: PathBuf,
    /// How long failed logins and PINs count; tests of many failures
    /// shorten it.
    pub failure_window: Duration,
    /// How long device sign-in codes live (P3-07).
    pub sign_in_lifetime: Duration,
    /// How long a device's playbacks outlive its last connection.
    pub disconnect_grace: Duration,
    /// Where browsers reach the web UI (`admin.public_url`), if anywhere.
    pub public_url: Option<String>,
    /// Serve from a catalog that is not set up yet (P3-10) instead of the
    /// fake one.
    pub not_set_up: bool,
    /// Serve from this catalog (Plex libraries, P3-11) instead of the fake
    /// one.
    pub catalog: Option<Arc<spoolframe_server::catalog::LiveCatalog>>,
    /// The server's clock ([`TestServer::clock`]): one the test made
    /// [`Self::catalog`] with, so both are moved on together. A clock of
    /// its own when `None`.
    pub clock: Option<Clock>,
    /// When and how frame previews are made (P3-13). Never, unless a test
    /// is about them: a playback would start making some.
    pub previews: PreviewSettings,
    /// The ffmpeg previews are made with: real, or a stand-in script.
    pub previews_ffmpeg: PathBuf,
    /// What decoding an uploaded playlist cover may use (PX-53).
    pub cover_limits: spoolframe_media::picture::DecodeLimits,
    /// How long an app passkey's challenge lives (P3-19).
    pub passkey_lifetime: Duration,
    /// What the stand-in ffprobe says the movie is: a file in
    /// spoolframe-media's fixtures.
    pub ffprobe_fixture: &'static str,
    /// Who may hold connections (PX-10); tests of the limits shrink them.
    pub admission: spoolframe_server::admission::Admission,
    /// The sign-in attempts devices that are not signed in share (PX-10).
    pub stranger_attempts: spoolframe_server::auth::Bucket,
    /// Which addresses a signed-in device is told (PX-12): all of them,
    /// unless a test is about the filter.
    pub announce: spoolframe_server::announce::Announce,
    /// The public addresses (`network.wan`, P6-02): none unless a test is
    /// about them.
    pub wan: Option<spoolframe_server::wan::Wan>,
    /// What finds them: stand-ins, which never reach a router or the
    /// Internet.
    pub finders: spoolframe_server::wan::Finders,
    /// `network.relays` (P6-03): none unless a test is about them.
    pub relays: Vec<spoolframe_server::network::Relay>,
    /// `network.pkarr` (P6-05): off unless a test is about it.
    pub pkarr: spoolframe_server::network::Pkarr,
    /// `network.own_relays` (P6-04): none unless a test is about them.
    pub own_relays: Vec<iroh::EndpointId>,
    /// `network.uplink` and `network.lan_prefixes` (PX-46): no budget
    /// unless a test is about it.
    pub uplink: spoolframe_server::uplink::UplinkSettings,
    /// `http_playback` (PX-49): off unless a test is about it.
    pub http_playback: spoolframe_server::http_playback::Settings,
    /// `experimental.index_ahead`: off unless a test is about it.
    pub index_ahead: bool,
    /// The background OCR ([`spoolframe_server::ocr_ahead`]): off unless
    /// a test is about it.
    pub ocr_ahead: bool,
    /// `subtitles.cache_mb`, in bytes: 2048 MiB, as the server's default.
    pub subtitle_cache_bytes: u64,
    /// `subtitles.read_ahead`: on, as the server's default.
    pub subtitles_read_ahead: bool,
    /// `media.warm_next_episode`: on, as the server's default.
    pub warm_next_episode: bool,
    /// The speech a subtitle sync finds in the film's audio (PX-03), from
    /// a stand-in; `None`: real ffmpeg decodes it.
    pub speech: Option<Vec<spoolframe_media::subsync::Span>>,
    /// OpenSubtitles (PX-02), a stand-in on loopback; off by default.
    /// The subtitle sites (PX-02); none unless set.
    pub subtitle_sites: spoolframe_server::subtitle_downloads::Settings,
    /// `optimized.binge_ahead` (PX-37): an episode's playback has the
    /// pool make the next one. On for tests, which are mostly about what
    /// it does; the server's own default is off. The pool runs, and
    /// playback plays from its copies, either way.
    pub binge_ahead: bool,
    /// The download area's limit (PX-38), in bytes.
    pub downloads_max_size: u64,
    /// The optimized pool's limit (PX-37), in bytes.
    pub optimized_max_size: u64,
    /// The copy pool converts with the software encoders real ffmpeg
    /// has, as a server detects them (E-AC-3 among them), not the
    /// baseline's AAC alone.
    pub detect_encoders: bool,
    /// `experimental.smart_crop` (PX-64): off unless a test is about it.
    pub smart_crop: bool,
    /// `experimental.federation` (P8-01).
    pub federation: bool,
    /// The pairs' relays on any host are kept and dialled, for a test
    /// whose own relay is on loopback (M8-07); off, as on a real server.
    pub inner_relays: bool,
    /// `federation.sync_interval_secs` and `federation.cache_max_mb`
    /// (P8-02): an hour and 2 GiB, unless a test is about them.
    pub federation_sync_every: Duration,
    pub federation_cache_max_bytes: u64,
    /// How long a play waits for a paired server SB holds no link to
    /// (FD-118): a test of one that is offline sets it short.
    pub federation_play_dial_wait: Duration,
}

/// Speech found by a stand-in: always `0`.
struct FixedSpeech(Vec<spoolframe_media::subsync::Span>);

#[async_trait::async_trait]
impl spoolframe_server::subtitle_sync::SpeechSource for FixedSpeech {
    async fn speech(
        &self,
        _media: &Path,
        _audio_index: u32,
    ) -> Result<Vec<spoolframe_media::subsync::Span>, spoolframe_media::subsync::SyncError> {
        Ok(self.0.clone())
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            name: "Home Media".into(),
            port: None,
            ipv6: true,
            mdns: false,
            real_media: false,
            budget: Units::jobs(2),
            max_remux: 32,
            max_gpu_jobs: 3,
            scratch_limit: 1 << 30,
            read_ahead: Duration::from_secs(5),
            stalled_after: spoolframe_server::encode::job::STALLED_AFTER,
            ffmpeg: PathBuf::from("ffmpeg"),
            real_ffprobe: None,
            ocr: false,
            ocr_mode: spoolframe_server::subtitles::OcrMode::Always,
            tesseract: PathBuf::from("tesseract"),
            failure_window: spoolframe_server::auth::FAILURE_WINDOW,
            sign_in_lifetime: spoolframe_server::device_sign_in::LIFETIME,
            disconnect_grace: spoolframe_server::playback::DISCONNECT_GRACE,
            public_url: None,
            not_set_up: false,
            catalog: None,
            clock: None,
            previews: PreviewSettings {
                when: When::Never,
                interval: Duration::from_secs(10),
                cache_limit_bytes: 1 << 30,
                memory_limit_bytes: 16 << 20,
                workers: 1,
            },
            previews_ffmpeg: PathBuf::from("ffmpeg"),
            cover_limits: spoolframe_media::picture::DecodeLimits::DEFAULT,
            passkey_lifetime: spoolframe_server::passkeys::CEREMONY_LIFETIME,
            ffprobe_fixture: "mkv-forced-subs.json",
            admission: spoolframe_server::admission::Admission::default(),
            stranger_attempts: spoolframe_server::auth::STRANGER_ATTEMPTS,
            announce: spoolframe_server::announce::Announce::default(),
            wan: None,
            relays: Vec::new(),
            pkarr: spoolframe_server::network::Pkarr::Off,
            own_relays: Vec::new(),
            finders: offline_finders(),
            uplink: Default::default(),
            http_playback: Default::default(),
            smart_crop: false,
            index_ahead: false,
            ocr_ahead: false,
            subtitles_read_ahead: true,
            subtitle_cache_bytes: 2048 << 20,
            warm_next_episode: true,
            speech: None,
            subtitle_sites: Default::default(),
            binge_ahead: true,
            downloads_max_size: 1 << 30,
            optimized_max_size: 1 << 30,
            detect_encoders: false,
            federation: false,
            inner_relays: false,
            federation_sync_every: spoolframe_server::federation::DEFAULT_SYNC_EVERY,
            federation_cache_max_bytes: 2 << 30,
            federation_play_dial_wait: spoolframe_server::federation::PLAY_DIAL_WAIT,
        }
    }
}

/// An IP lookup that asks `url` instead of wtfismyip, once, or again
/// after each of `backoff`.
pub fn lookup_at(url: &str, backoff: &[Duration]) -> spoolframe_server::wan::Lookup {
    spoolframe_server::wan::Lookup {
        client: reqwest::Client::new(),
        wtfismyip: url.parse().unwrap(),
        timeout: Duration::from_secs(5),
        backoff: backoff.to_vec(),
        again: Duration::from_secs(3600),
    }
}

/// A router that answers as a test says: [`FakeRouter::answer`] sets what
/// it says about every port it was asked to map.
#[derive(Debug)]
pub struct FakeRouter {
    answer: tokio::sync::watch::Sender<spoolframe_server::wan::Mapping>,
    asked: parking_lot::Mutex<Vec<u16>>,
}

impl FakeRouter {
    /// One that has not answered yet.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            answer: tokio::sync::watch::Sender::new(spoolframe_server::wan::Mapping::Asking),
            asked: parking_lot::Mutex::default(),
        })
    }

    pub fn answer(&self, mapping: spoolframe_server::wan::Mapping) {
        self.answer.send_replace(mapping);
    }

    /// The local ports it was asked to map.
    pub fn asked(&self) -> Vec<u16> {
        self.asked.lock().clone()
    }
}

impl spoolframe_server::wan::PortMapper for FakeRouter {
    fn map(
        &self,
        local_port: std::num::NonZeroU16,
    ) -> tokio::sync::watch::Receiver<spoolframe_server::wan::Mapping> {
        self.asked.lock().push(local_port.get());
        self.answer.subscribe()
    }
}

/// Finders that find nothing and reach nothing: a lookup at a port
/// nothing listens on (discard), and a router that never answers.
pub fn offline_finders() -> spoolframe_server::wan::Finders {
    spoolframe_server::wan::Finders {
        lookup: lookup_at("http://127.0.0.1:9/text", &[]),
        mapper: FakeRouter::new(),
    }
}

/// A test's state directory: a tmpdir under a random name, so tests
/// running at once (in this run or another) never share one. It goes when
/// the last clone is dropped; a restarted server keeps its clone.
#[derive(Clone)]
pub struct StateDir {
    path: PathBuf,
    _tmp: Arc<spoolframe_test_dir::TestDir>,
}

impl std::ops::Deref for StateDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for StateDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// A new, empty state directory for `test`.
pub async fn fresh_dir(test: &str) -> StateDir {
    let tmp =
        spoolframe_test_dir::TestDir::new(&format!("spoolframe-{}-{test}", test_module())).await;
    StateDir {
        path: tmp.to_path_buf(),
        _tmp: Arc::new(tmp),
    }
}

/// A new state directory named relative to the test's working directory,
/// as `--state-dir .dev-state` names one, so every path the server makes
/// under it is relative too: under cargo's `target/tmp`, reached as
/// `../../target/tmp/…` from the crate, so a path resolved from somewhere
/// else (a link's own directory) misses it. Kept, as [`fresh_dir`]'s are.
pub async fn fresh_relative_dir(test: &str) -> StateDir {
    let anchor = fresh_dir(test).await;
    let name = anchor.path.file_name().unwrap();
    let absolute = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&absolute).unwrap();
    let cwd = std::env::current_dir().unwrap();
    let common = cwd.ancestors().find(|a| absolute.starts_with(a)).unwrap();
    let up: PathBuf = cwd
        .strip_prefix(common)
        .unwrap()
        .components()
        .map(|_| "..")
        .collect();
    StateDir {
        path: up.join(absolute.strip_prefix(common).unwrap()),
        _tmp: anchor._tmp,
    }
}

/// The module of the running test, so two modules may use the same
/// `test` name. libtest names each test's thread by its path,
/// `sessions::two_users`, and a `#[tokio::test]` body runs on that thread.
fn test_module() -> String {
    std::thread::current()
        .name()
        .and_then(|name| name.split_once("::"))
        .map_or_else(|| "it".to_owned(), |(module, _)| module.to_owned())
}

/// How often [`retry_on_port_race`] sets up before it gives up.
pub const PORT_RACE_ATTEMPTS: u32 = 3;

/// Why a setup that binds a port it chose beforehand failed.
#[derive(Debug)]
pub enum SetupFailed {
    /// Something else took the port between choosing it and binding it.
    PortTaken(String),
    Other(String),
}

/// Whether TCP `addr` is held by something else now: binding it is
/// refused as in use.
pub fn tcp_taken(addr: std::net::SocketAddr) -> bool {
    matches!(
        std::net::TcpListener::bind(addr),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse
    )
}

/// Whether UDP `addr` is held by something else now.
pub fn udp_taken(addr: std::net::SocketAddr) -> bool {
    matches!(
        std::net::UdpSocket::bind(addr),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse
    )
}

/// Whether UDP `port` is held by something else now, on IPv4 or IPv6: a
/// server binds it on both, and fails if either is taken.
pub fn udp_port_taken(port: u16) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    udp_taken(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
        || udp_taken(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))
}

/// A port held on IPv6 alone (another server's, say) is taken for a
/// server, which binds IPv6 too: its setup is retried, not failed.
#[test]
fn a_port_held_on_ipv6_alone_is_taken() {
    let Ok(held) = std::net::UdpSocket::bind((std::net::Ipv6Addr::LOCALHOST, 0)) else {
        return; // No IPv6 here: nothing to hold.
    };
    let port = held.local_addr().unwrap().port();
    assert!(udp_port_taken(port));
}

/// A free port on loopback, found by binding port 0 and letting it go:
/// free when found, and possibly taken again before it is bound. Only
/// for a [`retry_on_port_race`] setup.
pub fn free_tcp_addr() -> std::net::SocketAddr {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
}

/// [`free_tcp_addr`]'s port, for UDP.
pub fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Runs `setup` again, up to [`PORT_RACE_ATTEMPTS`] times in all, while
/// it fails on a port taken ([`SetupFailed::PortTaken`]); any other
/// failure is returned at once, and the last one names its attempt.
///
/// A server homed on a relay of its own cannot bind port 0 and be read
/// back: each needs the other's address before it starts (the server
/// its relay's URL in its relay list, the relay the server's address to
/// ask about each endpoint), and neither takes it once running. So one
/// of them is given a port found free beforehand, which something else
/// may bind first when many tests run at once: then the whole setup is
/// made again, on fresh ports and a fresh directory.
pub async fn retry_on_port_race<T, F, Fut>(mut setup: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, SetupFailed>>,
{
    let mut attempt = 1;
    loop {
        match setup().await {
            Ok(done) => return Ok(done),
            Err(SetupFailed::PortTaken(_)) if attempt < PORT_RACE_ATTEMPTS => attempt += 1,
            Err(SetupFailed::PortTaken(e) | SetupFailed::Other(e)) => {
                return Err(format!(
                    "setup attempt {attempt} of {PORT_RACE_ATTEMPTS}: {e}"
                ));
            }
        }
    }
}

/// A server on a fresh directory for `test`, run as `options` say, whose
/// relays are one of its own on loopback over plain HTTP (behind a
/// proxy), as `key`, letting through `access`; and the relay and its URL.
/// Set up again on a port race ([`retry_on_port_race`]). The server may
/// not have taken the relay as its home yet.
pub async fn start_with_own_relay(
    test: &str,
    options: ServerOptions,
    key: &iroh::SecretKey,
    access: spoolframe_server::own_relay::Access,
) -> (TestServer, spoolframe_server::own_relay::OwnRelay, url::Url) {
    use spoolframe_server::own_relay::{self, RelayConfig, Serve};
    retry_on_port_race(|| {
        let options = options.clone();
        async move {
            let http = free_tcp_addr();
            let url = url::Url::parse(&format!("http://{http}")).unwrap();
            let server = TestServer::try_start_with(
                fresh_dir(test).await,
                ServerOptions {
                    relays: vec![spoolframe_server::network::Relay::Custom(url.clone())],
                    own_relays: vec![key.public()],
                    ..options
                },
            )
            .await
            .map_err(|e| SetupFailed::Other(e.to_string()))?;
            let config = RelayConfig {
                server: server.server.addr(),
                access,
                serve: Serve::Proxy,
                http,
                quic: None,
            };
            match own_relay::spawn(&config, key.clone(), &std::env::temp_dir()).await {
                Ok(relay) => Ok((server, relay, url)),
                Err(e) => {
                    server.stop().await;
                    // The relay's error does not say why the bind failed:
                    // the port being held now does.
                    Err(match tcp_taken(http) {
                        true => SetupFailed::PortTaken(e.to_string()),
                        false => SetupFailed::Other(e.to_string()),
                    })
                }
            }
        }
    })
    .await
    .unwrap()
}

/// A running server on loopback, with its database at hand.
pub struct TestServer {
    pub server: Server,
    /// What its handlers serve from: a test of a service calls it here,
    /// with no handler before it. Boxed in an Arc: held inline, the start
    /// future carried a second `Services` across its awaits, and tests
    /// that start a server deep in their body overflowed their stack.
    pub services: Arc<Services>,
    /// Its server id, kept in its state directory.
    pub server_id: spoolframe_protocol::ServerId,
    /// What its store, logins, sign-in codes, playbacks and app passkeys
    /// time expiry by: a test moves it on instead of sleeping (PX-09).
    pub clock: Clock,
    /// What it is called: a live setting (P3-10).
    pub name: ServerName,
    pub store: Store,
    /// Its logins, sessions and pending device sign-ins: what an admin
    /// API beside it shares.
    pub auth: Auth,
    pub catalog: Arc<FakeCatalog>,
    /// The catalog its clients are served from: the live one the test
    /// gave, else [`Self::catalog`].
    pub served: Arc<dyn Catalog>,
    pub media: PathBuf,
    pub dir: StateDir,
    /// Where browsers reach its web UI, if anywhere.
    pub public_url: Option<String>,
    /// Users' Plex links (P3-12). Its plex.tv is an address nothing
    /// answers at: tests save links directly and never reach Plex.
    pub plex_accounts: Arc<spoolframe_server::plex_accounts::PlexAccounts>,
    /// Its metrics (P3-14), read from its parts.
    pub metrics: Arc<spoolframe_server::metrics::Metrics>,
    /// Playback debug (P3-15) over its parts, for an admin API beside it.
    pub debug: Arc<spoolframe_server::playback_debug::PlaybackDebug>,
    /// Its conversions, and the encode budget they take.
    pub jobs: Arc<Jobs>,
    /// Each user's watch state, and playlists: what MCP's tools beside it
    /// read (PX-42).
    pub watch: Arc<Watch>,
    pub playlists: Arc<spoolframe_server::playlists::Playlists>,
    /// Its artwork cache: what an admin API beside it serves pictures
    /// from (PX-53).
    pub artwork: Arc<ArtworkCache>,
    /// The pool of optimized copies (PX-37), in `optimized` in its
    /// directory: playback plays from it, downloads (PX-38) and on-demand
    /// requests make their copies in it.
    pub copies: Arc<spoolframe_server::optimized::Pool>,
    /// Its downloads (PX-38), their area in `optimized/downloads`.
    pub downloads: Arc<spoolframe_server::downloads::Downloads>,
    /// Federation (P8-01), when the test turned it on.
    pub federation: Option<Arc<spoolframe_server::federation::Federation>>,
    /// Its subtitle timings: where a test holds a timing change (Y8-02).
    pub subtitle_timings: Arc<spoolframe_server::subtitle_sync::SubtitleTimings>,
    /// Who may see each source (P9-12): what an admin API beside it
    /// changes.
    pub sharing: Arc<spoolframe_server::sharing::Sharing>,
    /// Picture subtitles read in the background: what a test turns on.
    pub ocr_ahead: Arc<spoolframe_server::ocr_ahead::OcrAhead>,
    /// The next episode's disk woken: what a test reads the counts of.
    pub warm_up: Arc<spoolframe_server::warm_up::WarmUp>,
}

impl TestServer {
    /// Its optimized copies' pool.
    pub fn pool(&self) -> &Arc<spoolframe_server::optimized::Pool> {
        &self.copies
    }

    /// A fresh server whose state lives in a directory named for `test`.
    pub async fn start(test: &str) -> Self {
        Self::start_in(fresh_dir(test).await).await
    }

    /// A server on an existing state directory, as after a restart.
    pub async fn start_in(dir: StateDir) -> Self {
        Self::start_with(dir, ServerOptions::default()).await
    }

    /// A server on `dir` (its key and database), run as `options` say.
    pub async fn start_with(dir: StateDir, options: ServerOptions) -> Self {
        Self::try_start_with(dir, options).await.unwrap()
    }

    /// [`TestServer::start_with`], its endpoint's bind failing as an
    /// error: a fixed `port` something else took
    /// ([`retry_on_port_race`]).
    pub async fn try_start_with(
        dir: StateDir,
        options: ServerOptions,
    ) -> Result<Self, spoolframe_server::network::NetworkError> {
        let key = identity::load_or_create(&dir, &Default::default()).unwrap();
        let server_id = identity::load_or_create_server_id(&dir).unwrap();
        let clock = options.clock.clone().unwrap_or_default();
        let store = Store::open(&dir).await.unwrap().with_clock(clock.clone());
        let media = dir.join("media").join("movie.mkv");
        let fake = Arc::new(FakeCatalog::new(media.clone()));
        let catalog: Arc<dyn Catalog> = match &options.catalog {
            Some(live) => live.clone(),
            None if options.not_set_up => {
                Arc::new(spoolframe_server::catalog::LiveCatalog::default())
            }
            None => fake.clone(),
        };
        let served = catalog.clone();
        let tiers = spoolframe_server::hybrid::Tiers {
            memory: 16 << 20,
            disk: 64 << 20,
        };
        let sandbox = media_sandbox(&dir);
        // Playlist covers (PX-53), decoded by real ffmpeg, confined.
        let covers = Arc::new(
            spoolframe_server::covers::Covers::new(&dir, tool(Path::new("ffmpeg"), &sandbox))
                .with_limits(options.cover_limits),
        );
        let mut artwork = ArtworkCache::open(&dir.join("cache/artwork"), tiers, catalog.clone())
            .await
            .unwrap()
            .with_covers(covers.clone());
        if let Some(live) = &options.catalog {
            artwork = artwork.with_changes(live.changes());
        }
        if options.smart_crop {
            artwork = artwork.with_faces(store.clone()).unwrap();
        }
        let artwork = Arc::new(artwork);
        let ffprobe = if let Some(ffprobe) = &options.real_ffprobe {
            ffprobe.clone()
        } else if options.real_media {
            PathBuf::from("ffprobe")
        } else {
            fake_ffprobe(&dir, options.ffprobe_fixture)
        };
        let ffprobe = tool(&ffprobe, &sandbox);
        let keyframes =
            spoolframe_media::KeyframeStore::open(&dir.join("cache").join("keyframes")).unwrap();
        let prober = Arc::new(
            Prober::new(ffprobe.clone(), Prober::DEFAULT_TIMEOUT).with_keyframe_store(keyframes),
        );
        let jobs = Jobs::new(
            JobLimits {
                budget: options.budget,
                max_remux: options.max_remux,
                max_gpu_jobs: options.max_gpu_jobs,
                scratch_dir: dir.join("cache").join("transcode"),
                scratch_limit_bytes: options.scratch_limit,
                read_ahead: options.read_ahead,
                copy_segment_secs: 2,
                stalled_after: options.stalled_after,
                gpu_filters: false,
                tone_map: spoolframe_media::encoders::ToneMapSetting::Auto,
                video_codecs: spoolframe_server::config::DEFAULT_VIDEO_CODECS.to_vec(),
            },
            tool(&options.ffmpeg, &sandbox),
        )
        .unwrap()
        .with_own_subtitles(dir.join("subtitles"));
        let jobs = Arc::new(jobs);
        let ocr = if options.ocr {
            Ocr::detect(&tool(&options.tesseract, &sandbox)).await
        } else {
            Ocr::disabled()
        };
        let subtitles = Subtitles::new(
            ocr,
            tool(Path::new("ffmpeg"), &sandbox),
            ffprobe,
            decoder(&sandbox),
            &OcrSettings {
                mode: options.ocr_mode,
                threads: 2,
                cache_bytes: options.subtitle_cache_bytes,
                cache_dir: dir.join("cache").join("subtitles"),
            },
        )
        .unwrap();
        let watch = Arc::new(Watch::new(
            store.clone(),
            catalog.clone(),
            prober.clone(),
            WatchRules::default(),
        ));
        let previews = Previews::start(
            &dir.join("cache").join("previews"),
            options.previews.clone(),
            PreviewSources {
                catalog: catalog.clone(),
                prober: prober.clone(),
                transcoding: transcoding(),
                ffmpeg: tool(&options.previews_ffmpeg, &sandbox),
                encoding: jobs.encoding(),
            },
        )
        .await
        .unwrap();
        if let Some(live) = options.catalog.as_ref() {
            previews.watch_catalog(live.changes());
        }
        spoolframe_server::previews::ahead::spawn(&previews, catalog.clone(), None, store.clone());
        let walk = spoolframe_server::ahead::AheadWalk::start(
            catalog.clone(),
            None,
            options.catalog.as_ref().map(|live| live.changes()),
        );
        let index_ahead = spoolframe_server::index_ahead::IndexAhead::start(
            &walk,
            prober.clone(),
            jobs.encoding(),
            options.index_ahead,
        );
        let auth = Auth::with_failure_window(store.clone(), options.failure_window)
            .with_sign_in_lifetime(options.sign_in_lifetime)
            .with_stranger_attempts(options.stranger_attempts);
        let plex_accounts = Arc::new(spoolframe_server::plex_accounts::PlexAccounts::new(
            spoolframe_server::config::secrets::Secrets::new(dir.as_ref()),
            store.clone(),
            spoolframe_server::plex_accounts::PlexSite {
                api: "http://127.0.0.1:9".parse().unwrap(),
                app: "http://127.0.0.1:9".parse().unwrap(),
            },
            None,
        ));
        let metrics = Arc::new(spoolframe_server::metrics::Metrics::default());
        metrics.observe_store(store.clone());
        let playlists = Arc::new(
            spoolframe_server::playlists::Playlists::new(
                store.clone(),
                catalog.clone(),
                watch.clone(),
            )
            .with_covers(covers),
        );
        let subtitle_timings = Arc::new(
            spoolframe_server::subtitle_sync::SubtitleTimings::new(
                store.clone(),
                tool(Path::new("ffmpeg"), &sandbox),
                match &options.speech {
                    Some(spans) => Arc::new(FixedSpeech(spans.clone())),
                    None => Arc::new(spoolframe_server::subtitle_sync::FfmpegSpeech(tool(
                        Path::new("ffmpeg"),
                        &sandbox,
                    ))),
                },
                &spoolframe_server::subtitle_sync::SyncSettings {
                    at_once: 1,
                    dir: dir.join("subtitles"),
                    speech_dir: dir.join("cache").join("subtitle-speech"),
                },
            )
            .unwrap(),
        );
        let subtitle_downloads = Arc::new(
            spoolframe_server::subtitle_downloads::SubtitleDownloads::new(
                store.clone(),
                catalog.clone(),
                prober.clone(),
                subtitle_timings.clone(),
                dir.join("subtitles").join("downloaded"),
                options.subtitle_sites.clone(),
            )
            .unwrap(),
        );
        let copies = Arc::new(
            spoolframe_server::optimized::Pool::start(
                spoolframe_server::optimized::PoolSources {
                    store: store.clone(),
                    jobs: jobs.clone(),
                    transcoding: if options.detect_encoders {
                        detected_transcoding().await
                    } else {
                        transcoding()
                    },
                    prober: prober.clone(),
                    catalog: catalog.clone(),
                    catalog_changes: options.catalog.as_ref().map(|live| live.changes()),
                },
                &spoolframe_server::config::OptimizedSettings {
                    dir: dir.join("optimized"),
                    max_size_bytes: options.optimized_max_size,
                    binge_ahead: options.binge_ahead,
                },
            )
            .await
            .unwrap(),
        );
        let subtitles = Arc::new(subtitles.with_own_dir(dir.join("subtitles")));
        let ocr_ahead = spoolframe_server::ocr_ahead::OcrAhead::start(
            &walk,
            prober.clone(),
            subtitles.clone(),
            jobs.encoding(),
            options.ocr_ahead,
        );
        let subtitles_ahead = Arc::new(spoolframe_server::subtitle_ahead::SubtitlesAhead::new(
            spoolframe_server::subtitle_ahead::Sources {
                catalog: catalog.clone(),
                prober: prober.clone(),
                store: store.clone(),
                subtitles: subtitles.clone(),
            },
            options.subtitles_read_ahead,
        ));
        let warm_up = Arc::new(spoolframe_server::warm_up::WarmUp::new(
            options.warm_next_episode,
        ));
        let downloads = Arc::new(
            spoolframe_server::downloads::Downloads::start(
                spoolframe_server::downloads::DownloadSources {
                    store: store.clone(),
                    pool: copies.clone(),
                    jobs: jobs.clone(),
                    subtitles: subtitles.clone(),
                    timings: subtitle_timings.clone(),
                },
                &spoolframe_server::config::DownloadSettings {
                    dir: dir.join("optimized").join("downloads"),
                    max_size_bytes: options.downloads_max_size,
                },
            )
            .await
            .unwrap(),
        );
        let name = ServerName::new(options.name.clone());
        let federation = options.federation.then(|| {
            Arc::new(
                spoolframe_server::federation::Federation::new(
                    auth.clone(),
                    catalog.clone(),
                    server_id.clone(),
                    name.clone(),
                    spoolframe_server::federation::ReplicaSettings {
                        sync_every: options.federation_sync_every,
                        cache_max_bytes: options.federation_cache_max_bytes,
                        play_dial_wait: options.federation_play_dial_wait,
                        ..spoolframe_server::federation::ReplicaSettings::in_dir(
                            dir.join("cache").join("federation"),
                        )
                    },
                )
                .with_inner_relays(options.inner_relays),
            )
        });
        if let Some(federation) = &federation {
            federation.attach_downloads(downloads.clone());
            federation.attach_subtitle_downloads(subtitle_downloads.clone());
        }
        // What the pairs share is served from the catalog only where the
        // test gave one that can carry it: the fake has no `fed:` ids.
        if let (Some(federation), Some(live)) = (&federation, &options.catalog) {
            live.set_peers(federation.peer_catalog());
        }
        let sharing = spoolframe_server::sharing::Sharing::load(
            auth.store().clone(),
            options.catalog.clone(),
        )
        .await
        .unwrap();
        tokio::spawn(sharing.clone().follow_catalog());
        let services = Services {
            auth: auth.clone(),
            public_url: options.public_url.clone(),
            plex_accounts: Some(plex_accounts.clone()),
            plex_sync: None,
            playlists: playlists.clone(),
            watch: watch.clone(),
            catalog,
            catalog_changes: options.catalog.as_ref().map(|live| live.changes()),
            live: options.catalog.clone(),
            prober,
            artwork: artwork.clone(),
            playbacks: Arc::new(
                Playbacks::new(PLAYBACK_IDLE, PLAYBACK_RECHECK)
                    .with_disconnect_grace(options.disconnect_grace)
                    .with_clock(clock.clone()),
            ),
            transcoding: transcoding(),
            jobs: jobs.clone(),
            subtitles,
            subtitle_timings: subtitle_timings.clone(),
            subtitle_downloads: subtitle_downloads.clone(),
            optimized: Some(copies.clone()),
            binge_ahead: options.binge_ahead,
            downloads: downloads.clone(),
            previews,
            index_ahead,
            ocr_ahead: ocr_ahead.clone(),
            next_up: spoolframe_server::next_up::NextUpHook::new(vec![
                subtitles_ahead.clone(),
                warm_up.clone(),
            ]),
            warm_up: warm_up.clone(),
            subtitles_ahead: subtitles_ahead.clone(),
            app_passkeys: Arc::new(
                spoolframe_server::app_passkeys::AppPasskeys::with_lifetime(
                    server_id.clone(),
                    options.passkey_lifetime,
                )
                .with_clock(clock.clone()),
            ),
            metrics: metrics.clone(),
            connected: Arc::default(),
            wan: options.finders.clone(),
            uplink: Arc::new(spoolframe_server::uplink::Uplink::new(
                options.uplink.clone(),
            )),
            http_playback: options.http_playback.clone(),
            federation: federation.clone(),
            sharing: sharing.clone(),
        };
        let debug = Arc::new(spoolframe_server::playback_debug::PlaybackDebug {
            playbacks: services.playbacks.clone(),
            connected: services.connected.clone(),
            catalog: services.catalog.clone(),
            prober: services.prober.clone(),
            transcoding: services.transcoding.clone(),
            subtitles: services.subtitles.clone(),
            subtitle_timings: services.subtitle_timings.clone(),
            subtitle_downloads: services.subtitle_downloads.clone(),
            previews: services.previews.clone(),
            jobs: Some(jobs.clone()),
        });
        let subtitle_timings = services.subtitle_timings.clone();
        let endpoint = EndpointOptions {
            port: options.port,
            ipv6: options.ipv6,
            relays: options.relays.clone(),
            pkarr: options.pkarr.clone(),
            own_relays: options.own_relays.clone(),
            mdns: options.mdns,
            admission: options.admission,
            announce: options.announce.clone(),
            wan: options.wan.clone(),
            congestion: Default::default(),
        };
        let kept = Arc::new(services.clone());
        let server = Server::start(key, &endpoint, &name, services).await?;
        Ok(Self {
            server,
            services: kept,
            server_id,
            clock,
            name,
            store,
            auth,
            public_url: options.public_url,
            plex_accounts,
            catalog: fake,
            served,
            dir,
            media,
            metrics,
            debug,
            jobs,
            watch,
            playlists,
            artwork,
            copies,
            downloads,
            federation,
            subtitle_timings,
            sharing,
            ocr_ahead,
            warm_up,
        })
    }

    /// Write the movie's file: `size` bytes of a fixed pattern, returned
    /// so reads can be compared.
    pub fn write_media(&self, size: usize) -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let bytes: Vec<u8> = (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        std::fs::write(&self.media, &bytes).unwrap();
        bytes
    }

    /// Write episode `key`'s file; ffprobe describes it as B99 S07E01.
    pub fn write_episode(&self, key: &str) {
        spoolframe_server::test_support::write_episode(&self.media, key);
    }

    /// Make the movie's file with real ffmpeg: `secs` of a 640×360 test
    /// pattern in `video` and a tone in `audio` (encoder names), with a
    /// keyframe every 2 s, in Matroska.
    pub fn generate_media(&self, secs: u32, video: &str, audio: &str) {
        self.generate(secs, video, audio, "0");
    }

    /// As [`TestServer::generate_media`], its sound six channels.
    pub fn generate_surround_media(&self, secs: u32, video: &str, audio: &str) {
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-t", &secs.to_string(), "-pix_fmt", "yuv420p", "-g", "50"])
            .args(["-sc_threshold", "0"])
            .args(["-c:v", video, "-c:a", audio, "-ac", "6"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not make the test media");
    }

    /// As [`TestServer::generate_media`], keyed every 10 s instead of 2 s,
    /// as some encodes are: a seek lands up to 10 s before where it aims.
    pub fn generate_media_keyed_every_ten_seconds(&self, secs: u32, video: &str, audio: &str) {
        self.generate_keyed(secs, video, audio, "0", "250");
    }

    /// As [`TestServer::generate_media`], with the picture starting 0.5 s
    /// after the sound, as in many real files: the keyframes are at about
    /// 0.5 s, 2.5 s and so on, none at 0.
    pub fn generate_media_with_late_video(&self, secs: u32, video: &str, audio: &str) {
        self.generate(secs, video, audio, "0.5");
    }

    /// As [`TestServer::generate_media`], with the sound starting 3 s after
    /// the picture, as a dub muxed late does (Saw, 2004: 6.2 s): the first
    /// audio packet is past the second keyframe.
    pub fn generate_media_with_late_audio(&self, secs: u32, video: &str, audio: &str) {
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25"])
            .args(["-f", "lavfi", "-itsoffset", "3"])
            .args(["-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-t", &secs.to_string(), "-pix_fmt", "yuv420p", "-g", "50"])
            .args(["-sc_threshold", "0"])
            .args(["-c:v", video, "-c:a", audio, "-ac", "2"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not make the test media");
    }

    /// As [`TestServer::generate_media`], then cut with stream copy 40 ms
    /// after its second keyframe, into MP4: the file starts at that
    /// keyframe, at -0.04 s, and the next are at 1.96 s, 3.96 s and so on.
    pub fn generate_media_cut_after_a_keyframe(&self, secs: u32, video: &str, audio: &str) {
        self.generate(secs + 2, video, audio, "0");
        let whole = self.media.with_extension("whole.mkv");
        std::fs::rename(&self.media, &whole).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-ss", "2.04", "-i"])
            .arg(&whole)
            .args(["-c", "copy", "-f", "mp4"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not cut the test media");
        std::fs::remove_file(&whole).unwrap();
    }

    /// `secs` of HEVC (libx265) and AC-3 in Matroska whose parameter sets
    /// are only in the stream, before each keyframe: the track's
    /// `CodecPrivate` is an `hvcC` record with no arrays, as in some 4K
    /// WEB-DLs. ffmpeg never writes one like that (it fills the record from
    /// the stream), so the record it wrote is cut back to its 23-byte
    /// header and the bytes freed are covered by an EBML Void element: no
    /// size of anything around it changes.
    pub fn generate_hevc_with_parameter_sets_in_the_stream_only(&self, secs: u32) {
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-t", &secs.to_string(), "-pix_fmt", "yuv420p", "-g", "50"])
            .args(["-c:v", "libx265"])
            .args(["-x265-params", "log-level=error:repeat-headers=1"])
            .args(["-c:a", "ac3", "-ac", "2"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not make the test media");
        let mut file = std::fs::read(&self.media).unwrap();
        // The video track's CodecPrivate (0x63A2), after its CodecID; its
        // size as an EBML number, then the record: version 1, and its
        // array count at byte 22.
        let codec_id = b"V_MPEGH/ISO/HEVC";
        let track = file
            .windows(codec_id.len())
            .position(|w| w == codec_id)
            .expect("an HEVC track");
        let at = track
            + file[track..]
                .windows(2)
                .position(|w| w == [0x63, 0xA2])
                .expect("a CodecPrivate");
        let first = file[at + 2];
        let width = first.leading_zeros() as usize + 1;
        let size = file[at + 3..at + 2 + width]
            .iter()
            .fold(u64::from(first) & (0xFF >> width), |n, b| {
                n << 8 | u64::from(*b)
            }) as usize;
        let record = at + 2 + width;
        assert_eq!(file[record], 1, "CodecPrivate is not an hvcC record");
        let end = record + size;
        // [ID ID size] + 23 bytes; then the Void: ID 0xEC and an 8-byte size.
        let kept = at + 3 + 23;
        let void = end - kept - 9;
        assert!(end >= kept + 9, "an hvcC record too short to cut");
        let mut cut = vec![0x63, 0xA2, 0x80 | 23];
        cut.extend_from_slice(&file[record..record + 22]);
        cut.push(0);
        cut.push(0xEC);
        cut.push(0x01);
        cut.extend_from_slice(&(void as u64).to_be_bytes()[1..]);
        cut.resize(end - at, 0);
        file.splice(at..end, cut);
        std::fs::write(&self.media, file).unwrap();
    }

    /// Make the movie's file as music: `secs` of white noise, which FLAC
    /// cannot make much smaller, as 24-bit 48 kHz stereo FLAC in Matroska
    /// with no picture (about 2.3 Mbit/s).
    pub fn generate_flac_noise(&self, secs: u32) {
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i"])
            .arg(format!(
                "anoisesrc=color=white:sample_rate=48000:duration={secs}"
            ))
            .args(["-ac", "2", "-c:a", "flac", "-sample_fmt", "s32"])
            .args(["-bits_per_raw_sample", "24"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not make the test music");
    }

    fn generate(&self, secs: u32, video: &str, audio: &str, video_offset: &str) {
        self.generate_keyed(secs, video, audio, video_offset, "50");
    }

    /// A keyframe every `gop` frames (25 a second), and only there.
    fn generate_keyed(&self, secs: u32, video: &str, audio: &str, video_offset: &str, gop: &str) {
        std::fs::create_dir_all(self.media.parent().unwrap()).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-itsoffset", video_offset])
            .args(["-i", "testsrc2=size=640x360:rate=25"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
            .args(["-t", &secs.to_string(), "-pix_fmt", "yuv420p", "-g", gop])
            // Nothing in between, a scene change included.
            .args(["-sc_threshold", "0"])
            .args(["-c:v", video, "-c:a", audio, "-ac", "2"])
            .arg(&self.media)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not make the test media");
    }

    /// Give the movie made with [`TestServer::generate_media`] an English
    /// PGS subtitle track (stream 2) showing each `(text, start_ms,
    /// end_ms)`: the text drawn with ffmpeg's drawtext, as a Blu-ray
    /// subtitle would show it.
    pub fn add_pgs(&self, cues: &[(&str, u64, u64)]) {
        let sup = self.dir.join("subs.sup");
        std::fs::write(&sup, Self::pgs(cues)).unwrap();
        let with = self.media.with_extension("pgs.mkv");
        // `-copyts`: without it ffmpeg moves the track back by its first
        // cue's time.
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&self.media)
            .arg("-i")
            .arg(&sup)
            .args(["-map", "0", "-map", "1", "-c", "copy", "-copyts"])
            .args(["-metadata:s:s:0", "language=eng"])
            .arg(&with)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not add the PGS track");
        std::fs::rename(&with, &self.media).unwrap();
    }

    /// Give the movie made with [`TestServer::generate_media`] a second
    /// audio track, a higher tone in `codec`, in `language`.
    pub fn add_audio_track(&self, codec: &str, language: &str) {
        let with = self.media.with_extension("audio.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&self.media)
            .args(["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"])
            .args(["-map", "0", "-map", "1:a", "-shortest"])
            .args(["-c", "copy", "-c:a:1", codec, "-ac:a:1", "2"])
            .arg("-metadata:s:a:1")
            .arg(format!("language={language}"))
            .arg(&with)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not add the audio track");
        std::fs::rename(&with, &self.media).unwrap();
    }

    /// Give the movie made with [`TestServer::generate_media`] an English
    /// track (stream 2) of what [`TestServer::add_pgs`] shows, encoded by
    /// ffmpeg's `codec`: `dvdsub` (VobSub) or `dvbsub`. `-fix_sub_duration`
    /// gives each cue the length PGS says with a packet of its own.
    pub fn add_bitmap_track(&self, codec: &str, cues: &[(&str, u64, u64)]) {
        let sup = self.dir.join("bitmap.sup");
        std::fs::write(&sup, Self::pgs(cues)).unwrap();
        let with = self.media.with_extension("bitmap.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&self.media)
            .args(["-copyts", "-fix_sub_duration", "-i"])
            .arg(&sup)
            .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s", codec])
            .args(["-metadata:s:s:0", "language=eng"])
            .arg(&with)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not add the {codec} track");
        std::fs::rename(&with, &self.media).unwrap();
    }

    /// Write the same PGS subtitle as [`TestServer::add_pgs`] makes, as an
    /// English `.sup` file next to the movie.
    pub fn write_pgs_sidecar(&self, cues: &[(&str, u64, u64)]) {
        std::fs::write(self.media.with_extension("en.sup"), Self::pgs(cues)).unwrap();
    }

    /// Write a VobSub subtitle showing each `(text, start_ms, end_ms)` as
    /// [`TestServer::add_pgs`] shows it, as English `.idx` and `.sub`
    /// files next to the movie. ffmpeg has no VobSub muxer: it encodes
    /// the pictures into an MPEG program stream, which is what a `.sub`
    /// is, and the `.idx` (the palette, and where each cue is in the
    /// `.sub`) is written here.
    ///
    /// Give it two cues or more. ffmpeg 9.0 can wait for ever when it lays
    /// a picture subtitle file with a single packet over the video: the
    /// file's end reaches the filters before they are set up, and is lost.
    pub fn write_vobsub_sidecar(&self, cues: &[(&str, u64, u64)]) {
        // ffmpeg's own default, said here so the `.idx` can repeat it.
        const PALETTE: [&str; 16] = [
            "000000", "0000ff", "00ff00", "ff0000", "ffff00", "ff00ff", "00ffff", "ffffff",
            "808000", "8080ff", "800080", "80ff80", "008080", "ff8080", "555555", "aaaaaa",
        ];
        /// An MPEG program stream pack. A cue this small is one pack.
        const PACK: usize = 2048;
        let sup = self.dir.join("vobsub.sup");
        std::fs::write(&sup, Self::pgs(cues)).unwrap();
        let sub = self.media.with_extension("en.sub");
        // `-fix_sub_duration`: a PGS cue ends with a packet of its own,
        // a VobSub one carries its length.
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-copyts", "-fix_sub_duration", "-i"])
            .arg(&sup)
            .args(["-c:s", "dvdsub", "-palette", &PALETTE.join(",")])
            .args(["-f", "vob"])
            .arg(&sub)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not write the VobSub file");
        assert_eq!(
            std::fs::metadata(&sub).unwrap().len() as usize,
            cues.len() * PACK,
            "one pack per cue"
        );
        let mut idx = format!(
            "# VobSub index file, v7 (do not modify this line!)\n\
             size: 1920x1080\n\
             palette: {}\n\
             langidx: 0\n\
             id: en, index: 0\n",
            PALETTE.join(", ")
        );
        for (i, &(_, start_ms, _)) in cues.iter().enumerate() {
            idx.push_str(&format!(
                "timestamp: {:02}:{:02}:{:02}:{:03}, filepos: {:09x}\n",
                start_ms / 3_600_000,
                start_ms / 60_000 % 60,
                start_ms / 1000 % 60,
                start_ms % 1000,
                i * PACK
            ));
        }
        std::fs::write(self.media.with_extension("en.idx"), idx).unwrap();
    }

    /// A PGS (`.sup`) stream showing each `(text, start_ms, end_ms)`.
    fn pgs(cues: &[(&str, u64, u64)]) -> Vec<u8> {
        use spoolframe_media::pgs::fixture;
        const WIDTH: u16 = 640;
        const HEIGHT: u16 = 64;
        let font =
            std::env::var("SPOOLFRAME_TEST_FONT").expect("the dev shell sets SPOOLFRAME_TEST_FONT");
        let shown: Vec<fixture::Cue> = cues
            .iter()
            .map(|&(text, start_ms, end_ms)| {
                let out = std::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-f", "lavfi", "-i"])
                    .arg(format!("color=black:s={WIDTH}x{HEIGHT}:d=1"))
                    .arg("-vf")
                    .arg(format!(
                        "drawtext=fontfile={font}:text='{text}':fontcolor=white:fontsize=40:x=12:y=10"
                    ))
                    .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
                    .output()
                    .expect("ffmpeg runs");
                assert!(out.status.success(), "ffmpeg could not draw {text:?}");
                fixture::Cue {
                    start_ms,
                    end_ms,
                    x: 640,
                    y: 960,
                    width: WIDTH,
                    height: HEIGHT,
                    mask: out.stdout.into_iter().map(|p| u8::from(p > 128)).collect(),
                }
            })
            .collect();
        fixture::sup(&shown, 65_000)
    }

    /// Give the movie made with [`TestServer::generate_media`] a text
    /// subtitle track (the next stream) of `codec` (`ass`, `mov_text`, …),
    /// English, with the cues of SubRip `srt`.
    pub fn add_text_track(&self, srt: &str, codec: &str) {
        let source = self.dir.join("subs.srt");
        std::fs::write(&source, srt).unwrap();
        let with = self.media.with_extension("text.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&self.media)
            .arg("-i")
            .arg(&source)
            .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s", codec])
            .args(["-metadata:s:s:0", "language=eng"])
            .arg(&with)
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not add the {codec} track");
        std::fs::rename(&with, &self.media).unwrap();
    }

    /// Write an English ASS subtitle file next to the movie, with the cues
    /// of SubRip `srt`.
    pub fn write_ass_sidecar(&self, srt: &str) {
        let source = self.dir.join("sidecar.srt");
        std::fs::write(&source, srt).unwrap();
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&source)
            .arg(self.media.with_extension("en.ass"))
            .status()
            .expect("ffmpeg runs");
        assert!(status.success(), "ffmpeg could not write the ASS file");
    }

    /// Where a converted playback's job writes, for epoch `epoch`.
    pub fn job_dir(&self, handle: &PlaybackHandle, epoch: u32) -> PathBuf {
        self.dir
            .join("cache")
            .join("transcode")
            .join(spoolframe_server::encode::job::JOBS_DIR)
            .join(handle.as_str())
            .join(epoch.to_string())
    }

    /// Write a subtitle file next to the movie; returns its bytes.
    pub fn write_sidecar(&self) -> Vec<u8> {
        let bytes = b"1\n00:00:01,000 --> 00:00:03,000\nHello there.\n".to_vec();
        std::fs::write(self.media.with_extension("en.srt"), &bytes).unwrap();
        bytes
    }

    pub async fn add_user(&self, username: &str, password: &str, display_name: Option<&str>) {
        let phc = hash_password(password).await.unwrap();
        self.store
            .add_user(
                username,
                display_name,
                &phc,
                spoolframe_types::Role::Consumer,
            )
            .await
            .unwrap();
    }

    /// A new client endpoint (its own `EndpointId`) connected to the
    /// server.
    pub async fn client(&self) -> TestClient {
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let conn = endpoint
            .connect(self.server.addr(), CLIENT_ALPN)
            .await
            .unwrap();
        TestClient {
            endpoint,
            conn,
            instance: Arc::default(),
            controls: Arc::default(),
        }
    }

    /// A new connection from `endpoint`'s device, as after the server let
    /// it go. It has not said Hello.
    pub async fn client_from(&self, endpoint: &Endpoint) -> TestClient {
        let conn = endpoint
            .connect(self.server.addr(), CLIENT_ALPN)
            .await
            .unwrap();
        TestClient {
            endpoint: endpoint.clone(),
            conn,
            instance: Arc::default(),
            controls: Arc::default(),
        }
    }

    /// A client whose only way to the server is loopback: its one socket is
    /// bound to `127.0.0.1` and it dials the server's IPv4 port there, so
    /// the server sees it at `127.0.0.1` whatever other paths this host has.
    pub async fn loopback_client(&self) -> TestClient {
        self.loopback_client_at(std::net::Ipv4Addr::LOCALHOST.into())
            .await
    }

    /// [`Self::loopback_client`] at `loopback`, `::1` for IPv6: it dials
    /// the server's port of that family.
    pub async fn loopback_client_at(&self, loopback: std::net::IpAddr) -> TestClient {
        self.loopback_device(iroh::SecretKey::generate(), loopback)
            .await
    }

    /// [`Self::loopback_client_at`] on another socket of the device whose
    /// key is `key`.
    pub async fn loopback_device(
        &self,
        key: iroh::SecretKey,
        loopback: std::net::IpAddr,
    ) -> TestClient {
        let server = self.server.addr();
        let port = server
            .ip_addrs()
            .find(|addr| addr.is_ipv4() == loopback.is_ipv4())
            .expect("the server has an address of that family")
            .port();
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr(std::net::SocketAddr::from((loopback, 0)))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let loopback = iroh::EndpointAddr::new(server.id)
            .with_ip_addr(std::net::SocketAddr::from((loopback, port)));
        let conn = endpoint.connect(loopback, CLIENT_ALPN).await.unwrap();
        TestClient {
            endpoint,
            conn,
            instance: Arc::default(),
            controls: Arc::default(),
        }
    }

    /// Stop the server, and fail the test if any catalog read named no
    /// scope while it ran (P9-12): such a read panics, but in a task
    /// nobody joins that panic is only logged. The count is the
    /// process's, so this holds under nextest, a process per test.
    pub async fn stop(self) {
        self.server.shutdown().await;
        assert_eq!(
            spoolframe_server::catalog::scope::unscoped_reads(),
            0,
            "a catalog read named no scope, or a spawn carried none: see the \
             panic logged above"
        );
    }

    /// Stop and start again on the same directory (key, database), as a
    /// restarted server is: the same key, on any free UDP port. The old
    /// port is not asked for again: under the load of the workspace tests
    /// another endpoint may have taken it, and the bind fails. A client
    /// dials the restarted server at its new `server.addr()`; an SDK client
    /// is given it with `Client::add_address`.
    pub async fn restart(self) -> Self {
        let dir = self.dir.clone();
        self.stop().await;
        Self::start_with(dir, ServerOptions::default()).await
    }
}

#[derive(Clone)]
pub struct TestClient {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub instance: Arc<parking_lot::Mutex<Option<spoolframe_protocol::rpc::ServerInstance>>>,
    pub controls: Arc<tokio::sync::Mutex<()>>,
}

impl TestClient {
    /// A new connection from the same endpoint (the same device), as after
    /// a restart of the app. It says Hello again.
    pub async fn reconnect(&self, server: &TestServer) -> TestClient {
        self.reconnect_with(server, None).await
    }

    /// As [`TestClient::reconnect`], saying what the device plays.
    pub async fn reconnect_with(
        &self,
        server: &TestServer,
        capabilities: Option<ClientCapabilities>,
    ) -> TestClient {
        let conn = self
            .endpoint
            .connect(server.server.addr(), CLIENT_ALPN)
            .await
            .unwrap();
        let client = TestClient {
            endpoint: self.endpoint.clone(),
            conn,
            instance: Arc::default(),
            controls: Arc::default(),
        };
        assert!(matches!(
            client.hello_with(None, capabilities).await,
            Response::Ok(Reply::ServerInfo(_))
        ));
        client
    }

    pub fn operation(&self) -> spoolframe_protocol::rpc::Operation {
        let instance = self.instance.lock().clone();
        spoolframe_protocol::rpc::Operation {
            id: spoolframe_protocol::OperationId::from(uuid::Uuid::now_v7().to_string()),
            instance: instance.map_or_else(|| "".into(), |i| i.id),
            expires_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 60_000,
        }
    }

    pub async fn wire<T: Serialize>(&self, request: &T) -> spoolframe_protocol::rpc::RpcResponse {
        let (mut send, mut recv) = self.conn.open_bi().await.unwrap();
        send.write_u8(bi::RPC).await.unwrap();
        write_frame(&mut send, request).await.unwrap();
        send.finish().unwrap();
        let response: spoolframe_protocol::rpc::RpcResponse =
            spoolframe_protocol::codec::read_reply(&mut recv)
                .await
                .unwrap();
        *self.instance.lock() = Some(response.server.clone());
        response
    }

    /// Wrap arbitrary envelopes too, to test malformed and unknown requests.
    pub async fn send<T: Serialize>(&self, envelope: &T) -> Response {
        #[derive(Serialize)]
        struct Wire<'a, T> {
            envelope: &'a T,
            operation: spoolframe_protocol::rpc::Operation,
            expected_revision: Option<u64>,
        }
        self.wire(&Wire {
            envelope,
            operation: self.operation(),
            expected_revision: None,
        })
        .await
        .reply
        .response
    }

    pub async fn revision(
        &self,
        session: &SessionId,
        handle: &PlaybackHandle,
    ) -> Result<u64, spoolframe_protocol::Error> {
        match self
            .send(&RequestEnvelope {
                session: Some(session.clone()),
                request: Request::PlaybackRevision {
                    handle: handle.clone(),
                },
            })
            .await
        {
            Response::Ok(Reply::PlaybackRevision { revision }) => Ok(revision),
            Response::Err(error) => Err(error),
            other => panic!("unexpected revision: {other:?}"),
        }
    }

    pub async fn call(&self, session: Option<&SessionId>, request: Request) -> Response {
        use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
        let control = match &request {
            Request::ChangeSubtitle { handle, .. }
            | Request::ChangeAudio { handle, .. }
            | Request::ChangeQuality { handle, .. }
            | Request::SeekPlayback { handle, .. }
            | Request::StopPlayback { handle } => Some(handle),
            _ => None,
        };
        let _control = if control.is_some() {
            Some(self.controls.lock().await)
        } else {
            None
        };
        let expected_revision = match (session, control) {
            (Some(session), Some(handle)) => match self.revision(session, handle).await {
                Ok(revision) => Some(revision),
                Err(error) => return Response::Err(error),
            },
            _ => None,
        };
        let subtitle = match (&request, session) {
            (
                Request::ReadSubtitle {
                    handle,
                    offset,
                    version,
                },
                Some(session),
            ) => {
                let revision = match self.revision(session, handle).await {
                    Ok(v) => v,
                    Err(e) => return Response::Err(e),
                };
                Some(ResourceRequest::Subtitle {
                    session: session.clone(),
                    handle: handle.clone(),
                    revision,
                    offset: *offset,
                    version: *version,
                })
            }
            (Request::ReadSubtitleSegment { handle, n: segment }, Some(session)) => {
                let revision = match self.revision(session, handle).await {
                    Ok(v) => v,
                    Err(e) => return Response::Err(e),
                };
                Some(ResourceRequest::SubtitleSegment {
                    session: session.clone(),
                    handle: handle.clone(),
                    revision,
                    segment: *segment,
                })
            }
            _ => None,
        };
        if let Some(subtitle) = subtitle {
            let (response, data) = self.resource(&subtitle).await;
            return match response {
                ResourceResponse::Error { error } => Response::Err(error),
                ResourceResponse::Ready {
                    metadata:
                        ResourceMetadata::Subtitle {
                            format,
                            total,
                            version,
                            ..
                        },
                    ..
                } => Response::Ok(match request {
                    Request::ReadSubtitle { .. } => Reply::SubtitleChunk {
                        format,
                        total,
                        version,
                        bytes: data,
                    },
                    _ => Reply::Subtitle {
                        format,
                        bytes: data,
                    },
                }),
                other => panic!("unexpected subtitle: {other:?}"),
            };
        }
        self.wire(&spoolframe_protocol::rpc::RpcRequest {
            envelope: RequestEnvelope {
                session: session.cloned(),
                request,
            },
            operation: Some(self.operation()),
            expected_revision,
            trace: None,
        })
        .await
        .reply
        .response
    }

    /// `request` sent, and its reply no longer waited for once `then` is
    /// done: the stream is stopped, as an app's is when it drops the call.
    pub async fn stop_waiting(
        &self,
        session: Option<&SessionId>,
        request: Request,
        then: impl std::future::Future<Output = ()>,
    ) {
        let (mut send, mut recv) = self.conn.open_bi().await.unwrap();
        send.write_u8(bi::RPC).await.unwrap();
        write_frame(
            &mut send,
            &spoolframe_protocol::rpc::RpcRequest {
                envelope: RequestEnvelope {
                    session: session.cloned(),
                    request,
                },
                operation: Some(self.operation()),
                expected_revision: None,
                trace: None,
            },
        )
        .await
        .unwrap();
        send.finish().unwrap();
        then.await;
        let _ = recv.stop(0u32.into());
    }

    pub async fn resource(
        &self,
        request: &spoolframe_protocol::resource::ResourceRequest,
    ) -> (spoolframe_protocol::resource::ResourceResponse, Vec<u8>) {
        let (mut send, mut recv) = self.conn.open_bi().await.unwrap();
        send.write_u8(bi::RESOURCE).await.unwrap();
        write_frame(&mut send, request).await.unwrap();
        send.finish().unwrap();
        let response = read_frame(&mut recv).await.unwrap();
        let bytes = recv.read_to_end(64 << 20).await.unwrap();
        (response, bytes)
    }

    /// `Hello`, as a device named `device_name`.
    pub async fn hello_as(&self, device_name: Option<&str>) -> Response {
        self.hello_with(device_name, None).await
    }

    /// `Hello` with everything a client can say, from a Linux app.
    pub async fn hello_with(
        &self,
        device_name: Option<&str>,
        capabilities: Option<ClientCapabilities>,
    ) -> Response {
        self.hello_from(spoolframe_types::Platform::Linux, device_name, capabilities)
            .await
    }

    /// `Hello` from a Linux app that can play `capabilities`, naming the
    /// experimental features `experimental` (PX-49): the server's info.
    pub async fn hello_naming(
        &self,
        capabilities: ClientCapabilities,
        experimental: &[&str],
    ) -> ServerInfo {
        self.hello_speaking(capabilities, experimental, None).await
    }

    /// [`TestClient::hello_naming`], from a device in `language`.
    pub async fn hello_speaking(
        &self,
        capabilities: ClientCapabilities,
        experimental: &[&str],
        language: Option<&str>,
    ) -> ServerInfo {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            client_version: "0".into(),
            platform: spoolframe_types::Platform::Linux,
            device_name: None,
            capabilities: Some(capabilities),
            experimental: experimental.iter().map(|n| n.to_string()).collect(),
            features: spoolframe_protocol::Features::empty(),
            language: language.map(str::to_owned),
        };
        match self.call(None, Request::Hello(hello)).await {
            Response::Ok(Reply::ServerInfo(info)) => info,
            other => panic!("no ServerInfo: {other:?}"),
        }
    }

    /// `Hello` from a Linux app that plays `capabilities` and names the
    /// regular features `features`: the server's info.
    pub async fn hello_able(
        &self,
        capabilities: ClientCapabilities,
        features: spoolframe_protocol::Features,
    ) -> ServerInfo {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            client_version: "0".into(),
            platform: spoolframe_types::Platform::Linux,
            device_name: None,
            capabilities: Some(capabilities),
            experimental: Vec::new(),
            features,
            language: None,
        };
        match self.call(None, Request::Hello(hello)).await {
            Response::Ok(Reply::ServerInfo(info)) => info,
            other => panic!("no ServerInfo: {other:?}"),
        }
    }

    /// `Hello` from a Linux app that names no experimental feature: the
    /// server's info.
    pub async fn hello_info(&self) -> ServerInfo {
        self.hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Features::empty(),
        )
        .await
    }

    /// `Hello` from an app on `platform` that names the regular features
    /// `features`: the server's info.
    pub async fn hello_with_features(
        &self,
        platform: spoolframe_types::Platform,
        features: spoolframe_protocol::Features,
    ) -> ServerInfo {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            client_version: "0".into(),
            platform,
            device_name: None,
            capabilities: None,
            experimental: Vec::new(),
            features,
            language: None,
        };
        match self.call(None, Request::Hello(hello)).await {
            Response::Ok(Reply::ServerInfo(info)) => info,
            other => panic!("no ServerInfo: {other:?}"),
        }
    }

    /// The server id the server names in `ServerInfo` (PX-14): what an app
    /// makes its passkeys' relying party of, once pinned.
    pub async fn server_id(&self) -> spoolframe_protocol::ServerId {
        match self.hello_as(None).await {
            Response::Ok(Reply::ServerInfo(info)) => info.server_id,
            other => panic!("no ServerInfo: {other:?}"),
        }
    }

    /// `Hello` from an app on `platform`.
    pub async fn hello_from(
        &self,
        platform: spoolframe_types::Platform,
        device_name: Option<&str>,
        capabilities: Option<ClientCapabilities>,
    ) -> Response {
        self.call(
            None,
            Request::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: "test".into(),
                client_version: "0".into(),
                platform,
                device_name: device_name.map(str::to_owned),
                capabilities,
                experimental: Vec::new(),
                features: spoolframe_protocol::Features::empty(),
                language: None,
            }),
        )
        .await
    }

    /// `Hello` from a Linux app on a 0.22 SDK or later, which stops when
    /// its connection is replaced by its device's newer one, rather than
    /// dial again: it names `spoolframe:save-position`.
    pub async fn hello_stopping_when_replaced(&self) {
        self.hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Features::only(
                spoolframe_protocol::features::Feature::SavePosition,
            ),
        )
        .await;
    }

    pub async fn hello(&self) {
        assert!(matches!(
            self.hello_as(None).await,
            Response::Ok(Reply::ServerInfo(_))
        ));
    }

    /// Log in and return the session.
    pub async fn login(&self, username: &str, password: &str) -> SessionId {
        let request = Request::LoginPassword(LoginPassword {
            username: username.into(),
            password: password.into(),
            remember: false,
        });
        match self.call(None, request).await {
            Response::Ok(Reply::LoggedIn { session, .. }) => session,
            other => panic!("login as {username} failed: {other:?}"),
        }
    }

    /// One image over the artwork stream: the response frame and the
    /// bytes after it.
    pub async fn artwork(
        &self,
        session: &SessionId,
        id: ArtworkId,
        size: ArtworkSize,
    ) -> (ArtworkResponse, Vec<u8>) {
        use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
        let (response, bytes) = self
            .resource(&ResourceRequest::Artwork {
                request: ArtworkRequest {
                    session: session.clone(),
                    id,
                    size,
                },
                max_bytes: 64 << 20,
            })
            .await;
        let response = match response {
            ResourceResponse::Ready {
                length,
                metadata:
                    ResourceMetadata::Artwork {
                        content_type,
                        etag,
                        faces,
                    },
            } => ArtworkResponse::Ok(spoolframe_protocol::ArtworkReply {
                length,
                content_type,
                etag,
                faces,
            }),
            ResourceResponse::Error { error } => ArtworkResponse::Err(error),
            other => panic!("unexpected artwork: {other:?}"),
        };
        (response, bytes)
    }

    /// A read of a converted playback's output in `epoch` (P2-04).
    pub async fn read_at(
        &self,
        session: &SessionId,
        handle: &PlaybackHandle,
        epoch: u32,
        offset: u64,
        length: u64,
    ) -> (MediaReadResponse, Vec<u8>) {
        self.media(MediaRead {
            session: session.clone(),
            handle: handle.clone(),
            offset,
            length,
            epoch,
            segment: None,
            variant: 0,
        })
        .await
    }

    /// One MEDIA stream: `read` out, the response frame and the bytes back.
    pub async fn media(&self, read: MediaRead) -> (MediaReadResponse, Vec<u8>) {
        self.media_in(read, None).await
    }

    /// [`Self::media`], the read part of the app's trace `trace` (a W3C
    /// traceparent, sent as it is).
    pub async fn media_in(
        &self,
        read: MediaRead,
        trace: Option<&str>,
    ) -> (MediaReadResponse, Vec<u8>) {
        use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
        let revision = match self.revision(&read.session, &read.handle).await {
            Ok(revision) => revision,
            Err(error) => return (MediaReadResponse::Err(error), Vec::new()),
        };
        let (response, bytes) = self
            .resource(&ResourceRequest::media(
                read,
                revision,
                trace.map(str::to_owned),
            ))
            .await;
        let response = match response {
            ResourceResponse::Ready {
                length,
                metadata:
                    ResourceMetadata::Media {
                        size,
                        complete,
                        epoch,
                        ..
                    },
            } => MediaReadResponse::Ok(spoolframe_protocol::MediaReadReply {
                sent: length,
                size,
                complete,
                epoch,
            }),
            ResourceResponse::Error { error } => MediaReadResponse::Err(error),
            other => panic!("unexpected media: {other:?}"),
        };
        (response, bytes)
    }

    /// One range read on a MEDIA stream: the response frame and the bytes
    /// after it.
    pub async fn read(
        &self,
        session: &SessionId,
        handle: &PlaybackHandle,
        offset: u64,
        length: u64,
    ) -> (MediaReadResponse, Vec<u8>) {
        self.read_at(session, handle, 0, offset, length).await
    }

    pub async fn close(self) {
        self.conn.close(0u32.into(), b"done");
        self.endpoint.close().await;
    }
}

/// The warnings the servers in this test binary log, kept so a test can
/// check that something was said. All tests share them: look for a line
/// by what only that test's server would say.
pub mod logs {
    use parking_lot::Mutex;
    use std::io::Write;
    use std::sync::OnceLock;

    static LINES: OnceLock<&'static Mutex<Vec<u8>>> = OnceLock::new();

    struct Kept(&'static Mutex<Vec<u8>>);

    impl Write for Kept {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Keep warnings from now on. Call before what should log.
    pub fn keep() {
        LINES.get_or_init(|| {
            let lines: &'static Mutex<Vec<u8>> = Box::leak(Box::default());
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(move || Kept(lines))
                .init();
            lines
        });
    }

    /// Whether a kept line has every one of `parts`.
    pub fn has(parts: &[&str]) -> bool {
        let lines = LINES.get().expect("logs::keep() first").lock();
        String::from_utf8_lossy(&lines)
            .lines()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    }
}

/// Whether this process is the one inside the namespace.
const INSIDE_NETNS: &str = "SPOOLFRAME_TEST_PRIVATE_LAN";

/// Run `test` of `module` again in a new user and network namespace
/// (`unshare -rn`) with loopback up (127.0.0.1 and ::1, whatever the
/// host or container has) and taking multicast, and assert that it passed there.
/// Returns `true` in the copy inside, which then runs the test's body;
/// `false` in the outer one, which has nothing left to do.
/// `library` on `server` shared with `user` alone (P9-12): hidden from
/// everyone else.
pub async fn shared_only_with(
    server: &TestServer,
    library: &spoolframe_types::LibraryId,
    user: &str,
) {
    let user = server.store.user_by_name(user).await.unwrap().unwrap().id;
    let only: std::collections::BTreeSet<String> = [format!("local:{user}")].into_iter().collect();
    server
        .sharing
        .set(library, false, &only, "root")
        .await
        .unwrap();
}

pub fn private_netns(module: &str, test: &str) -> bool {
    in_netns(module, test, "true", false)
}

/// [`private_netns`], loopback shaped by `setup` (a shell command run in
/// the namespace before the test, such as a `tc qdisc` of netem): a real
/// QUIC connection over a link of a given rate and round trip. What the
/// copy inside printed is printed here too: these tests measure. Where
/// the kernel has no such qdisc (no `sch_netem`), the test says so and
/// is skipped: `true` never comes back, and the outer copy passes.
pub fn private_netns_with(module: &str, test: &str, setup: &str) -> bool {
    in_netns(module, test, setup, true)
}

fn in_netns(module: &str, test: &str, setup: &str, measures: bool) -> bool {
    if std::env::var_os(INSIDE_NETNS).is_some() {
        return true;
    }
    let exe = std::env::current_exe().unwrap();
    // libtest's name for it: the module's path in the binary (`module`,
    // the caller's `module_path!()`), then `test`.
    let (_, module) = module.split_once("::").unwrap();
    let test = format!("{module}::{test}");
    let output = std::process::Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "sh", "-ec"])
        .arg(format!(
            "ip link set lo up; ip link set lo multicast on; \
             ip route add 224.0.0.0/4 dev lo; {setup}; \
             exec \"$0\" --exact \"$1\" --include-ignored --nocapture",
        ))
        .arg(&exe)
        .arg(&test)
        .env(INSIDE_NETNS, "1")
        .output()
        .expect("unshare (util-linux) runs");
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() && log.contains("qdisc kind is unknown") {
        eprintln!("skipped: {test} needs a qdisc this kernel lacks (`{setup}`):\n{log}");
        return false;
    }
    assert!(output.status.success(), "{test} in a private LAN:\n{log}");
    assert!(log.contains("1 passed"), "{test} did not run:\n{log}");
    if measures {
        eprint!("{log}");
    }
    false
}

/// Setting up again on a port race ([`retry_on_port_race`]).
mod port_race {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A setup that finds its port taken `taken` times, then binds.
    async fn taken_then_bound(tries: &AtomicU32, taken: u32) -> Result<u32, SetupFailed> {
        let attempt = tries.fetch_add(1, Ordering::SeqCst) + 1;
        let held = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = held.local_addr().unwrap();
        if attempt <= taken {
            assert!(tcp_taken(addr));
            return Err(SetupFailed::PortTaken(format!("{addr} in use")));
        }
        drop(held);
        assert!(!tcp_taken(addr));
        Ok(attempt)
    }

    #[tokio::test]
    async fn a_taken_port_is_set_up_again() {
        let tries = AtomicU32::new(0);
        let done = retry_on_port_race(|| taken_then_bound(&tries, 2)).await;
        assert_eq!(done, Ok(3));
    }

    #[tokio::test]
    async fn a_port_taken_every_time_gives_up_after_three_naming_the_last() {
        let tries = AtomicU32::new(0);
        let failed = retry_on_port_race(|| taken_then_bound(&tries, 5))
            .await
            .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 3);
        assert!(failed.starts_with("setup attempt 3 of 3: "), "{failed}");
    }

    #[tokio::test]
    async fn any_other_failure_is_returned_at_once() {
        let tries = AtomicU32::new(0);
        let failed = retry_on_port_race(|| async {
            tries.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(SetupFailed::Other("no database".into()))
        })
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        assert_eq!(failed, "setup attempt 1 of 3: no database");
    }
}

/// An SDK client for `device` over `storage` with `options`, told where
/// `server` is, connected, and with it pinned.
pub async fn pinned_sdk_client(
    server: &TestServer,
    storage: &Arc<spoolframe_client_sdk::MemoryStorage>,
    device: spoolframe_client_sdk::Device,
    options: spoolframe_client_sdk::ClientOptions,
) -> spoolframe_client_sdk::Client {
    let client = spoolframe_client_sdk::Client::open_with_options(storage.clone(), device, options)
        .await
        .unwrap();
    let id = crate::support::key(server.server.id());
    let addrs = server.server.addr().ip_addrs().copied().collect();
    client.add_address(&id, addrs).unwrap();
    client.connect(&id).await.unwrap();
    client.pin(&id, true).await.unwrap();
    client
}

/// Until `client`'s downloads have nothing left to move, within 2 minutes.
pub async fn settled(client: &spoolframe_client_sdk::Client) {
    tokio::time::timeout(
        Duration::from_secs(120),
        client.downloads().run_until_done(),
    )
    .await
    .expect("the downloads never settled")
    .unwrap();
}

// The server's binary as an operator runs it: the CLI tests' harness,
// and the backup tests'.

pub fn server() -> std::process::Command {
    let mut cmd = std::process::Command::new(crate::support::server_binary());
    for var in [
        "SPOOLFRAME_CONFIG",
        "SPOOLFRAME_STATE_DIR",
        "STATE_DIRECTORY",
        "XDG_STATE_HOME",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// The server with the config `config_with_state` wrote, and its state
/// directory beside it.
pub fn server_with(config: &Path) -> std::process::Command {
    let mut cmd = server();
    cmd.arg("--config")
        .arg(config)
        .arg("--state-dir")
        .arg(config.with_file_name("state"));
    cmd
}

/// A config for a server whose state lives in a directory of the test's
/// own, under a random name so runs at once never share one; the config
/// file is in it too, beside `state/` ([`server_with`]). The directory goes when the first value is dropped.
/// Its admin API is on a port of its own, so test servers never share one.
pub async fn config_with_state(
    name: &str,
    plex_url: &str,
) -> (spoolframe_test_dir::TestDir, std::path::PathBuf) {
    let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-cli-{name}")).await;
    let path = tmp.as_ref().join(format!("{name}.ucl"));
    std::fs::write(
        &path,
        format!(
            r#"
            schema = "spoolframe.server.v1";
            plex {{ url = "{plex_url}"; }}
            admin {{ listen = "127.0.0.1:{}"; }}
            "#,
            free_port()
        ),
    )
    .unwrap();
    (tmp, path)
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An address that refuses connections for as long as this is kept: a
/// socket bound to it that never listens. Held, the port is not handed
/// to another test's server, as one let go at once can be.
pub struct Refusing(tokio::net::TcpSocket);

impl Refusing {
    pub fn bound() -> Self {
        // Without SO_REUSEADDR (tokio's `TcpSocket` leaves it off), no
        // other socket can bind the port while this one holds it.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        Self(socket)
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.0.local_addr().unwrap())
    }
}

/// A port nothing listens on, held for the rest of the test process so no
/// other test's stand-in server can take it and answer there.
pub fn closed_port_url() -> String {
    // One for the whole process: a socket held per call was a descriptor
    // and a port gone for good each time.
    static HELD: std::sync::OnceLock<Refusing> = std::sync::OnceLock::new();
    HELD.get_or_init(Refusing::bound).url()
}

/// The closed port is one, whoever asks.
mod closed_port {
    #[tokio::test]
    async fn every_closed_port_url_is_the_one_port_held() {
        assert_eq!(super::closed_port_url(), super::closed_port_url());
    }
}

/// A running server, stopped with SIGTERM when dropped, and everything it
/// has logged.
pub struct Running(
    pub std::process::Child,
    pub std::sync::Arc<parking_lot::Mutex<String>>,
);

impl Running {
    /// Start a server and wait until both its endpoint and admin API are
    /// up. Returns the log so far.
    pub fn start(config: &Path) -> (Self, String) {
        Self::start_with(config, &[])
    }

    /// [`Running::start`], with `env` set for the server.
    pub fn start_with(config: &Path, env: &[(&str, &str)]) -> (Self, String) {
        let mut command = server_with(config);
        command.envs(env.iter().copied());
        Self::start_command(command)
    }

    /// [`Running::start`] of `command`, a [`server_with`].
    pub fn start_command(mut command: std::process::Command) -> (Self, String) {
        let mut child = command
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the binary runs");
        let stderr = child.stderr.take().unwrap();
        let mut log = String::new();
        let mut lines = std::io::BufReader::new(stderr).lines();
        let mut listening = false;
        for line in lines.by_ref() {
            let line = line.unwrap();
            log.push_str(&line);
            log.push('\n');
            if line.contains("listening") && line.contains("endpoint_id") {
                listening = true;
                break;
            }
        }
        // Its stderr closed first: it stopped before it was up. Said
        // here, or a test goes on against no server and fails for
        // another reason, or passes.
        if !listening {
            let status = child.wait().unwrap();
            panic!("the server stopped before it was listening ({status}):\n{log}");
        }
        // Keep reading so the server never blocks on a full pipe.
        let kept = std::sync::Arc::new(parking_lot::Mutex::new(log.clone()));
        let more = kept.clone();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                let mut kept = more.lock();
                kept.push_str(&line);
                kept.push('\n');
            }
        });
        (Self(child, kept), log)
    }

    /// Everything logged so far.
    pub fn log(&self) -> String {
        self.1.lock().clone()
    }

    /// Everything logged once `needle` is, waiting up to 10 seconds for
    /// the line to be read.
    pub fn log_with(&self, needle: &str) -> String {
        for _ in 0..200 {
            let log = self.log();
            if log.contains(needle) {
                return log;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("never logged {needle:?}: {}", self.log());
    }

    pub fn stop(mut self) -> std::process::ExitStatus {
        let killed = std::process::Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
        self.0.wait().unwrap()
    }

    /// [`Running::stop`], which must be clean (SIGTERM is not a failure).
    /// Says how it ended, and the log, when it is not.
    pub fn stop_cleanly(self) {
        let log = self.1.clone();
        let status = self.stop();
        if !status.success() {
            // Time for the reader thread to take the last lines.
            std::thread::sleep(std::time::Duration::from_millis(500));
            panic!("stopped with {status}:\n{}", log.lock());
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

/// The setup code a fresh server printed in its log.
pub fn setup_code(log: &str) -> String {
    let marker = "the setup code is ";
    let start = log
        .find(marker)
        .unwrap_or_else(|| panic!("no setup code in: {log}"))
        + marker.len();
    log[start..start + 14].to_owned()
}

/// Run a CLI command against `config`, with `stdin` and environment.
pub fn cli(
    config: &Path,
    args: &[&str],
    stdin: &str,
    env: &[(&str, &str)],
) -> std::process::Output {
    let mut child = server_with(config)
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// What `spoolframe-server <command>` prints, trimmed.
pub fn printed(config: &Path, command: &str) -> String {
    let output = server_with(config).arg(command).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// What `spoolframe-server id` prints: the endpoint id, then the server
/// id, each on its own line after its label.
pub fn ids(config: &Path) -> (String, String) {
    let printed = printed(config, "id");
    let label = |line: Option<&str>, label: &str| {
        line.and_then(|l| l.strip_prefix(label))
            .map(|id| id.trim().to_owned())
            .unwrap_or_else(|| panic!("no {label:?} line in {printed:?}"))
    };
    let mut lines = printed.lines();
    let endpoint_id = label(lines.next(), "endpoint id:");
    let server_id = label(lines.next(), "server id:");
    assert_eq!(lines.next(), None, "{printed}");
    (endpoint_id, server_id)
}

/// The admin API's address `config_with_state` gave the server.
pub fn admin_addr(config: &Path) -> std::net::SocketAddr {
    let text = std::fs::read_to_string(config).unwrap();
    let start = text.find("listen = \"").unwrap() + "listen = \"".len();
    let end = start + text[start..].find('"').unwrap();
    text[start..end].parse().unwrap()
}

/// The secret kept in the file at `path`, under a state directory's
/// `secrets/`: unwrapped (RFC-013) with that state directory's master
/// key, as the server reads it.
pub fn read_secret(path: &Path) -> String {
    let state = path
        .parent()
        .and_then(Path::parent)
        .expect("a file in a state directory's secrets/");
    let name = path.file_name().unwrap().to_string_lossy();
    spoolframe_server::config::secrets::Secrets::new(state)
        .get_blocking(&name)
        .unwrap()
        .unwrap_or_default()
}

/// Server `id`'s key as the SDK's calls take it.
pub fn key(id: iroh::EndpointId) -> spoolframe_protocol::EndpointKey {
    spoolframe_protocol::EndpointKey::from_bytes(*id.as_bytes())
}

/// Servers' keys as the apps hold them, as hex text, read as keys.
pub fn keys(texts: &[String]) -> Vec<spoolframe_protocol::EndpointKey> {
    texts.iter().map(|t| t.parse().unwrap()).collect()
}
