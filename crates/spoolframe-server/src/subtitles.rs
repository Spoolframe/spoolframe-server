//! Subtitles as a text file a client fetches whole (P2-07), made once per
//! track: a bitmap track (PGS; VobSub and DVB since P3-08) read as text
//! (OCR), or a text track converted to another text format (ASS or
//! `mov_text` to WebVTT, say).
//!
//! The first playback that needs a track as text starts making it; the
//! text is kept in the cache, so every later playback of that track gets it
//! at once. Playbacks of the same track meanwhile share the one job. It
//! runs to the end even if the playback that started it ends: the next one
//! would start it again.
//!
//! One bitmap track is read at a time, with `threads` tesseract processes:
//! a second track waits, rather than both taking twice as long. A text
//! conversion is only ffmpeg reading the file, and waits for nothing.
//!
//! A track is also read ahead of any play ([`Subtitles::read_ahead`]):
//! an embedded track's packets are spread through the whole film, so
//! reading one reads all of it, and a bitmap one is then read with
//! tesseract too: 68 s for a Blu-ray remux's PGS track on a disk pool.
//! One track is read ahead at a time, server-wide, at the lowest CPU and
//! I/O priority, into the same cache. A read ahead does not take the OCR
//! turn: a playback's OCR never waits behind work no one waits on, and
//! the read ahead, at its priority, gives it the CPU. A playback that
//! asks for a track being read ahead, or waiting to be, takes it over:
//! the read ahead is stopped (its tools killed) and the track read at
//! once at the normal priority, so a playback never waits on an idle
//! read on a busy disk. A read ahead that fails is not tried ahead again
//! for [`AHEAD_FAILED_FOR`], but a playback asking always tries.
//!
//! A bitmap track's pictures are decoded by the server's own binary run
//! again, confined as the tools are (finding 45, [`decode`]): never in
//! this process, which holds only the cues' times.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spoolframe_media::decode::{self, CueTime};
use spoolframe_media::ocr::{self, Ocr};
use spoolframe_media::sandbox::{Priority, Tool};
use spoolframe_media::{SubtitleKind, SubtitleSource, SubtitleStream, codecs};
use spoolframe_types::{BitmapPreference, SubtitleFormat};

use crate::meter::Counter;
use crate::recent::Recent;
use tokio::sync::{Semaphore, watch};

/// Text conversions (ffmpeg reading a track out of a file) at once
/// (PX-09 finding 15).
const MAX_CONVERSIONS: usize = 4;

/// Tracks being made or waiting their turn, of every kind, at once
/// (PX-09 finding 15).
const MAX_MAKING: usize = 64;

/// Tracks remembered as failed at once (review 2026-10-11 M14).
const MAX_FAILED: usize = 4096;

/// Tracks waiting to be read ahead, at most: a few details pages opened
/// one after another. Past it, a next episode's takes the oldest details
/// page's place, and anything else is skipped.
const MAX_AHEAD_QUEUED: usize = 8;

/// How long a track whose read ahead failed is not read ahead again. A
/// playback asking for it tries all the same: the failure may be the
/// moment's (a disk too busy for an idle read to finish in time).
const AHEAD_FAILED_FOR: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The most films whose start is kept ([`Subtitles::start_time`]).
const MAX_STARTS: usize = 1024;

/// When picture subtitles (PGS, VobSub, DVB) are read as text:
/// `subtitles.ocr`, a live setting. In `Never` nothing is read at all,
/// whatever anyone asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum OcrMode {
    /// Read as text for everyone.
    Always,
    /// Shown as pictures on a device that draws their format, read as
    /// text for the rest.
    #[default]
    IfNotSupported,
    /// Never read: every device gets the pictures, drawn or burned in.
    Never,
}

impl OcrMode {
    /// Its name in the settings.
    pub fn as_str(self) -> &'static str {
        match self {
            OcrMode::Always => "always",
            OcrMode::IfNotSupported => "if_not_supported",
            OcrMode::Never => "never",
        }
    }

    /// The mode named `name`, if any.
    pub fn from_name(name: &str) -> Option<Self> {
        [OcrMode::Always, OcrMode::IfNotSupported, OcrMode::Never]
            .into_iter()
            .find(|mode| mode.as_str() == name)
    }

    /// How a person's picture subtitles are shown under this mode: as
    /// `person` chose, or, with no choice, as the mode says (`Always`:
    /// text; `IfNotSupported`: pictures where the device draws them). In
    /// `Never` nothing is read, so every choice is pictures.
    pub fn preference(self, person: Option<BitmapPreference>) -> BitmapPreference {
        match (self, BitmapPreference::kept(person)) {
            (OcrMode::Never, _) => BitmapPreference::Pictures,
            (_, Some(chosen)) => chosen,
            (OcrMode::Always, None) => BitmapPreference::AsText,
            (OcrMode::IfNotSupported, None) => BitmapPreference::IfNotSupported,
        }
    }

    fn to_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(n: u8) -> Self {
        match n {
            0 => OcrMode::Always,
            2 => OcrMode::Never,
            _ => OcrMode::IfNotSupported,
        }
    }
}

/// `subtitles { … }`, with the defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrSettings {
    pub mode: OcrMode,
    pub threads: usize,
    /// The most the cache's texts take on disk (`subtitles.cache_mb`,
    /// review 2026-10-11 M15). A film's track is some 100 KB as SubRip
    /// and as much again as WebVTT, so this is thousands of tracks; past
    /// it the least recently used go, oldest by modification time, which
    /// a read from the cache moves to now.
    pub cache_bytes: u64,
    pub cache_dir: PathBuf,
}

/// Where making a track's text has got to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextState {
    /// Behind another track.
    Waiting,
    Reading {
        done_percent: u8,
    },
    /// The text, in the cache.
    Ready(PathBuf),
    Failed(String),
}

impl TextState {
    pub fn finished(&self) -> bool {
        matches!(self, Self::Ready(_) | Self::Failed(_))
    }
}

/// A read ahead's stop: a playback asking for its track takes it over.
#[derive(Default)]
struct AheadStop {
    /// Woken when it is taken over, to stop it while it runs.
    stop: tokio::sync::Notify,
}

impl AheadStop {
    fn take_over(&self) {
        self.stop.notify_one();
    }
}

/// A track being made or waiting its turn.
struct Making {
    /// Its own, of every entry ever made: what tells a run's own entry
    /// from the one a playback put in its place.
    id: u64,
    state: watch::Receiver<TextState>,
    /// Its stop, when it is read ahead.
    ahead: Option<Arc<AheadStop>>,
}

pub use crate::next_up::AheadFor;

/// A read ahead's entry in [`Subtitles::making`], listed by
/// [`Subtitles::claim`]: its id, and the sender its state goes by.
struct Claim {
    id: u64,
    tx: watch::Sender<TextState>,
}

/// A track waiting to be read ahead.
struct Waiting {
    key: String,
    job: Job,
    for_: AheadFor,
    /// When it was asked for, as a count: the newest goes first.
    asked: u64,
}

/// The tracks waiting to be read ahead, at most [`MAX_AHEAD_QUEUED`],
/// and whether a worker reads them.
#[derive(Default)]
struct AheadQueue {
    waiting: Vec<Waiting>,
    asked: u64,
    worker: bool,
}

impl AheadQueue {
    /// `job`, making `key`, queued for `for_`. Asked again, it is newer,
    /// and a next episode's if either was.
    fn add(&mut self, key: String, job: Job, for_: AheadFor) -> ReadAhead {
        self.asked += 1;
        if let Some(waiting) = self.waiting.iter_mut().find(|w| w.key == key) {
            waiting.asked = self.asked;
            if for_ == AheadFor::NextEpisode {
                waiting.for_ = for_;
            }
            return ReadAhead::Making;
        }
        if self.waiting.len() >= MAX_AHEAD_QUEUED {
            let oldest_details = self
                .waiting
                .iter()
                .enumerate()
                .filter(|(_, w)| w.for_ == AheadFor::Details)
                .min_by_key(|(_, w)| w.asked)
                .map(|(i, _)| i)
                .filter(|_| for_ == AheadFor::NextEpisode);
            let Some(oldest) = oldest_details else {
                return ReadAhead::Full;
            };
            self.waiting.swap_remove(oldest);
        }
        self.waiting.push(Waiting {
            key,
            job,
            for_,
            asked: self.asked,
        });
        ReadAhead::Started
    }

    /// `key` no longer waits: a playback reads it.
    fn remove(&mut self, key: &str) {
        self.waiting.retain(|w| w.key != key);
    }

    /// The next to read: a next episode's before any other, the newest
    /// first. None left, the worker ends.
    fn next(&mut self) -> Option<(String, Job)> {
        let at = self
            .waiting
            .iter()
            .enumerate()
            .max_by_key(|(_, w)| (w.for_ == AheadFor::NextEpisode, w.asked))
            .map(|(i, _)| i);
        let Some(at) = at else {
            self.worker = false;
            return None;
        };
        let waiting = self.waiting.swap_remove(at);
        Some((waiting.key, waiting.job))
    }
}

/// What [`Subtitles::read_ahead`] did with a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadAhead {
    /// Queued to be read ahead.
    Started,
    /// Its text is in the cache already.
    Cached,
    /// Being made already, ahead or for a playback, or waiting to be read
    /// ahead.
    Making,
    /// Not a track that is read ahead (a text file beside the film, read
    /// in moments; a bitmap one in a language the server cannot read),
    /// or one that failed before.
    Skipped,
    /// Too many wait to be read ahead: not queued, worth asking again.
    Full,
}

/// Where a track's text is, looked at without making it (P3-15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPeek {
    NotMade,
    Making(TextState),
    Ready,
    /// The server cannot make it, and why.
    Unavailable(String),
}

/// A track to make text of: stream `stream` of the file at `path`, as `to`.
pub struct TextSource<'a> {
    pub path: &'a Path,
    pub stream: &'a SubtitleStream,
    pub to: SubtitleFormat,
}

pub struct Subtitles {
    ocr: Ocr,
    /// What [`Subtitles::ocr`] gives in [`OcrMode::Never`]: no language.
    no_ocr: Ocr,
    /// [`OcrMode`], as [`OcrMode::to_u8`]: changed live.
    mode: Arc<std::sync::atomic::AtomicU8>,
    /// The subtitle decoder's confinement check, for a server started in
    /// [`OcrMode::Never`], which skipped it: run when the mode first
    /// changes away from it ([`Subtitles::with_decoder_check`]).
    decoder_check: Option<Arc<DecoderCheck>>,
    /// [`OcrSettings::cache_bytes`]: changed live.
    cache_bytes: std::sync::atomic::AtomicU64,
    /// The bytes the cache's texts take, as the last trim counted them:
    /// at start, and after each text written. The background asks it
    /// before every track, so it is kept rather than counted each time.
    cache_used: std::sync::atomic::AtomicU64,
    /// Bumped when the mode in effect changes, a playback's OCR begins or
    /// ends, or the read-ahead worker starts or ends: what the background
    /// OCR waits on ([`Subtitles::changes`]).
    changes: Arc<watch::Sender<u64>>,
    ffmpeg: Tool,
    ffprobe: Tool,
    /// The server's own binary, as the subtitle decoder.
    decoder: Tool,
    threads: usize,
    cache_dir: PathBuf,
    making: Mutex<HashMap<String, Making>>,
    /// The next [`Making::id`].
    making_ids: std::sync::atomic::AtomicU64,
    /// Tracks waiting to be read ahead ([`Subtitles::read_ahead`]).
    ahead_queue: Mutex<AheadQueue>,
    /// Tracks whose text could not be made, and why, until a restart: a
    /// client asking again is told at once instead of running the
    /// extract, decode and OCR again on the one OCR turn. At most
    /// [`MAX_FAILED`].
    failed: Mutex<HashMap<String, String>>,
    one_track: Arc<Semaphore>,
    ahead_done: Counter,
    ahead_failed: Counter,
    /// Tracks whose read ahead failed, and when: not read ahead again for
    /// [`AHEAD_FAILED_FOR`]. Never [`Subtitles::failed`], which a
    /// playback would be told at once. At most [`MAX_FAILED`].
    ahead_failed_at: Recent<String>,
    /// [`MAX_CONVERSIONS`] places for text conversions.
    conversions: Arc<Semaphore>,
    /// Bitmap tracks waiting to be read or being read for a playback
    /// (P3-14); not those read ahead.
    ocr_pending: std::sync::atomic::AtomicU64,
    ocr_done: Counter,
    ocr_failed: Counter,
    /// Where the server keeps subtitle files of its own (PX-03's synced
    /// ones), in its hidden state directory: read by ffmpeg through the
    /// directory, as no file there may be an input.
    own_dir: Option<PathBuf>,
    /// Each film's start as last probed, with the file's stamp it was
    /// probed at: a client reads a subtitle in chunks, and each would
    /// run ffprobe again. A changed file (another stamp) is probed
    /// again. At most [`MAX_STARTS`].
    starts: Mutex<HashMap<PathBuf, (String, std::time::Duration)>>,
}

/// [`Subtitles::with_decoder_check`]'s check.
struct DecoderCheck {
    scratch: PathBuf,
    secret: PathBuf,
    /// `media.sandbox = "required"`: nothing is read before the check
    /// passes, and nothing at all once it failed.
    required: bool,
    /// Where it is, and the mode asked for, held while it is not
    /// passed: changed together, under the lock, with the mode in
    /// effect.
    state: Mutex<(CheckState, OcrMode)>,
    outcome: Mutex<Option<Result<String, String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckState {
    NotRun,
    Running,
    Passed,
    /// Failed under a required sandbox: `never` until a restart.
    Refused,
}

/// Put `to` in effect, its change told on `changes`.
fn put_mode(mode: &std::sync::atomic::AtomicU8, changes: &watch::Sender<u64>, to: OcrMode) {
    let was = OcrMode::from_u8(mode.swap(to.to_u8(), std::sync::atomic::Ordering::SeqCst));
    if was != to {
        tracing::info!(mode = to.as_str(), "picture subtitles read as text");
        changes.send_modify(|n| *n += 1);
    }
}

impl DecoderCheck {
    /// `asked` is the mode set: put in effect what the check allows now,
    /// under its lock. Whether the check is to start.
    fn gate(
        &self,
        asked: OcrMode,
        mode: &std::sync::atomic::AtomicU8,
        changes: &watch::Sender<u64>,
    ) -> bool {
        let mut state = self.state.lock();
        state.1 = asked;
        // Under a required sandbox nothing is read until the check
        // passed, and nothing once it failed.
        let held = if self.required { OcrMode::Never } else { asked };
        let (now, start) = match state.0 {
            CheckState::Passed => (asked, false),
            CheckState::Refused => (OcrMode::Never, false),
            CheckState::Running => (held, false),
            CheckState::NotRun if asked == OcrMode::Never => (OcrMode::Never, false),
            CheckState::NotRun => {
                state.0 = CheckState::Running;
                (held, true)
            }
        };
        put_mode(mode, changes, now);
        start
    }

    async fn run(
        &self,
        decoder: &Tool,
        mode: &std::sync::atomic::AtomicU8,
        changes: &watch::Sender<u64>,
    ) {
        let shown = decode::check(decoder, &self.scratch, &self.secret).await;
        let mut state = self.state.lock();
        match &shown {
            Err(reason) if self.required => {
                state.0 = CheckState::Refused;
                put_mode(mode, changes, OcrMode::Never);
                tracing::error!(
                    reason,
                    "media.sandbox is \"required\", but the subtitle decoder cannot be shown to run confined: picture subtitles are not read as text (as subtitles.ocr = \"never\") until a restart"
                );
            }
            shown => {
                match shown {
                    Ok(shown) => tracing::debug!("{shown}"),
                    Err(reason) => tracing::error!(
                        reason,
                        "SUBTITLE DECODER MAY NOT WORK OR NOT BE CONFINED: picture subtitles may fail to read as text"
                    ),
                }
                state.0 = CheckState::Passed;
                put_mode(mode, changes, state.1);
            }
        }
        *self.outcome.lock() = Some(shown);
    }
}

/// Tracks read ahead since the server started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AheadCounts {
    pub done: u64,
    pub failed: u64,
}

/// Text recognition's work for playbacks now, and since the server
/// started (P3-14); what is read ahead is counted in [`AheadCounts`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OcrCounts {
    /// Tracks waiting their turn or being read: one is read at a time.
    pub queued: u64,
    pub done: u64,
    pub failed: u64,
}

impl std::fmt::Debug for Subtitles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subtitles")
            .field("languages", self.ocr.languages())
            .field("cache_dir", &self.cache_dir)
            .finish_non_exhaustive()
    }
}

impl Subtitles {
    /// Reading with `ocr` (or not at all, if `settings` turn it off),
    /// tracks with ffmpeg and ffprobe, and their pictures decoded by
    /// `decoder` (the server's own binary). Work a stopped server left
    /// half done is removed.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn new(
        ocr: Ocr,
        ffmpeg: Tool,
        ffprobe: Tool,
        decoder: Tool,
        settings: &OcrSettings,
    ) -> std::io::Result<Self> {
        crate::files::private_dir(&settings.cache_dir)?;
        let work = settings.cache_dir.join("work");
        if work.exists() {
            std::fs::remove_dir_all(&work)?;
        }
        let used = trim(&settings.cache_dir, settings.cache_bytes);
        Ok(Self {
            ocr,
            no_ocr: Ocr::disabled(),
            mode: Arc::new(std::sync::atomic::AtomicU8::new(settings.mode.to_u8())),
            decoder_check: None,
            changes: Arc::new(watch::Sender::new(0)),
            cache_bytes: std::sync::atomic::AtomicU64::new(settings.cache_bytes),
            cache_used: std::sync::atomic::AtomicU64::new(used),
            ffmpeg,
            ffprobe,
            decoder,
            threads: settings.threads,
            cache_dir: settings.cache_dir.clone(),
            making: Mutex::new(HashMap::new()),
            making_ids: Default::default(),
            ahead_queue: Mutex::default(),
            failed: Mutex::new(HashMap::new()),
            one_track: Arc::new(Semaphore::new(1)),
            ahead_done: Counter::default(),
            ahead_failed: Counter::default(),
            ahead_failed_at: Recent::new(AHEAD_FAILED_FOR, MAX_FAILED),
            conversions: Arc::new(Semaphore::new(MAX_CONVERSIONS)),
            ocr_pending: Default::default(),
            ocr_done: Counter::default(),
            ocr_failed: Counter::default(),
            own_dir: None,
            starts: Mutex::new(HashMap::new()),
        })
    }

    /// Subtitle files under `dir` are the server's own (PX-03).
    pub fn with_own_dir(mut self, dir: PathBuf) -> Self {
        self.own_dir = Some(dir);
        self
    }

    /// Text recognition's work (P3-14).
    pub fn ocr_counts(&self) -> OcrCounts {
        use std::sync::atomic::Ordering;
        OcrCounts {
            queued: self.ocr_pending.load(Ordering::Relaxed),
            done: self.ocr_done.get(),
            failed: self.ocr_failed.get(),
        }
    }

    /// Tracks read ahead ([`Subtitles::read_ahead`]).
    pub fn ahead_counts(&self) -> AheadCounts {
        AheadCounts {
            done: self.ahead_done.get(),
            failed: self.ahead_failed.get(),
        }
    }

    /// What the planner may read as text: nothing in [`OcrMode::Never`].
    pub fn ocr(&self) -> &Ocr {
        match self.mode() {
            OcrMode::Never => &self.no_ocr,
            _ => &self.ocr,
        }
    }

    /// How picture subtitles are shown to a person who chose `person`,
    /// under `subtitles.ocr` as it is now ([`OcrMode::preference`]).
    pub fn preference(&self, person: Option<BitmapPreference>) -> BitmapPreference {
        self.mode().preference(person)
    }

    /// `subtitles.cache_mb` now, in bytes.
    pub fn cache_bytes(&self) -> u64 {
        self.cache_bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `subtitles.cache_mb` changed: the cache is trimmed to it as the
    /// next text is written, and the background reads to nine tenths of
    /// it.
    pub fn set_cache_bytes(&self, bytes: u64) {
        self.cache_bytes
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// `subtitles.ocr` now.
    pub fn mode(&self) -> OcrMode {
        OcrMode::from_u8(self.mode.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// `subtitles.ocr` changed: from the next plan on. Tracks being read
    /// go on to their end. Leaving [`OcrMode::Never`] for the first time,
    /// on a server started in it, runs the decoder's check the start
    /// skipped ([`Subtitles::with_decoder_check`]); under a required
    /// sandbox the mode stays `never` in effect until it passed, and for
    /// good once it failed, whatever is set after.
    pub fn set_mode(&self, mode: OcrMode) {
        let Some(check) = &self.decoder_check else {
            put_mode(&self.mode, &self.changes, mode);
            return;
        };
        if !check.gate(mode, &self.mode, &self.changes) {
            return;
        }
        let (check, decoder, mode, changes) = (
            check.clone(),
            self.decoder.clone(),
            self.mode.clone(),
            self.changes.clone(),
        );
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move { check.run(&decoder, &mode, &changes).await });
            }
            Err(_) => tracing::error!("the subtitle decoder cannot be checked outside the runtime"),
        }
    }

    /// The mode in effect changing ([`Subtitles::mode`]), or whether the
    /// background must wait ([`Subtitles::busy_for_background`]).
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// The subtitle decoder's confinement check is still to run: the
    /// server started in [`OcrMode::Never`] and skipped it. It runs when
    /// the mode first changes away from `never`, in `scratch`, the
    /// decoder told it may not write `secret` (the state directory). A
    /// failure is logged as an error; with `required` (`media.sandbox =
    /// "required"`, which refuses to start on one) the mode goes back to
    /// `never` too, rather than read anything with a decoder not shown
    /// to run confined.
    pub fn with_decoder_check(mut self, scratch: PathBuf, secret: PathBuf, required: bool) -> Self {
        self.decoder_check = Some(Arc::new(DecoderCheck {
            scratch,
            secret,
            required,
            state: Mutex::new((CheckState::NotRun, self.mode())),
            outcome: Mutex::new(None),
        }));
        self
    }

    /// What the late decoder check showed: `None` before it ended (or
    /// with no check to run), else its outcome.
    pub fn decoder_checked(&self) -> Option<Result<String, String>> {
        self.decoder_check
            .as_ref()
            .and_then(|check| check.outcome.lock().clone())
    }

    /// When the film at `path` starts ([`ocr::start_time`]): what its
    /// text, which counts from that start, is moved by to be on the
    /// timeline of a download's MP4, which keeps the film's timestamps.
    ///
    /// Kept while the file keeps its size and modification time, so a
    /// subtitle read in chunks probes the film once.
    pub async fn start_time(&self, path: &Path) -> Result<std::time::Duration, String> {
        // A stamp that cannot be read is no memo: the probe says why.
        let stamp = crate::files::stamp_text(path).await.ok();
        if let Some(stamp) = &stamp
            && let Some((known, start)) = self.starts.lock().get(path)
            && known == stamp
        {
            return Ok(*start);
        }
        let start = ocr::start_time(&self.ffprobe, path)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(stamp) = stamp {
            let mut starts = self.starts.lock();
            if starts.len() >= MAX_STARTS && !starts.contains_key(path) {
                starts.clear();
            }
            starts.insert(path.to_path_buf(), (stamp, start));
        }
        Ok(start)
    }

    /// Where the text of `source` is, as playback debug shows it (P3-15):
    /// unlike [`Subtitles::text`], looking starts nothing.
    pub async fn peek(&self, source: TextSource<'_>) -> TextPeek {
        let how = match source.stream.kind {
            SubtitleKind::Bitmap => {
                if self.ocr().languages().is_empty() {
                    return TextPeek::Unavailable(
                        "the server has no text recognition (tesseract)".into(),
                    );
                }
                let Some(language) = self.ocr().language_for(source.stream.language.as_deref())
                else {
                    return TextPeek::Unavailable(format!(
                        "the server has no text recognition data for {}",
                        source.stream.language.as_deref().unwrap_or("English")
                    ));
                };
                How::Ocr { language }
            }
            SubtitleKind::Text => How::Convert,
        };
        let Ok(Place { key, text, .. }) = self.place(&source, &how).await else {
            return TextPeek::Unavailable("the media file could not be read".into());
        };
        if tokio::fs::try_exists(&text).await.unwrap_or(false) {
            return TextPeek::Ready;
        }
        if let Some(reason) = self.failed.lock().get(&key) {
            return TextPeek::Making(TextState::Failed(reason.clone()));
        }
        match self.making.lock().get(&key) {
            Some(making) => TextPeek::Making(making.state.borrow().clone()),
            None => TextPeek::NotMade,
        }
    }

    /// `key`'s text could not be made, for `reason`: kept until a restart,
    /// as previews keep theirs. Past [`MAX_FAILED`] one is forgotten for
    /// it, so the map stays bounded; a forgotten one is only tried again.
    fn remember_failed(&self, key: &str, reason: &str) {
        let mut failed = self.failed.lock();
        if failed.len() >= MAX_FAILED
            && !failed.contains_key(key)
            && let Some(any) = failed.keys().next().cloned()
        {
            failed.remove(&any);
        }
        failed.insert(key.to_owned(), reason.to_owned());
    }

    /// `key`'s read ahead failed: not read ahead again for
    /// [`AHEAD_FAILED_FOR`].
    fn remember_ahead_failed(&self, key: &str) {
        self.ahead_failed_at.mark(key.to_owned());
    }

    /// The text of `source`: ready at once from the cache, or being made.
    pub async fn text(self: &Arc<Self>, source: TextSource<'_>) -> watch::Receiver<TextState> {
        let failed = |reason: String| watch::channel(TextState::Failed(reason)).1;
        let how = match source.stream.kind {
            SubtitleKind::Bitmap => {
                let Some(language) = self.ocr().language_for(source.stream.language.as_deref())
                else {
                    return failed("no text recognition for this language".into());
                };
                How::Ocr { language }
            }
            SubtitleKind::Text => How::Convert,
        };
        let Place { key, text, other } = match self.place(&source, &how).await {
            Ok(place) => place,
            Err(e) => {
                tracing::warn!(path = %source.path.display(), error = %e, "cannot read a subtitle's file");
                return failed("the media file could not be read".into());
            }
        };
        if tokio::fs::try_exists(&text).await.unwrap_or(false) {
            touch(&text).await;
            return watch::channel(TextState::Ready(text)).1;
        }
        if let Some(reason) = self.failed.lock().get(&key) {
            return failed(reason.clone());
        }
        let mut making = self.making.lock();
        if let Some(entry) = making.get(&key) {
            let Some(ahead) = &entry.ahead else {
                return entry.state.clone();
            };
            // Read ahead, at the lowest priority: stopped, and read now
            // at the normal priority in its place.
            ahead.take_over();
            making.remove(&key);
            tracing::info!(input = %source.path.display(), "a subtitle read ahead is taken over by a playback");
        }
        // Waiting to be read ahead: read now instead.
        self.ahead_queue.lock().remove(&key);
        // Each waits as a task (PX-09 finding 15): a consumer asking for
        // every track of a library is told to try later past this many.
        // Only playbacks' count: the read ahead never keeps one out.
        if making.values().filter(|m| m.ahead.is_none()).count() >= MAX_MAKING {
            drop(making);
            tracing::warn!(
                tracks = MAX_MAKING,
                "too many subtitles being made; one more refused for now"
            );
            return failed("the server is making too many subtitles; try again later".into());
        }
        let (tx, rx) = watch::channel(TextState::Waiting);
        let id = self.making_id();
        making.insert(
            key.clone(),
            Making {
                id,
                state: rx.clone(),
                ahead: None,
            },
        );
        drop(making);
        let job = self.job(&source, how, &key, text, other, None);
        let ocr = matches!(job.how, How::Ocr { .. });
        if ocr {
            self.ocr_began();
        }
        let subtitles = self.clone();
        tokio::spawn(async move {
            // Run in a task of its own: one that panics is a failure,
            // its entry gone, not a track made forever.
            let ran = tokio::spawn(job.run_owned(tx)).await;
            let (job, tx, made) = match ran {
                Ok(ran) => ran,
                Err(e) => {
                    subtitles.ended(&key, id, None);
                    if ocr {
                        subtitles.ocr_failed.inc();
                        subtitles.ocr_ended();
                    }
                    tracing::warn!(error = %e, "making a subtitle's text panicked");
                    return;
                }
            };
            let state = job.outcome(made);
            if ocr {
                match &state {
                    TextState::Ready(_) => subtitles.ocr_done.inc(),
                    _ => subtitles.ocr_failed.inc(),
                }
                subtitles.ocr_ended();
            }
            let _ = tokio::fs::remove_dir_all(&job.work).await;
            if let TextState::Failed(reason) = &state {
                subtitles.remember_failed(&key, reason);
            }
            subtitles.ended(&key, id, Some((&tx, state)));
        });
        rx
    }

    /// A number no other entry of [`Subtitles::making`] has.
    fn making_id(&self) -> u64 {
        self.making_ids
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Entry `id` of `key` is done, as `told` (its sender and the state it
    /// ended in), or with nothing to tell: gone from
    /// [`Subtitles::making`], told only if it is still there. One taken
    /// over has been replaced by the playback's own, which is left as it
    /// is. Whether it was still there.
    fn ended(
        &self,
        key: &str,
        id: u64,
        told: Option<(&watch::Sender<TextState>, TextState)>,
    ) -> bool {
        let mut making = self.making.lock();
        if making.get(key).is_none_or(|entry| entry.id != id) {
            return false;
        }
        making.remove(key);
        if let Some((tx, state)) = told {
            let _ = tx.send(state);
        }
        true
    }

    /// Read `source` ahead of any play, `for_` what: into the cache a
    /// playback reads it from, at the lowest priority, one track at a
    /// time. An embedded text track is converted; a bitmap track,
    /// embedded or beside the film, is read with OCR. Nothing is done for
    /// a track cached, being made or waiting to be, or that failed
    /// before, nor for a text file beside the film, which is read in
    /// moments.
    ///
    /// At most [`MAX_AHEAD_QUEUED`] wait; past that a next episode's
    /// takes the place of the oldest details page's, and anything else
    /// is skipped. Next episodes are read first, then the rest, each the
    /// newest first: what was asked for last is likeliest to be played.
    pub async fn read_ahead(self: &Arc<Self>, source: TextSource<'_>, for_: AheadFor) -> ReadAhead {
        let how = match source.stream.kind {
            SubtitleKind::Bitmap => {
                let Some(language) = self.ocr().language_for(source.stream.language.as_deref())
                else {
                    return ReadAhead::Skipped;
                };
                How::Ocr { language }
            }
            SubtitleKind::Text
                if matches!(source.stream.source, SubtitleSource::Embedded { .. }) =>
            {
                How::Convert
            }
            SubtitleKind::Text => return ReadAhead::Skipped,
        };
        let Ok(Place { key, text, other }) = self.place(&source, &how).await else {
            return ReadAhead::Skipped;
        };
        if tokio::fs::try_exists(&text).await.unwrap_or(false) {
            return ReadAhead::Cached;
        }
        if self.passed_over(&key) {
            return ReadAhead::Skipped;
        }
        let making = self.making.lock();
        if making.contains_key(&key) {
            return ReadAhead::Making;
        }
        let mut queue = self.ahead_queue.lock();
        let job = self.job(&source, how, &key, text, other, Some(Arc::default()));
        let added = queue.add(key, job, for_);
        drop(making);
        if added == ReadAhead::Started && !queue.worker {
            queue.worker = true;
            self.changes.send_modify(|n| *n += 1);
            tokio::spawn(ahead_worker(self.clone()));
        }
        added
    }

    fn job(
        self: &Arc<Self>,
        source: &TextSource<'_>,
        how: How,
        key: &str,
        text: PathBuf,
        other: Option<PathBuf>,
        ahead: Option<Arc<AheadStop>>,
    ) -> Job {
        // Its own work directory: one taken over may still be killed
        // while the playback's read writes its own.
        let work = match ahead {
            Some(_) => format!("{key}.ahead"),
            None => key.to_owned(),
        };
        Job {
            subtitles: self.clone(),
            input: source.path.to_owned(),
            track: source.stream.source.clone(),
            format: codecs::subtitle_format(&source.stream.codec),
            how,
            to: source.to,
            work: self.cache_dir.join("work").join(work),
            text,
            other,
            ahead,
        }
    }

    /// Where `source`'s text is kept, made `how`, and the other text
    /// format's for a track read with OCR: one read makes both, so a
    /// track read for SubRip (a file played directly) is there for
    /// WebVTT (HLS) too, and the other way round. The film is stamped
    /// once for both.
    async fn place(&self, source: &TextSource<'_>, how: &How) -> std::io::Result<Place> {
        let stamped = Stamped::of(source, how).await?;
        let key = stamped.key(source.to);
        let text = self
            .cache_dir
            .join(format!("{key}.{}", extension(source.to)));
        let other = matches!(how, How::Ocr { .. }).then(|| {
            let to = match source.to {
                SubtitleFormat::WebVtt => SubtitleFormat::Srt,
                _ => SubtitleFormat::WebVtt,
            };
            self.cache_dir
                .join(format!("{}.{}", stamped.key(to), extension(to)))
        });
        Ok(Place { key, text, other })
    }

    /// Whether `key` is passed over ahead of a play: it failed for a
    /// playback, or lately ahead.
    fn passed_over(&self, key: &str) -> bool {
        self.failed.lock().contains_key(key) || self.ahead_failed_at.is_recent(&key.to_owned())
    }
}

/// How a track becomes text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum How {
    /// Pictures read with tesseract, in `language`.
    Ocr { language: String },
    /// Text in another format: ffmpeg converts it.
    Convert,
}

struct Job {
    subtitles: Arc<Subtitles>,
    input: PathBuf,
    track: SubtitleSource,
    format: SubtitleFormat,
    how: How,
    to: SubtitleFormat,
    work: PathBuf,
    text: PathBuf,
    /// The same text in the other format, for a track read with OCR
    /// ([`Subtitles::place`]).
    other: Option<PathBuf>,
    /// Read ahead of any play, at the lowest priority: its stop.
    ahead: Option<Arc<AheadStop>>,
}

impl Job {
    /// [`Job::run`], owning itself and `tx`, so it can be a task of its
    /// own: they come back with what it made.
    async fn run_owned(
        self,
        tx: watch::Sender<TextState>,
    ) -> (Self, watch::Sender<TextState>, Result<PathBuf, String>) {
        let made = self.run(&tx).await;
        (self, tx, made)
    }

    /// The state `made` leaves the track in; a failure logged.
    fn outcome(&self, made: Result<PathBuf, String>) -> TextState {
        match made {
            Ok(path) => TextState::Ready(path),
            Err(reason) => {
                tracing::warn!(input = %self.input.display(), reason, "cannot make a subtitle's text");
                TextState::Failed(reason)
            }
        }
    }

    /// What its tools run at: the lowest priority read ahead.
    fn priority(&self) -> Priority {
        match self.ahead {
            Some(_) => Priority::Idle,
            None => Priority::Now,
        }
    }

    /// The file ffmpeg or ffprobe reads for this track, and the track's
    /// stream in it. A sidecar is its own input, its one stream the track;
    /// never read through a symlink (PX-09 B-1).
    async fn track_input(&self) -> Result<(&Path, u32), String> {
        match &self.track {
            SubtitleSource::Embedded { index } => Ok((self.input.as_path(), *index)),
            SubtitleSource::External { path } => {
                crate::files::is_regular(path)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok((path.as_path(), 0))
            }
        }
    }

    async fn run(&self, state: &watch::Sender<TextState>) -> Result<PathBuf, String> {
        tokio::fs::create_dir_all(&self.work)
            .await
            .map_err(|e| e.to_string())?;
        let partial = self.work.join("text");
        match &self.how {
            How::Ocr { language } => self.read(state, language, &partial).await?,
            How::Convert => {
                let _turn = self
                    .subtitles
                    .conversions
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("never closed");
                let _ = state.send(TextState::Reading { done_percent: 0 });
                let started = std::time::Instant::now();
                let (input, index) = self.track_input().await?;
                let own = self
                    .subtitles
                    .own_dir
                    .as_deref()
                    .is_some_and(|dir| input.starts_with(dir));
                let ffmpeg = &self.subtitles.ffmpeg;
                if own {
                    ocr::convert_own_text(ffmpeg, input, self.to, &partial).await
                } else {
                    let priority = self.priority();
                    ocr::convert_text(ffmpeg, input, index, self.to, &partial, priority).await
                }
                .map_err(|e| e.to_string())?;
                tracing::info!(
                    input = %input.display(),
                    stream = index,
                    to = extension(self.to),
                    secs = started.elapsed().as_secs_f32(),
                    "converted a subtitle to text"
                );
            }
        }
        // Written aside, then moved in: a half-written file in the cache
        // would be served as the whole text.
        tokio::fs::rename(&partial, &self.text)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(other) = &self.other {
            let partial = self.work.join("other");
            if tokio::fs::try_exists(&partial).await.unwrap_or(false) {
                tokio::fs::rename(&partial, other)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        let dir = self.subtitles.cache_dir.clone();
        let limit = self.subtitles.cache_bytes();
        if let Ok(used) = tokio::task::spawn_blocking(move || trim(&dir, limit)).await {
            self.subtitles
                .cache_used
                .store(used, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(self.text.clone())
    }

    /// OCR of a bitmap track into `out`.
    async fn read(
        &self,
        state: &watch::Sender<TextState>,
        language: &str,
        out: &Path,
    ) -> Result<(), String> {
        // A read ahead has a turn of its own, and runs at the lowest
        // priority: a playback's track never waits behind it.
        let _turn = match self.ahead {
            Some(_) => None,
            None => Some(
                self.subtitles
                    .one_track
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("never closed"),
            ),
        };
        let _ = state.send(TextState::Reading { done_percent: 0 });
        let started = std::time::Instant::now();
        // The decoder writes here and nowhere else; the lists tesseract
        // reads go beside it, where the decoder cannot.
        let pictures = self.work.join("pictures");
        tokio::fs::create_dir_all(&pictures)
            .await
            .map_err(|e| e.to_string())?;
        let times = self.decode(&pictures).await?;
        let total = times.len().max(1);
        let texts = self
            .subtitles
            .ocr
            .recognise(
                &pictures,
                times.len(),
                &self.work.join("lists"),
                language,
                self.subtitles.threads,
                self.priority(),
                &|done| {
                    let _ = state.send(TextState::Reading {
                        done_percent: (done * 100 / total) as u8,
                    });
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let cues = ocr::text_cues(&times, texts);
        let (text, other) = match self.to {
            SubtitleFormat::WebVtt => (ocr::webvtt(&cues), ocr::srt(&cues)),
            _ => (ocr::srt(&cues), ocr::webvtt(&cues)),
        };
        tokio::fs::write(out, text)
            .await
            .map_err(|e| e.to_string())?;
        if self.other.is_some() {
            tokio::fs::write(self.work.join("other"), other)
                .await
                .map_err(|e| e.to_string())?;
        }
        tracing::info!(
            input = %self.input.display(),
            cues = cues.len(),
            language,
            secs = started.elapsed().as_secs_f32(),
            "read a subtitle as text"
        );
        Ok(())
    }

    /// The track's cues, decoded by the subtitle decoder into `pictures`:
    /// their times. PGS is copied out as a `.sup` (a file beside the film
    /// already is one), and the decoder reads the file the server opened;
    /// VobSub and DVB are read as packets by ffprobe, a `.idx` beside the
    /// film with its `.sub` as its first stream, and the decoder reads
    /// ffprobe's JSON.
    async fn decode(&self, pictures: &Path) -> Result<Vec<CueTime>, String> {
        let decoder = &self.subtitles.decoder;
        if let SubtitleFormat::VobSub | SubtitleFormat::DvbSub = self.format {
            let (input, index) = self.track_input().await?;
            // An embedded track counts from the file's start; a file of its
            // own already does.
            let from_start = matches!(self.track, SubtitleSource::Embedded { .. });
            let json = ocr::read_track_json(&self.subtitles.ffprobe, input, index, self.priority())
                .await
                .map_err(|e| e.to_string())?;
            let format = match self.format {
                SubtitleFormat::VobSub => decode::Format::VobSub,
                _ => decode::Format::Dvb,
            };
            return decode::run(
                decoder,
                format,
                from_start,
                decode::Input::Bytes(json),
                pictures,
                self.priority(),
            )
            .await
            .map_err(|e| e.to_string());
        }
        let sup = match &self.track {
            SubtitleSource::Embedded { index } => {
                let sup = self.work.join("track.sup");
                let ffmpeg = &self.subtitles.ffmpeg;
                ocr::extract_sup(ffmpeg, &self.input, *index, &sup, self.priority())
                    .await
                    .map_err(|e| e.to_string())?;
                sup
            }
            SubtitleSource::External { path } => path.clone(),
        };
        // Not through a symlink (PX-09 B-1): a file beside the film is
        // anyone's who can write to the library folder. The decoder reads
        // the file opened here, never a path; it reads up to
        // `ocr::MAX_SUP_BYTES` (PX-09 B-3).
        let file = crate::files::open_regular(&sup)
            .await
            .map_err(|e| e.to_string())?
            .into_std()
            .await;
        decode::run(
            decoder,
            decode::Format::Pgs,
            false,
            decode::Input::File(file),
            pictures,
            self.priority(),
        )
        .await
        .map_err(|e| e.to_string())
    }
}

/// Read the tracks waiting to be read ahead, one at a time, until none
/// is left.
async fn ahead_worker(subtitles: Arc<Subtitles>) {
    loop {
        // Out of the queue and into `making` at once, under both locks
        // (in `read_ahead`'s order): a track between the two was in
        // neither, and another trigger for it queued it again.
        let next = {
            let mut making = subtitles.making.lock();
            let mut queue = subtitles.ahead_queue.lock();
            loop {
                let Some((key, job)) = queue.next() else {
                    break None;
                };
                // Queued before the mode went to `never` (or a refused
                // decoder check put it there): not read.
                if matches!(job.how, How::Ocr { .. }) && subtitles.mode() == OcrMode::Never {
                    continue;
                }
                // Being made, by a playback: nothing to read ahead.
                if let Some(claim) = subtitles.claim(&mut making, &key, &job) {
                    break Some((key, job, claim));
                }
            }
        };
        let Some((key, job, claim)) = next else {
            // The worker is gone: the background may go on.
            subtitles.changes.send_modify(|n| *n += 1);
            return;
        };
        match subtitles.read_one_ahead(key, job, claim).await {
            Some(TextState::Ready(_)) => subtitles.ahead_done.inc(),
            Some(_) => subtitles.ahead_failed.inc(),
            None => {}
        }
    }
}

/// What [`Subtitles::read_in_background`] did with a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    /// Read, into the cache.
    Done,
    /// It could not be read: not read ahead nor in the background again
    /// for [`AHEAD_FAILED_FOR`]; a walk after that tries again.
    Failed,
    /// In the cache already.
    Cached,
    /// Not a picture track, or in a language the server has no text
    /// recognition data for (with some: in `never`, every track is
    /// [`Background::Skipped`]).
    NoLanguage,
    /// Passed over for now: being read or waiting to be read ahead
    /// already, or failed lately (for a playback, or ahead), or the
    /// file cannot be read now.
    Skipped,
    /// Stopped part-way: the background had to wait, or a playback took
    /// the track over. Nothing of it is kept.
    Stopped,
}

impl Subtitles {
    /// List read-ahead `job`, making `key`, in [`Subtitles::making`],
    /// held locked by the caller so nothing comes between its checks and
    /// this: the entry and its sender, or `None` when `key` is being made
    /// already.
    fn claim(&self, making: &mut HashMap<String, Making>, key: &str, job: &Job) -> Option<Claim> {
        if making.contains_key(key) {
            return None;
        }
        let stop = job.ahead.clone().expect("a read ahead's job");
        let (tx, rx) = watch::channel(TextState::Waiting);
        let id = self.making_id();
        making.insert(
            key.to_owned(),
            Making {
                id,
                state: rx,
                ahead: Some(stop),
            },
        );
        Some(Claim { id, tx })
    }

    /// Read `job`, making `key`, ahead, as `claim` listed it in
    /// [`Subtitles::making`] ([`Subtitles::claim`]): there while it runs,
    /// so a playback asking takes it over. Taken over, its run is dropped,
    /// which kills its tools, and its work directory is removed once they
    /// are gone. The state it ended in; `None` when it did not run, or was
    /// stopped.
    async fn read_one_ahead(
        self: &Arc<Self>,
        key: String,
        job: Job,
        claim: Claim,
    ) -> Option<TextState> {
        let stop = job.ahead.clone().expect("a read ahead's job");
        let Claim { id, tx } = claim;
        // Made meanwhile, by a playback that ended before the claim.
        if cached(&job.text, job.other.as_deref()).await {
            self.ended(&key, id, None);
            return None;
        }
        let stopped = stop.stop.notified();
        tokio::pin!(stopped);
        stopped.as_mut().enable();
        let (input, work) = (job.input.clone(), job.work.clone());
        let started = std::time::Instant::now();
        let mut run = tokio::spawn(job.run_owned(tx));
        let ran = tokio::select! {
            () = &mut stopped => {
                run.abort();
                let _ = (&mut run).await;
                None
            }
            ran = &mut run => Some(ran),
        };
        let state = match ran {
            // A playback put its own entry in its place, or the
            // background OCR stopped it: its entry, if still there, goes.
            None => {
                self.ended(&key, id, None);
                remove_work(&work).await;
                tracing::debug!(input = %input.display(), "a subtitle read ahead stopped");
                return None;
            }
            Some(Err(e)) => {
                self.ended(&key, id, None);
                remove_work(&work).await;
                tracing::warn!(input = %input.display(), error = %e, "reading a subtitle ahead panicked");
                TextState::Failed(e.to_string())
            }
            Some(Ok((job, tx, made))) => {
                let state = job.outcome(made);
                let _ = tokio::fs::remove_dir_all(&job.work).await;
                // Taken over as it ended: the playback's read is the
                // track's now.
                if !self.ended(&key, id, Some((&tx, state.clone()))) {
                    return None;
                }
                state
            }
        };
        if !matches!(state, TextState::Ready(_)) {
            // Not read ahead again for a while; a playback tries.
            self.remember_ahead_failed(&key);
        }
        tracing::info!(
            input = %input.display(),
            ok = matches!(state, TextState::Ready(_)),
            secs = started.elapsed().as_secs_f32(),
            "read a subtitle ahead"
        );
        Some(state)
    }

    /// Read `source`, a bitmap track, behind everything else: the
    /// background OCR's read ([`crate::ocr_ahead`]). As a read ahead, at
    /// the lowest priority and listed in [`Subtitles::making`], so a
    /// playback asking for the track takes it over; besides, it is
    /// stopped when `wait` resolves (a conversion starts, a playback's
    /// OCR is waiting), its tools killed. Read for SubRip, with the
    /// WebVTT beside it ([`Subtitles::place`]).
    pub async fn read_in_background(
        self: &Arc<Self>,
        source: TextSource<'_>,
        wait: impl std::future::Future<Output = ()>,
    ) -> Background {
        if source.stream.kind != SubtitleKind::Bitmap {
            return Background::NoLanguage;
        }
        let ocr = self.ocr();
        let Some(language) = ocr.language_for(source.stream.language.as_deref()) else {
            // In `never` there is no language at all: not for good.
            return if ocr.languages().is_empty() {
                Background::Skipped
            } else {
                Background::NoLanguage
            };
        };
        let how = How::Ocr { language };
        let Ok(Place { key, text, other }) = self.place(&source, &how).await else {
            return Background::Skipped;
        };
        if cached(&text, other.as_deref()).await {
            return Background::Cached;
        }
        if self.passed_over(&key) {
            return Background::Skipped;
        }
        let stop: Arc<AheadStop> = Arc::default();
        let job = self.job(&source, how, &key, text, other, Some(stop.clone()));
        // Checked and listed under one lock: nothing reads it meanwhile.
        let claim = {
            let mut making = self.making.lock();
            if self.ahead_queue.lock().waiting.iter().any(|w| w.key == key) {
                return Background::Skipped;
            }
            match self.claim(&mut making, &key, &job) {
                Some(claim) => claim,
                None => return Background::Skipped,
            }
        };
        let read = self.read_one_ahead(key, job, claim);
        tokio::pin!(read);
        tokio::select! {
            state = &mut read => match state {
                Some(TextState::Ready(_)) => Background::Done,
                Some(_) => Background::Failed,
                None => Background::Stopped,
            },
            () = wait => {
                stop.take_over();
                // Its tools killed and its work removed, it ends.
                let _ = read.await;
                Background::Stopped
            }
        }
    }

    /// A playback's OCR is waiting or running: one more. The first is
    /// told on [`Subtitles::changes`].
    fn ocr_began(&self) {
        if self
            .ocr_pending
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            self.changes.send_modify(|n| *n += 1);
        }
    }

    /// A playback's OCR ended: the last is told on [`Subtitles::changes`].
    fn ocr_ended(&self) {
        if self
            .ocr_pending
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.changes.send_modify(|n| *n += 1);
        }
    }

    /// Whether a playback's OCR waits or runs, or tracks wait to be read
    /// ahead: the background OCR waits for both.
    pub fn busy_for_background(&self) -> bool {
        self.ocr_pending.load(std::sync::atomic::Ordering::Relaxed) > 0
            || self.ahead_queue.lock().worker
    }

    /// Whether the cache has room for more read in the background: under
    /// nine tenths of `subtitles.cache_mb`. Past it, a read would only push out
    /// what playbacks read, and be pushed out in turn.
    pub fn room_for_background(&self) -> bool {
        let used = self.cache_used.load(std::sync::atomic::Ordering::Relaxed);
        used < self.cache_bytes() / 10 * 9
    }
}

/// Remove `work`, a read ahead's directory, once the tools it was taken
/// over from are gone: killed, they may still be writing into it for a
/// moment (tesseract's runs end as their tasks do). Removed again until
/// it stays gone, a failure past that logged.
async fn remove_work(work: &Path) {
    const TRIES: u32 = 20;
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(100);
    for _ in 0..TRIES {
        match tokio::fs::remove_dir_all(work).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                tokio::time::sleep(SETTLE).await;
                continue;
            }
        }
        tokio::time::sleep(SETTLE).await;
        if !tokio::fs::try_exists(work).await.unwrap_or(true) {
            return;
        }
    }
    tracing::warn!(work = %work.display(), "a subtitle read ahead's work directory cannot be removed");
}

/// A read of `text` from the cache: it is used now, so it goes last.
async fn touch(text: &Path) {
    let text = text.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
        let touched = std::fs::File::options()
            .append(true)
            .open(&text)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        touched
    })
    .await;
}

/// Remove the least recently used texts of `dir` (its files; the work
/// directory is not one) until they take at most `limit` bytes. An entry
/// that cannot be read is left alone and logged. The bytes left.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on blocking threads: in spawn_blocking (Subtitles' trimming), or by Subtitles::new, which blocks by design"
)]
fn trim(dir: &Path, limit: u64) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        match entry.metadata() {
            Ok(meta) if meta.is_file() => files.push((
                meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                meta.len(),
                entry.path(),
            )),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(path = %entry.path().display(), error = %e, "a subtitle text cannot be read");
            }
        }
    }
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= limit {
        return total;
    }
    files.sort();
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => total = total.saturating_sub(len),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot remove a subtitle text")
            }
        }
    }
    total
}

/// The track as it is now, for its name in the cache: the file (path,
/// size, modification time), the track, and how it is made (the OCR
/// language). A file replaced by a new rip is made again; so is a
/// subtitle file beside it that was edited, which is named as it is now
/// too. Stamped once for every format's name ([`Stamped::key`]).
struct Stamped(Vec<String>);

impl Stamped {
    async fn of(source: &TextSource<'_>, how: &How) -> std::io::Result<Self> {
        let (size, modified) = crate::files::stamp(source.path).await?;
        let track = match &source.stream.source {
            SubtitleSource::Embedded { index } => format!("stream {index}"),
            SubtitleSource::External { path } => {
                let (size, modified) = crate::files::stamp(path).await?;
                format!("file {} {size} {modified}", path.display())
            }
        };
        Ok(Self(vec![
            source.path.display().to_string(),
            size.to_string(),
            modified.to_string(),
            track,
            match how {
                How::Ocr { language } => format!("ocr {language}"),
                How::Convert => "convert".to_owned(),
            },
        ]))
    }

    /// The track's name in the cache as `to`.
    fn key(&self, to: SubtitleFormat) -> String {
        let mut parts = self.0.clone();
        parts.push(extension(to).to_owned());
        crate::files::hash_parts(&parts).to_hex().to_string()
    }
}

/// Where a track's text is kept ([`Subtitles::place`]).
struct Place {
    key: String,
    text: PathBuf,
    /// The other format's, for a track read with OCR: one read makes both.
    other: Option<PathBuf>,
}

/// Whether `text` is in the cache, and `other`, the other format a read
/// with OCR makes, too. One alone is read again: a cache from before one
/// read made both, or a trim that took one, would leave an HLS play to
/// run OCR itself.
async fn cached(text: &Path, other: Option<&Path>) -> bool {
    let exists = |path: &Path| tokio::fs::try_exists(path.to_owned());
    let other = match other {
        Some(other) => exists(other).await.unwrap_or(false),
        None => true,
    };
    other && exists(text).await.unwrap_or(false)
}

fn extension(format: SubtitleFormat) -> &'static str {
    match format {
        SubtitleFormat::WebVtt => "vtt",
        _ => "srt",
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::time::Duration;

    use spoolframe_media::sandbox::Tool;
    use spoolframe_types::SubtitleRole;

    use super::*;

    /// A person who chose nothing for picture subtitles, as a row from
    /// before 0.20 reads (`store::tracks`'
    /// `a_stored_text_choice_is_left_to_the_servers_mode`), gets the
    /// server's mode: by default, pictures where the device draws them,
    /// not always text.
    #[test]
    fn no_choice_of_picture_subtitles_is_the_servers_mode() {
        assert_eq!(
            OcrMode::IfNotSupported.preference(None),
            BitmapPreference::IfNotSupported
        );
    }

    /// A stand-in ffmpeg, in `bin`, that marks itself running in `dir`
    /// for `secs`, then writes its output (its last argument).
    /// Past its limit the cache lets the least recently used texts go,
    /// and a read moves a text to now (review 2026-10-11 M15).
    #[tokio::test]
    async fn the_text_cache_keeps_the_most_recently_used_under_its_limit() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-trim").await;
        std::fs::create_dir(dir.path().join("work")).unwrap();
        let at = |secs: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        for (name, secs) in [("a.vtt", 10), ("b.vtt", 20), ("c.vtt", 30)] {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![0u8; 100]).unwrap();
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(at(secs))
                .unwrap();
        }
        assert_eq!(trim(dir.path(), 250), 200);
        let left = |name: &str| dir.path().join(name).exists();
        assert!(!left("a.vtt"), "the oldest goes");
        assert!(left("b.vtt") && left("c.vtt"));
        assert!(dir.path().join("work").is_dir());
        trim(dir.path(), 1000);
        assert!(left("b.vtt"), "under the limit nothing goes");
    }

    /// The background asks for room before every track, cached or not:
    /// the answer is the count kept from the start and the last write,
    /// not a scan of the whole cache each time (O(N²) over a walk). A
    /// text put there behind the server's back is not seen until then.
    #[tokio::test]
    async fn room_for_the_background_is_counted_not_scanned_each_time() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-room").await;
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("a.srt"), vec![0u8; 100]).unwrap();
        let subtitles = Subtitles::new(
            Ocr::new(Tool::unconfined("/nonexistent/tesseract"), ["eng".into()]),
            Tool::unconfined("/nonexistent/ffmpeg"),
            Tool::unconfined("/nonexistent/ffprobe"),
            Tool::unconfined("/nonexistent/decoder"),
            &OcrSettings {
                mode: OcrMode::Always,
                threads: 1,
                cache_bytes: 1000,
                cache_dir: cache.clone(),
            },
        )
        .unwrap();
        assert!(subtitles.room_for_background());
        std::fs::write(cache.join("b.srt"), vec![0u8; 900]).unwrap();
        assert!(subtitles.room_for_background(), "scanned the cache again");
        subtitles.set_cache_bytes(100);
        assert!(!subtitles.room_for_background(), "the kept count is used");
    }

    fn slow_ffmpeg(bin: &Path, dir: &Path, secs: &str) -> PathBuf {
        let script = bin.join("ffmpeg");
        crate::test_support::write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor out; do :; done\nmark='{}'/running.$$\n: > \"$mark\"\nsleep {secs}\n\
                 printf 'WEBVTT\\n\\n' > \"$out\"\nrm \"$mark\"\n",
                dir.display()
            ),
        );
        script
    }

    /// Subtitles converted by `slow_ffmpeg(secs)`, a film, and where the
    /// stand-in marks itself running.
    async fn converting(
        test: &str,
        secs: &str,
    ) -> (
        spoolframe_test_dir::TestDir,
        Arc<Subtitles>,
        PathBuf,
        PathBuf,
    ) {
        let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-subtitles-{test}")).await;
        let dir = tmp.as_ref().to_path_buf();
        let (bin, marks) = (dir.join("bin"), dir.join("marks"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&marks).unwrap();
        let subtitles = Arc::new(
            Subtitles::new(
                Ocr::disabled(),
                Tool::unconfined(slow_ffmpeg(&bin, &marks, secs)),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &OcrSettings {
                    mode: OcrMode::Never,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.join("cache"),
                },
            )
            .unwrap(),
        );
        let film = dir.join("Film.mkv");
        std::fs::write(&film, b"a film").unwrap();
        (tmp, subtitles, film, marks)
    }

    /// The text of a PGS file beside `film`, read with OCR in English by
    /// `subtitles`, once it is made or has failed.
    async fn read_pgs(subtitles: &Arc<Subtitles>, film: &Path) -> TextState {
        let sup = film.with_file_name("Film.en.sup");
        // Once: written again it would be another file to the cache.
        if !sup.exists() {
            std::fs::write(&sup, b"PG").unwrap();
        }
        let stream = SubtitleStream {
            source: SubtitleSource::External { path: sup },
            codec: "hdmv_pgs_subtitle".into(),
            kind: SubtitleKind::Bitmap,
            language: Some("eng".into()),
            title: None,
            forced: false,
            default: false,
            role: SubtitleRole::Full,
        };
        let mut state = subtitles
            .text(TextSource {
                path: film,
                stream: &stream,
                to: SubtitleFormat::Srt,
            })
            .await;
        tokio::time::timeout(Duration::from_secs(20), state.wait_for(TextState::finished))
            .await
            .expect("made or failed in time")
            .unwrap()
            .clone()
    }

    /// Subtitles whose decoder is a stand-in script, `script`, in `dir`;
    /// tesseract is never reached.
    fn decoding_with(dir: &Path, script: &str) -> Arc<Subtitles> {
        let decoder = dir.join("decoder");
        crate::test_support::write_script(&decoder, script);
        Arc::new(
            Subtitles::new(
                Ocr::new(Tool::unconfined("/nonexistent/tesseract"), ["eng".into()]),
                Tool::unconfined("/nonexistent/ffmpeg"),
                Tool::unconfined("/nonexistent/ffprobe"),
                Tool::unconfined(decoder),
                &OcrSettings {
                    mode: OcrMode::Always,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.join("cache"),
                },
            )
            .unwrap(),
        )
    }

    /// A server started in `never` with `decoder` checked late, as
    /// [`Subtitles::with_decoder_check`] says.
    fn checked_late(dir: &Path, decoder: &Path, required: bool) -> Subtitles {
        Subtitles::new(
            Ocr::new(Tool::unconfined("/nonexistent/tesseract"), ["eng".into()]),
            Tool::unconfined("/nonexistent/ffmpeg"),
            Tool::unconfined("/nonexistent/ffprobe"),
            Tool::unconfined(decoder),
            &OcrSettings {
                mode: OcrMode::Never,
                threads: 1,
                cache_bytes: 2048 << 20,
                cache_dir: dir.join("cache"),
            },
        )
        .unwrap()
        .with_decoder_check(dir.join("check"), dir.join("state"), required)
    }

    async fn check_ends(subtitles: &Subtitles) -> Result<String, String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(outcome) = subtitles.decoder_checked() {
                return outcome;
            }
            assert!(std::time::Instant::now() < deadline, "the check never ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A server started in `never` skipped the decoder's check: switched
    /// live away from it, the check runs then, once. Under a required
    /// sandbox a decoder that fails it puts the mode back to `never`;
    /// otherwise the failure is only logged.
    #[tokio::test]
    async fn the_decoder_is_checked_when_never_is_left_live() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-late-check").await;
        let dir = tmp.as_ref();
        let decoder = dir.join("decoder");
        let runs = dir.join("runs");
        crate::test_support::write_script(
            &decoder,
            // Slow, as a real check's run is: the mode is looked at
            // while it runs.
            &format!(
                "#!/bin/sh\necho run >> '{}'\nsleep 0.5\nexit 1\n",
                runs.display()
            ),
        );
        let subtitles = checked_late(dir, &decoder, true);
        assert_eq!(subtitles.decoder_checked(), None);
        subtitles.set_mode(OcrMode::Never);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!runs.exists(), "checked while still never");
        subtitles.set_mode(OcrMode::Always);
        // Under a required sandbox nothing is read before it passed.
        assert_eq!(subtitles.mode(), OcrMode::Never);
        assert!(subtitles.ocr().languages().is_empty());
        assert!(check_ends(&subtitles).await.is_err());
        assert_eq!(subtitles.mode(), OcrMode::Never);
        let ran = std::fs::read_to_string(&runs).unwrap().lines().count();
        // Set again, as any settings change does: refused stays refused.
        subtitles.set_mode(OcrMode::Always);
        subtitles.set_mode(OcrMode::IfNotSupported);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(subtitles.mode(), OcrMode::Never);
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), ran);

        let lenient = checked_late(&dir.join("lenient"), &decoder, false);
        lenient.set_mode(OcrMode::IfNotSupported);
        assert!(check_ends(&lenient).await.is_err());
        assert_eq!(lenient.mode(), OcrMode::IfNotSupported);
    }

    /// Finding 45: a decoder that panics (a parser bug a crafted file
    /// found) ends its child, and the track fails with its message; the
    /// server goes on, and the next request is answered.
    #[tokio::test]
    async fn a_decoder_that_panics_fails_the_track_not_the_server() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-panic").await;
        let dir = tmp.as_ref();
        let subtitles = decoding_with(
            dir,
            "#!/bin/sh
echo \"thread 'main' panicked at crates/x.rs:1:1:\" >&2
             echo 'index out of bounds' >&2
exit 101
",
        );
        let film = dir.join("Film.mkv");
        std::fs::write(&film, b"a film").unwrap();
        match read_pgs(&subtitles, &film).await {
            TextState::Failed(reason) => {
                assert!(reason.contains("index out of bounds"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(subtitles.ocr_counts().failed, 1);
    }

    /// A track that failed is not made again: asked a second time, its
    /// reason comes back at once and the decoder does not run. Review
    /// 2026-10-11 M14.
    #[tokio::test]
    async fn a_track_that_failed_is_not_made_again() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-failed-once").await;
        let dir = tmp.as_ref();
        let runs = dir.join("runs");
        let subtitles = decoding_with(
            dir,
            &format!(
                "#!/bin/sh
echo run >> '{}'
echo 'not a subtitle stream' >&2
exit 1
",
                runs.display()
            ),
        );
        let film = dir.join("Film.mkv");
        std::fs::write(&film, b"a film").unwrap();
        let first = read_pgs(&subtitles, &film).await;
        let second = read_pgs(&subtitles, &film).await;
        assert!(matches!(first, TextState::Failed(_)), "{first:?}");
        assert_eq!(first, second);
        let ran = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(ran.lines().count(), 1, "the decoder ran again");
    }

    /// One killed (past its memory limit, say) fails the same way.
    #[tokio::test]
    async fn a_decoder_that_is_killed_fails_the_track() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-killed").await;
        let dir = tmp.as_ref();
        let subtitles = decoding_with(
            dir,
            "#!/bin/sh
kill -KILL $$
",
        );
        let film = dir.join("Film.mkv");
        std::fs::write(&film, b"a film").unwrap();
        match read_pgs(&subtitles, &film).await {
            TextState::Failed(reason) => assert!(reason.contains("signal 9"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    /// The text of the `n`th subtitle file beside `film`, asked for.
    async fn ask(subtitles: &Arc<Subtitles>, film: &Path, n: usize) -> watch::Receiver<TextState> {
        let srt = film.with_file_name(format!("Film.{n}.srt"));
        std::fs::write(&srt, format!("{n}")).unwrap();
        let stream = sidecar(srt);
        subtitles
            .text(TextSource {
                path: film,
                stream: &stream,
                to: SubtitleFormat::WebVtt,
            })
            .await
    }

    fn sidecar(path: PathBuf) -> SubtitleStream {
        SubtitleStream {
            source: SubtitleSource::External { path },
            codec: "subrip".into(),
            kind: SubtitleKind::Text,
            language: None,
            title: None,
            forced: false,
            default: false,
            role: SubtitleRole::Full,
        }
    }

    /// PX-09 finding 15 (B-8): a consumer asking for many text tracks at
    /// once started an ffmpeg for each. At most [`MAX_CONVERSIONS`] run
    /// at a time; the rest wait their turn, and all are made.
    #[tokio::test]
    async fn text_conversions_run_a_few_at_a_time() {
        let (_tmp, subtitles, film, marks) = converting("converting", "0.5").await;
        let mut states = Vec::new();
        for n in 0..8 {
            states.push(ask(&subtitles, &film, n).await);
        }
        let mut most = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !states.iter().all(|s| s.borrow().finished()) {
            most = most.max(std::fs::read_dir(&marks).unwrap().count());
            assert!(std::time::Instant::now() < deadline, "not all made");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(most <= MAX_CONVERSIONS, "{most} ran at once");
        assert!(
            states
                .iter()
                .all(|s| matches!(*s.borrow(), TextState::Ready(_)))
        );
    }

    /// Embedded text track `index` of a film.
    fn embedded(index: u32) -> SubtitleStream {
        SubtitleStream {
            source: SubtitleSource::Embedded { index },
            codec: "ass".into(),
            kind: SubtitleKind::Text,
            language: Some("eng".into()),
            title: None,
            forced: false,
            default: false,
            role: SubtitleRole::Full,
        }
    }

    /// Embedded track `index` of `film`, as WebVTT.
    fn of<'a>(film: &'a Path, stream: &'a SubtitleStream) -> TextSource<'a> {
        TextSource {
            path: film,
            stream,
            to: SubtitleFormat::WebVtt,
        }
    }

    /// Wait until `done` holds, polling, failing as `what` past 10 s.
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The stand-in runs marked running now.
    fn running(marks: &Path) -> usize {
        std::fs::read_dir(marks)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("running."))
            .count()
    }

    /// The streams the stand-in ffmpeg was run for, in order.
    fn streams_run(marks: &Path) -> Vec<String> {
        std::fs::read_to_string(marks.join("runs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                l.split_whitespace()
                    .skip_while(|a| *a != "-map")
                    .nth(1)
                    .map(str::to_owned)
            })
            .collect()
    }

    /// How many times the stand-in ffmpeg ran, by the marks it leaves.
    fn runs(marks: &Path) -> usize {
        std::fs::read_to_string(marks.join("runs"))
            .map(|r| r.lines().count())
            .unwrap_or(0)
    }

    /// Subtitles converted by a stand-in ffmpeg that takes `secs`, counts
    /// its runs and marks itself running, as [`converting`]'s does. While
    /// a `hold` file is in the marks, a run does not end.
    async fn counting(
        test: &str,
        secs: &str,
    ) -> (
        spoolframe_test_dir::TestDir,
        Arc<Subtitles>,
        PathBuf,
        PathBuf,
    ) {
        let (tmp, _, film, marks) = converting(test, secs).await;
        let dir = tmp.as_ref().to_path_buf();
        let script = dir.join("bin").join("counting-ffmpeg");
        crate::test_support::write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor out; do :; done\necho \"run $*\" >> '{marks}/runs'\n\
                 if [ -e '{marks}/fail-once' ]; then rm '{marks}/fail-once'; \
                 echo 'cannot read the track' >&2; exit 1; fi\n\
                 mark='{marks}'/running.$$\n: > \"$mark\"\nsleep {secs}\n\
                 while [ -e '{marks}/hold' ]; do sleep 0.02; done\n\
                 printf 'WEBVTT\\n\\n' > \"$out\"\nrm \"$mark\"\necho done >> '{marks}/done'\n",
                marks = marks.display()
            ),
        );
        let subtitles = Arc::new(
            Subtitles::new(
                Ocr::disabled(),
                Tool::unconfined(script),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &OcrSettings {
                    mode: OcrMode::Never,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.join("cache2"),
                },
            )
            .unwrap(),
        );
        (tmp, subtitles, film, marks)
    }

    /// Wait until `done` tracks were read ahead.
    async fn read_ahead_done(subtitles: &Subtitles, done: u64) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while subtitles.ahead_counts().done < done {
            assert!(
                std::time::Instant::now() < deadline,
                "not read ahead in time"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The text of `stream` as a playback asks for it, once made.
    async fn asked(subtitles: &Arc<Subtitles>, film: &Path, stream: &SubtitleStream) -> TextState {
        let mut state = subtitles.text(of(film, stream)).await;
        tokio::time::timeout(Duration::from_secs(20), state.wait_for(TextState::finished))
            .await
            .expect("made in time")
            .unwrap()
            .clone()
    }

    /// A track read ahead is in the cache: a playback then has it at
    /// once, and ffmpeg ran once.
    #[tokio::test]
    async fn a_track_read_ahead_is_ready_at_once_for_a_playback() {
        let (_tmp, subtitles, film, marks) = counting("ahead-cached", "0").await;
        let track = embedded(2);
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &track), AheadFor::Details)
                .await,
            ReadAhead::Started
        );
        read_ahead_done(&subtitles, 1).await;
        let state = subtitles.text(of(&film, &track)).await;
        assert!(
            matches!(*state.borrow(), TextState::Ready(_)),
            "{:?}",
            *state.borrow()
        );
        assert_eq!(runs(&marks), 1);
    }

    /// A track in the cache is not read ahead again.
    #[tokio::test]
    async fn a_cached_track_is_not_read_ahead_again() {
        let (_tmp, subtitles, film, marks) = counting("ahead-again", "0").await;
        let track = embedded(2);
        subtitles
            .read_ahead(of(&film, &track), AheadFor::Details)
            .await;
        read_ahead_done(&subtitles, 1).await;
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &track), AheadFor::Details)
                .await,
            ReadAhead::Cached
        );
        assert_eq!(runs(&marks), 1);
    }

    /// Two triggers for one track, the second while the first reads,
    /// make one read.
    #[tokio::test]
    async fn two_triggers_for_one_track_make_one_read() {
        let (_tmp, subtitles, film, marks) = counting("ahead-twice", "0.5").await;
        let track = embedded(2);
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &track), AheadFor::Details)
                .await,
            ReadAhead::Started
        );
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &track), AheadFor::Details)
                .await,
            ReadAhead::Making
        );
        read_ahead_done(&subtitles, 1).await;
        assert_eq!(runs(&marks), 1);
    }

    /// How many runs of the stand-in ffmpeg ran to their end.
    fn finished(marks: &Path) -> usize {
        std::fs::read_to_string(marks.join("done"))
            .map(|r| r.lines().count())
            .unwrap_or(0)
    }

    /// A playback asking for a track being read ahead does not wait on
    /// that read, at the lowest priority: it is stopped, its ffmpeg
    /// killed, and the track read again at the normal priority.
    #[tokio::test]
    async fn a_playback_takes_over_a_running_read_ahead() {
        let (_tmp, subtitles, film, marks) = counting("ahead-running", "2").await;
        let track = embedded(2);
        subtitles
            .read_ahead(of(&film, &track), AheadFor::Details)
            .await;
        until("the read ahead never ran", || running(&marks) == 1).await;
        // Made at the normal priority, after the read ahead would have
        // ended: it never does, killed.
        let state = asked(&subtitles, &film, &track).await;
        assert!(matches!(state, TextState::Ready(_)), "{state:?}");
        assert_eq!(
            (
                runs(&marks),
                finished(&marks),
                subtitles.ahead_counts().done
            ),
            (2, 1, 0),
            "the playback joined the read ahead, or it was not killed"
        );
    }

    /// A read ahead that failed is not tried ahead again for a while,
    /// but a playback asking for the track tries for real.
    #[tokio::test]
    async fn a_failed_read_ahead_does_not_fail_a_playback() {
        let (_tmp, subtitles, film, marks) = counting("ahead-failed", "0").await;
        std::fs::write(marks.join("fail-once"), b"").unwrap();
        let track = embedded(2);
        subtitles
            .read_ahead(of(&film, &track), AheadFor::Details)
            .await;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while subtitles.ahead_counts().failed == 0 {
            assert!(std::time::Instant::now() < deadline, "never failed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &track), AheadFor::Details)
                .await,
            ReadAhead::Skipped,
            "read ahead again at once"
        );
        let state = asked(&subtitles, &film, &track).await;
        assert!(matches!(state, TextState::Ready(_)), "{state:?}");
        assert_eq!(runs(&marks), 2);
    }

    /// One track is read ahead at a time; a playback asking for one still
    /// waiting its turn reads it at once in its place, not after the
    /// other.
    #[tokio::test]
    async fn a_playback_takes_over_a_track_waiting_to_be_read_ahead() {
        let (_tmp, subtitles, film, marks) = counting("ahead-take-over", "0").await;
        // No run ends until the playback's has started.
        std::fs::write(marks.join("hold"), b"").unwrap();
        let (first, second) = (embedded(2), embedded(3));
        // The second is asked for once the first runs: asked for together,
        // the newest is read first, and the second would be running, not
        // waiting, when the playback asks.
        subtitles
            .read_ahead(of(&film, &first), AheadFor::Details)
            .await;
        until("nothing read ahead", || running(&marks) == 1).await;
        assert_eq!(
            subtitles
                .read_ahead(of(&film, &second), AheadFor::Details)
                .await,
            ReadAhead::Started
        );
        assert_eq!(runs(&marks), 1, "two read ahead at once");
        let mut state = subtitles.text(of(&film, &second)).await;
        // Started while the other read ahead is held running, not after.
        until(
            "the playback's track waits for the other read ahead",
            || running(&marks) == 2,
        )
        .await;
        std::fs::remove_file(marks.join("hold")).unwrap();
        tokio::time::timeout(Duration::from_secs(20), state.wait_for(TextState::finished))
            .await
            .expect("made in time")
            .unwrap();
        assert!(matches!(*state.borrow(), TextState::Ready(_)));
        read_ahead_done(&subtitles, 1).await;
        assert_eq!(
            streams_run(&marks),
            ["0:2", "0:3"],
            "the track taken over was read ahead too"
        );
    }

    /// Read aheads never keep a playback out: far more asked for than a
    /// playback's [`MAX_MAKING`], at most [`MAX_AHEAD_QUEUED`] wait, and
    /// a playback's track is made.
    #[tokio::test]
    async fn read_aheads_never_starve_a_playback() {
        let (_tmp, subtitles, film, marks) = counting("ahead-starve", "30").await;
        let tracks: Vec<SubtitleStream> = (0..MAX_MAKING as u32 + 8).map(embedded).collect();
        subtitles
            .read_ahead(of(&film, &tracks[0]), AheadFor::Details)
            .await;
        until("nothing read ahead", || running(&marks) == 1).await;
        let mut started = 0;
        for track in &tracks[1..] {
            if subtitles
                .read_ahead(of(&film, track), AheadFor::Details)
                .await
                == ReadAhead::Started
            {
                started += 1;
            }
        }
        assert_eq!(started, MAX_AHEAD_QUEUED, "one runs, the rest wait");
        let playback = embedded(1000);
        let state = subtitles.text(of(&film, &playback)).await;
        assert!(!state.borrow().finished(), "{:?}", *state.borrow());
        until("the playback's track never started", || {
            running(&marks) == 2
        })
        .await;
    }

    /// A next episode's read ahead goes before details pages', and the
    /// newest of each first.
    #[tokio::test]
    async fn the_next_episode_is_read_ahead_first_then_the_newest() {
        let (_tmp, subtitles, film, marks) = counting("ahead-order", "0.3").await;
        let tracks: Vec<SubtitleStream> = (2..6).map(embedded).collect();
        // 2 runs at once; 3 and 4 are details pages, 5 a next episode.
        subtitles
            .read_ahead(of(&film, &tracks[0]), AheadFor::Details)
            .await;
        until("nothing read ahead", || running(&marks) == 1).await;
        for track in &tracks[1..3] {
            subtitles
                .read_ahead(of(&film, track), AheadFor::Details)
                .await;
        }
        subtitles
            .read_ahead(of(&film, &tracks[3]), AheadFor::NextEpisode)
            .await;
        read_ahead_done(&subtitles, 4).await;
        assert_eq!(streams_run(&marks), ["0:2", "0:5", "0:4", "0:3"]);
    }

    /// Full of details pages, the queue takes a next episode's read ahead
    /// in the oldest one's place, and skips another details page.
    #[tokio::test]
    async fn a_full_queue_takes_a_next_episode_in_a_details_page_s_place() {
        let (_tmp, subtitles, film, marks) = counting("ahead-full", "30").await;
        let tracks: Vec<SubtitleStream> = (2..20).map(embedded).collect();
        subtitles
            .read_ahead(of(&film, &tracks[0]), AheadFor::Details)
            .await;
        until("nothing read ahead", || running(&marks) == 1).await;
        for track in &tracks[1..=MAX_AHEAD_QUEUED] {
            assert_eq!(
                subtitles
                    .read_ahead(of(&film, track), AheadFor::Details)
                    .await,
                ReadAhead::Started
            );
        }
        let more = &tracks[MAX_AHEAD_QUEUED + 1];
        assert_eq!(
            subtitles
                .read_ahead(of(&film, more), AheadFor::Details)
                .await,
            ReadAhead::Full
        );
        let next = &tracks[MAX_AHEAD_QUEUED + 2];
        assert_eq!(
            subtitles
                .read_ahead(of(&film, next), AheadFor::NextEpisode)
                .await,
            ReadAhead::Started
        );
        let queue = subtitles.ahead_queue.lock();
        let streams: Vec<&str> = queue.waiting.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(streams.len(), MAX_AHEAD_QUEUED);
        assert!(
            queue
                .waiting
                .iter()
                .any(|w| w.for_ == AheadFor::NextEpisode),
            "the next episode was not queued"
        );
    }

    /// A run that ends after a playback took its track over leaves the
    /// playback's entry: only an entry's own run removes it. Else a
    /// second playback would start a third run over the same work
    /// directory.
    #[tokio::test]
    async fn a_run_taken_over_leaves_the_playback_s_entry() {
        let (_tmp, subtitles, _film, _marks) = counting("ahead-ended", "0").await;
        let (tx, rx) = watch::channel(TextState::Waiting);
        let (ahead, playback) = (subtitles.making_id(), subtitles.making_id());
        subtitles.making.lock().insert(
            "track".into(),
            Making {
                id: playback,
                state: rx,
                ahead: None,
            },
        );
        assert!(!subtitles.ended(
            "track",
            ahead,
            Some((&tx, TextState::Failed("gone".into())))
        ));
        assert!(subtitles.making.lock().contains_key("track"));
        assert_eq!(
            *tx.borrow(),
            TextState::Waiting,
            "the playback was told the read ahead's end"
        );
        assert!(subtitles.ended("track", playback, None));
        assert!(!subtitles.making.lock().contains_key("track"));
    }

    /// A read ahead's work directory, which its killed tools may still
    /// write into for a moment, is removed until it stays gone.
    #[tokio::test]
    async fn a_read_ahead_s_work_directory_is_removed_once_its_tools_are_gone() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-ahead-work").await;
        let work = tmp.as_ref().join("work").join("key.ahead");
        std::fs::create_dir_all(&work).unwrap();
        // A tool dying: it writes on for 600 ms.
        let writer = {
            let work = work.clone();
            std::thread::spawn(move || {
                let until = std::time::Instant::now() + Duration::from_millis(600);
                let mut n = 0;
                while std::time::Instant::now() < until {
                    let _ = std::fs::create_dir_all(&work);
                    let _ = std::fs::write(work.join(format!("{n}.pgm")), b"P5");
                    n += 1;
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        remove_work(&work).await;
        writer.join().unwrap();
        assert!(!work.exists(), "left behind");
    }

    /// A bitmap track read ahead does not take the OCR turn: a
    /// playback's OCR of another track starts while it runs, rather
    /// than waiting behind work no one waits on.
    #[tokio::test]
    async fn a_playback_s_ocr_does_not_wait_behind_a_read_ahead() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-subtitles-ahead-ocr").await;
        let dir = tmp.as_ref();
        let marks = dir.join("marks");
        std::fs::create_dir_all(&marks).unwrap();
        let subtitles = decoding_with(
            dir,
            &format!(
                "#!/bin/sh\nmark='{}'/running.$$\n: > \"$mark\"\nsleep 2\nrm \"$mark\"\n\
                 echo 'not a subtitle stream' >&2\nexit 1\n",
                marks.display()
            ),
        );
        let film = dir.join("Film.mkv");
        std::fs::write(&film, b"a film").unwrap();
        let pgs = |name: &str| {
            let sup = dir.join(name);
            std::fs::write(&sup, b"PG").unwrap();
            SubtitleStream {
                source: SubtitleSource::External { path: sup },
                codec: "hdmv_pgs_subtitle".into(),
                kind: SubtitleKind::Bitmap,
                language: Some("eng".into()),
                title: None,
                forced: false,
                default: false,
                role: SubtitleRole::Full,
            }
        };
        let (ahead, played) = (pgs("Film.a.sup"), pgs("Film.b.sup"));
        let source = |stream| TextSource {
            path: &film,
            stream,
            to: SubtitleFormat::Srt,
        };
        assert_eq!(
            subtitles
                .read_ahead(source(&ahead), AheadFor::Details)
                .await,
            ReadAhead::Started
        );
        until("nothing read ahead", || running(&marks) == 1).await;
        assert_eq!(
            subtitles.ocr_counts().queued,
            0,
            "a read ahead counted in the playbacks' OCR queue"
        );
        let _state = subtitles.text(source(&played)).await;
        // While the read ahead's decoder runs (2 s), not after.
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while running(&marks) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the playback's OCR waited for the read ahead"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(subtitles.ocr_counts().queued, 1);
    }

    /// Nor do they queue without end: past [`MAX_MAKING`] tracks being
    /// made or waiting, one more is refused for now, not queued.
    #[tokio::test]
    async fn past_a_limit_more_subtitles_are_refused_for_now() {
        let (_tmp, subtitles, film, _marks) = converting("too-many", "30").await;
        for n in 0..MAX_MAKING {
            let state = ask(&subtitles, &film, n).await;
            assert!(!state.borrow().finished(), "{n}: {:?}", *state.borrow());
        }
        let refused = ask(&subtitles, &film, MAX_MAKING).await;
        assert!(
            matches!(&*refused.borrow(), TextState::Failed(reason) if reason.contains("try again")),
            "{:?}",
            *refused.borrow()
        );
    }
}
