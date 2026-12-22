//! Downloads for offline viewing (PX-38): the file a device fetches, made
//! from a media file and, where the device needs it, PX-37's copy.
//!
//! A download is asked for ([`Downloads::prepare`]) by a user, for a
//! media file, a source (original quality or a profile), its tracks and
//! the device class; [`plan`] says how its file is written. The file is
//! named by its **content key**: a hash of all it is made of (the media
//! file as it is now, the tracks, the container, how each subtitle is
//! carried, and the ids of the stored tracks it reads, as a track remade
//! from a GPU encoder may not be the same bytes). Two users' same request
//! is one file; a remade track is a new file with a new SHA-256, so a
//! device starts over rather than resuming into another file.
//!
//! The ids are kept in the database (migration 0040), so a restart does
//! not write a ready file again. A download is `Waiting` (for its copy,
//! for room in the area, or for a place in the budget), `Converting` (its
//! copy, or its subtitles read as text, being made), `Writing`, then
//! `Ready` with its size and SHA-256, or `Failed`; preparing it again
//! tries again. Sent as it is, the file is the media file itself, hashed
//! once (and remembered by its path and stamp).
//!
//! The area (`downloads.dir`, within `downloads.max_size_mb`): each file
//! is written as `making/<key>/<key>.part` and renamed `<key>.mp4` or
//! `<key>.mkv`. Over the limit a new file waits until another goes. A
//! file being read is never removed; one goes once every download of it
//! is cancelled, or a day after it was last read (by the store's clock).
//! `making/` is emptied at start, and what a stopped server was preparing
//! fails.
//!
//! The pool is always here, whatever `optimized.binge_ahead` says (the
//! user's decision, 2026-10-20).
//!
//! A track is downloaded the same way (PX-51, [`Downloads::prepare_music`]):
//! [`music`] says how its file is written, and the pool's copy for its
//! class and quality converts its one audio track. What an artist, a
//! playlist or Liked a device follows holds is [`followed`]'s.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast, watch};

use spoolframe_media::{MediaDescriptor, SubtitleSource, codecs};
use spoolframe_protocol::downloads::{
    DownloadEstimate, DownloadFailure, DownloadReadiness, DownloadSource,
};
use spoolframe_types::{BitmapPreference, ClientCapabilities, Container, MediaId};

use crate::encode::job::{JobError, Jobs, Load, remove_file, stopped};
use crate::optimized::mux::{DefaultSubtitle, MuxFormat, MuxPicks};
use crate::optimized::{CopyFiles, Pool};
use crate::principal::Principal;
pub use crate::store::downloads::FailureCause;
use crate::store::downloads::{DownloadCap, DownloadRow, NewDownload, Of, StoredState};
use crate::store::ids::OptimizedCopyId;
use crate::store::optimized::{CopyState, NewCopy};
use crate::store::{Store, StoreError};
use crate::subtitle_sync::SubtitleTimings;
use crate::subtitles::{Subtitles, TextSource, TextState};

pub mod addon;
pub mod followed;
pub mod music;
pub mod plan;
mod write;

use music::{MusicFormat, MusicQuality};
use plan::{Decision, PlanError, Source, Subtitle, Tracks};
use write::{Run, RunError, SubtitleFile};

use crate::store::downloads::KEPT_AFTER_READ;

/// How often the area looks for files to remove besides when a download
/// is cancelled or the last read of a file it kept ends.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

/// A SHA-256 being made, or made, once for everyone who asks.
type Hashing = Arc<tokio::sync::OnceCell<String>>;

/// The most hashes of files sent as they are kept in memory; a ready
/// download's row keeps its own.
const MAX_HASHES: usize = 16;

/// How stale a download's last read may be before a read writes it
/// again: a film is read in many chunks, and a day's keep needs no
/// closer count.
const READ_NOTED_EVERY: Duration = Duration::from_secs(10 * 60);

/// Whether a read now writes the download's last read, `last`.
fn note_read(last: Option<i64>, now: i64) -> bool {
    last.is_none_or(|last| last + READ_NOTED_EVERY.as_secs() as i64 <= now)
}

/// The bytes of `media`, the file a download is made from.
/// The bytes `rate` (bit/s) comes to over `length`; `None` past `u64`.
fn bytes_at(rate: u64, length: Duration) -> Option<u64> {
    u64::try_from(u128::from(rate) * length.as_millis() / 1000 / 8).ok()
}

async fn media_size(media: &Path) -> Result<u64, DownloadError> {
    Ok(tokio::fs::metadata(media)
        .await
        .map_err(DownloadError::Media)?
        .len())
}

/// The directory in the area files are written in: emptied at start.
pub const MAKING_DIR: &str = "making";

/// How often a download waiting for its copy looks at it.
const COPY_LOOK: Duration = Duration::from_millis(250);

/// How long a file waiting for room or a place waits with no word.
const WAIT_FALLBACK: Duration = Duration::from_secs(30);

/// What a download that failed because the server stopped says.
const STOPPED: &str = "the server stopped while the download was being prepared: prepare it again";

/// What a download sent as it is says once its media file changed: the
/// file is no longer the one its size and SHA-256 are of.
const MEDIA_CHANGED: &str = "the media file changed since the download was made: prepare it again";

/// Where a download is.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadState {
    /// For its copy's turn, for room in the area, or for a place.
    Waiting,
    /// Its copy (or its subtitles' text) is being made: of it, 0 to 1,
    /// and how long it has yet to go, once known.
    Converting {
        progress: Option<f64>,
        eta: Option<Duration>,
    },
    /// Its file is being written: of the film, 0 to 1, once known.
    Writing { progress: Option<f64> },
    /// Its file is whole: `size` bytes, with this SHA-256 (hex).
    Ready { size: u64, sha256: String },
    /// It could not be made, for `reason`, of `cause`; preparing it again
    /// tries again.
    Failed { reason: String, cause: FailureCause },
}

impl DownloadState {
    fn of(stored: &StoredState) -> Self {
        match stored {
            StoredState::Waiting => Self::Waiting,
            StoredState::Converting => Self::Converting {
                progress: None,
                eta: None,
            },
            StoredState::Writing => Self::Writing { progress: None },
            StoredState::Ready {
                size_bytes, sha256, ..
            } => Self::Ready {
                size: *size_bytes,
                sha256: sha256.clone(),
            },
            StoredState::Failed { reason, cause } => Self::Failed {
                reason: reason.clone(),
                cause: *cause,
            },
        }
    }

    /// As the wire says it (PX-38's `DownloadState`).
    pub fn to_wire(&self) -> spoolframe_protocol::downloads::DownloadState {
        use spoolframe_protocol::downloads::DownloadState as Wire;
        let percent = |p: &Option<f64>| p.map(|p| (p.clamp(0.0, 1.0) * 100.0) as u8);
        match self {
            Self::Waiting => Wire::Waiting,
            Self::Converting { progress, eta } => Wire::Converting {
                done_percent: percent(progress),
                eta_secs: eta.map(|eta| eta.as_secs()),
            },
            Self::Writing { progress } => Wire::Writing {
                done_percent: percent(progress),
            },
            Self::Ready { size, sha256 } => Wire::Ready {
                size: *size,
                sha256: sha256.clone(),
            },
            Self::Failed { reason, cause } => Wire::Failed {
                reason: reason.clone(),
                cause: match cause {
                    FailureCause::ServerStoppedConverting => {
                        DownloadFailure::ServerStoppedConverting
                    }
                    FailureCause::SourceMissing => DownloadFailure::SourceMissing,
                    FailureCause::NoLongerAvailable => DownloadFailure::NoLongerAvailable,
                    FailureCause::Other => DownloadFailure::Other,
                },
            },
        }
    }

    /// As the wire says it, back (P8-07): what a paired server told of its
    /// download, for this server's own news. `None` for a state this build
    /// does not know.
    pub fn from_wire(wire: &spoolframe_protocol::downloads::DownloadState) -> Option<Self> {
        use spoolframe_protocol::downloads::DownloadState as Wire;
        let progress = |p: &Option<u8>| p.map(|p| f64::from(p.min(100)) / 100.0);
        Some(match wire {
            Wire::Waiting => Self::Waiting,
            Wire::Converting {
                done_percent,
                eta_secs,
            } => Self::Converting {
                progress: progress(done_percent),
                eta: eta_secs.map(Duration::from_secs),
            },
            Wire::Writing { done_percent } => Self::Writing {
                progress: progress(done_percent),
            },
            Wire::Ready { size, sha256 } => Self::Ready {
                size: *size,
                sha256: sha256.clone(),
            },
            Wire::Failed { reason, cause } => Self::Failed {
                reason: reason.clone(),
                cause: match cause {
                    DownloadFailure::ServerStoppedConverting => {
                        FailureCause::ServerStoppedConverting
                    }
                    DownloadFailure::SourceMissing => FailureCause::SourceMissing,
                    DownloadFailure::NoLongerAvailable => FailureCause::NoLongerAvailable,
                    _ => FailureCause::Other,
                },
            },
            _ => return None,
        })
    }

    /// As the database keeps it, ready ones aside.
    fn stored(&self) -> Option<StoredState> {
        match self {
            Self::Waiting => Some(StoredState::Waiting),
            Self::Converting { .. } => Some(StoredState::Converting),
            Self::Writing { .. } => Some(StoredState::Writing),
            Self::Failed { reason, cause } => Some(StoredState::failed(*cause, reason.clone())),
            Self::Ready { .. } => None,
        }
    }
}

/// A download's state changed: for the events to come (PX-38's wire).
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadChange {
    pub id: String,
    /// Whose, as [`Principal`] is stored.
    pub principal: String,
    pub state: DownloadState,
}

/// A download asked for.
#[derive(Debug, Clone)]
pub struct PrepareRequest<'a> {
    pub principal: Principal,
    pub media_id: &'a MediaId,
    pub media: &'a Path,
    /// The file as playback sees it, with the subtitles beside it.
    pub descriptor: &'a MediaDescriptor,
    pub class: DeviceClass,
    /// What the device plays; the class's own when it said nothing.
    pub capabilities: Option<&'a ClientCapabilities>,
    pub source: Source,
    pub tracks: Tracks,
    /// The viewer's PX-13 choice for picture subtitles.
    pub bitmap: BitmapPreference,
    /// The subtitle playback picks for the viewer, by its position in
    /// the descriptor: the one the file marks default, if it carries it.
    pub default_subtitle: Option<u32>,
}

/// A track's download asked for (PX-51).
#[derive(Debug, Clone)]
pub struct MusicRequest<'a> {
    pub principal: Principal,
    pub media_id: &'a MediaId,
    pub media: &'a Path,
    pub descriptor: &'a MediaDescriptor,
    pub class: DeviceClass,
    pub quality: MusicQuality,
}

/// A film's audio track asked for as an add-on
/// (`spoolframe:download-addons`).
#[derive(Debug, Clone)]
pub struct AddonRequest<'a> {
    pub principal: Principal,
    pub media_id: &'a MediaId,
    pub media: &'a Path,
    pub descriptor: &'a MediaDescriptor,
    pub class: DeviceClass,
    /// The track's place in the descriptor's audio.
    pub audio: u32,
}

/// A download prepared.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub id: spoolframe_protocol::DownloadId,
    /// The file it is written as.
    pub content_key: String,
    pub container: Container,
    pub decision: Decision,
    /// The subtitles chosen that are not in the file (by position), and
    /// why: picture subtitles in an Apple file, say.
    pub left_out: Vec<(u32, String)>,
    /// The tracks the file carries.
    pub carried: Carried,
    pub state: DownloadState,
    /// About how many bytes the file will be; `None` when its length is
    /// not known.
    pub expected_size: Option<u64>,
}

/// The tracks a download's file carries, by their position in the file's
/// description, in the file's order after its video.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Carried {
    pub audio: Vec<u32>,
    pub subtitles: Vec<u32>,
    /// What the file is, when not the class's film container: a track's
    /// (PX-51).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<Container>,
}

/// A download as its user may know it.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub state: DownloadState,
    /// The class it is written for; `None` for a request this build does
    /// not read.
    pub class: Option<DeviceClass>,
    /// The tracks it carries; `None` for a row this build cannot read.
    pub carried: Option<Carried>,
    /// About how many bytes the file will be, as it was prepared; `None`
    /// where that was not known, and for a download from before it was
    /// kept.
    pub expected_size: Option<u64>,
    /// The item it is of: what a paired server's download token reaches
    /// (P8-07).
    pub media_id: MediaId,
}

/// A ready download's file, open to read. While it is held the file is
/// not removed. Opening it counts as a read: the file stays another day.
#[derive(Debug)]
pub struct DownloadRead {
    pub file: std::fs::File,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    _reading: Reading,
}

/// A read of content `key` in progress.
#[derive(Debug)]
struct Reading {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for Reading {
    fn drop(&mut self) {
        let wake = self.inner.state.lock().read_ended(&self.key);
        if wake {
            self.inner.sweep_wake.notify_one();
        }
    }
}

/// The most downloads a paired server's users keep here together (G8-01):
/// as many as the download tokens a pair holds at once by default.
pub const MAX_PAIR_DOWNLOADS: u32 = 2_000;

/// Why a download cannot be prepared, read or cancelled.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("no profile is called {0}")]
    NoProfile(String),
    #[error("the media file cannot be read: {0}")]
    Media(std::io::Error),
    /// No such download of this user's.
    #[error("no such download")]
    NotFound,
    #[error("the download is not ready")]
    NotReady,
    #[error("the download's file cannot be opened: {0}")]
    Open(std::io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Why the downloads could not start.
#[derive(Debug, thiserror::Error)]
pub enum DownloadsStartError {
    #[error("cannot prepare {dir}: {source}")]
    Dir {
        dir: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What downloads work with.
#[derive(Debug, Clone)]
pub struct DownloadSources {
    pub store: Store,
    /// The copy pool.
    pub pool: Arc<Pool>,
    pub jobs: Arc<Jobs>,
    /// Picture subtitles read as text.
    pub subtitles: Arc<Subtitles>,
    /// Subtitles beside the file as they are served (PX-03).
    pub timings: Arc<SubtitleTimings>,
}

/// Downloads. Dropping it stops what it writes.
#[derive(Debug)]
pub struct Downloads {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    store: Store,
    pool: Arc<Pool>,
    jobs: Arc<Jobs>,
    subtitles: Arc<Subtitles>,
    timings: Arc<SubtitleTimings>,
    dir: PathBuf,
    making: PathBuf,
    max_size: u64,
    state: Mutex<State>,
    /// A file went: one waiting for room looks again.
    room: Notify,
    /// A file was made, or the last read of one the sweep kept ended:
    /// the sweep looks again.
    sweep_wake: Notify,
    changes: broadcast::Sender<DownloadChange>,
    /// The SHA-256 of files sent as they are, by path and stamp, each
    /// hashed once however many ask at a time; at most [`MAX_HASHES`]
    /// once made.
    hashes: Mutex<HashMap<(PathBuf, String), Hashing>>,
    /// Bytes of download files handed to reads since start.
    sent: std::sync::atomic::AtomicU64,
    /// [`MAX_PAIR_DOWNLOADS`], but in tests.
    pair_downloads: std::sync::atomic::AtomicU32,
    stop: watch::Sender<bool>,
}

#[derive(Debug, Default)]
struct State {
    /// The files being made, by content key.
    making: HashMap<String, Making>,
    /// The files being read, and by how many.
    readers: HashMap<String, usize>,
    /// The files the sweep would have removed but for a read: it looks
    /// again once the last read of one ends, and no other read's end
    /// wakes it (about one per 8 MiB chunk sent).
    held: HashSet<String>,
}

/// A file being made.
#[derive(Debug)]
struct Making {
    state: DownloadState,
    /// What it may grow to, once it is being written: the budget keeps
    /// room for it.
    reserved: u64,
    /// Told when no download wants it any more.
    cancel: watch::Sender<bool>,
    /// When its progress was last told.
    told: Option<(Instant, Option<u32>)>,
    /// Joined by a download after `cancel` was sent: made again, from
    /// the start, once the cancelled run has stopped.
    again: bool,
    /// How many downloads joined it: a release that saw none left
    /// cancels it only if none joined since it looked ([`Seen`]).
    joins: u64,
    /// Which run of it this is: a progress of a run that stopped is not
    /// told.
    run: u32,
}

/// A [`Making`] as a release saw it ([`Making::seen`]): which one, by its
/// cancel's channel, and how many had joined it.
#[derive(Debug)]
struct Seen {
    cancel: watch::Sender<bool>,
    joins: u64,
}

/// What a file is made of, once planned.
#[derive(Debug, Clone)]
struct Job {
    key: String,
    media: PathBuf,
    stamp: String,
    descriptor: MediaDescriptor,
    decision: Decision,
    /// The pool's copy it reads, for a conversion.
    copy: Option<OptimizedCopyId>,
    /// The copy was not ready when the download was asked for: it is
    /// converted for it, and says so however quickly that goes.
    converts: bool,
    writes: Writes,
    picks: MuxPicks,
    /// The subtitles beside the file, by position.
    sidecars: Vec<SubtitleFile>,
    /// The picture subtitles to read as text, by position.
    ocr: Vec<u32>,
}

/// What a file is written as.
#[derive(Debug, Clone, Copy)]
enum Writes {
    /// A film or an episode, with its tracks and subtitles.
    Film(MuxFormat),
    /// A track (PX-51), its tags and cover.
    Track(MusicFormat),
    /// A film's audio track as an add-on (`spoolframe:download-addons`):
    /// the one track `picks.audio` names, with the film's timestamps.
    Addon(MusicFormat),
}

impl Writes {
    /// Every format a file is written as, once each.
    fn all() -> impl Iterator<Item = Self> {
        [MuxFormat::Matroska, MuxFormat::Mp4 { hvc1: false }]
            .map(Self::Film)
            .into_iter()
            .chain(MusicFormat::ALL.map(Self::Track))
    }

    /// The file's extension: what the writer names it with and the sweep
    /// knows it by.
    fn extension(self) -> &'static str {
        match self {
            Self::Film(MuxFormat::Matroska) => "mkv",
            Self::Film(MuxFormat::Mp4 { .. }) => "mp4",
            Self::Track(format) | Self::Addon(format) => format.extension(),
        }
    }
}

/// A download asked for, as [`Downloads::register`] keeps it.
struct Asked<'a> {
    principal: Principal,
    media_id: &'a MediaId,
    /// As the database keeps it ([`RequestKey`], [`MusicKey`]).
    request: String,
    container: Container,
    left_out: Vec<(u32, String)>,
    carried: Carried,
    expected_size: Option<u64>,
}

/// What [`Downloads::prepare_one_audio`] registers.
struct OneAudio<'a> {
    tag: &'static str,
    principal: Principal,
    media_id: &'a MediaId,
    media: &'a Path,
    descriptor: &'a MediaDescriptor,
    class: DeviceClass,
    stamp: String,
    /// What tells this request from another of the same media in the job's key.
    kind: String,
    /// The planned file format, as the job's key says it.
    format: String,
    decision: Decision,
    request_text: String,
    container: Container,
    writes: Writes,
    audio: u32,
    expected_size: Option<u64>,
}

/// The request as the database keeps it: the same one is the same id.
#[derive(Serialize)]
struct RequestKey<'a> {
    class: &'static str,
    source: &'a Source,
    tracks: &'a Tracks,
}

/// A track's request as the database keeps it (PX-51).
#[derive(Serialize)]
struct MusicKey {
    class: &'static str,
    music: MusicQuality,
}

/// An audio add-on's request as the database keeps it: never the same as
/// a film's, so it is a download of its own.
#[derive(Serialize)]
struct AddonKey {
    class: &'static str,
    addon_audio: u32,
}

impl Downloads {
    /// Downloads over `settings.dir`: what a stopped server was writing is
    /// removed and its downloads fail, a ready file that is gone fails,
    /// and a file no download names, or kept a day past its last read, is
    /// removed.
    pub async fn start(
        sources: DownloadSources,
        settings: &DownloadSettings,
    ) -> Result<Self, DownloadsStartError> {
        let dir = settings.dir.clone();
        let making = dir.join(MAKING_DIR);
        let store = sources.store;
        if claim(&store, &dir, &making).await? {
            tracing::info!(dir = %making.display(), "removed the download files a stopped server was writing");
        }
        let failed = store
            .fail_unfinished_downloads(STOPPED, FailureCause::ServerStoppedConverting)
            .await?;
        if failed > 0 {
            tracing::info!(
                downloads = failed,
                "downloads a stopped server was preparing failed"
            );
        }
        for row in store.downloads().await? {
            let StoredState::Ready { file, .. } = &row.state else {
                continue;
            };
            let file = Path::new(file);
            // Outside the area, the file is the media file itself.
            let as_is = !file.starts_with(&dir);
            let (cause, why) = if !exists(file).await {
                let cause = if as_is {
                    FailureCause::SourceMissing
                } else {
                    FailureCause::Other
                };
                (cause, "its file is gone: prepare it again")
            } else if as_is && !unchanged(file, &row.stamp).await {
                (FailureCause::SourceMissing, MEDIA_CHANGED)
            } else {
                continue;
            };
            tracing::warn!(
                download = %row.id,
                why,
                "a ready download is no longer ready"
            );
            store
                .set_download_state(Of::Id(&row.id), &StoredState::failed(cause, why))
                .await?;
        }
        let inner = Arc::new(Inner {
            store,
            pool: sources.pool,
            jobs: sources.jobs,
            subtitles: sources.subtitles,
            timings: sources.timings,
            dir,
            making,
            max_size: settings.max_size_bytes,
            state: Mutex::default(),
            room: Notify::new(),
            sweep_wake: Notify::new(),
            changes: broadcast::Sender::new(256),
            hashes: Mutex::default(),
            sent: Default::default(),
            pair_downloads: std::sync::atomic::AtomicU32::new(MAX_PAIR_DOWNLOADS),
            stop: watch::Sender::new(false),
        });
        inner.sweep().await?;
        tokio::spawn(inner.clone().sweep_every(SWEEP_EVERY));
        Ok(Self { inner })
    }

    /// The copy pool a download's conversion is made in.
    pub fn pool(&self) -> &Arc<Pool> {
        &self.inner.pool
    }

    /// The area's directory.
    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// `bytes` of a download's file are on their way to a device.
    pub fn sending(&self, bytes: u64) {
        self.inner
            .sent
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many bytes of download files reads were sent since start: what
    /// shows a transfer broken off went on from where it stopped.
    pub fn sent(&self) -> u64 {
        self.inner.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Every download's state change from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadChange> {
        self.inner.changes.subscribe()
    }

    /// Prepare `request`: its id (the same as before for the same user
    /// and request) and its state now. A ready file of the same content,
    /// whoever asked for it, is ready at once; one being made is joined;
    /// else it is made, from now, in the background. One that failed is
    /// tried again.
    pub async fn prepare(&self, request: PrepareRequest<'_>) -> Result<Prepared, DownloadError> {
        let inner = &self.inner;
        let descriptor = request.descriptor;
        let tracks = request.tracks.normalized();
        let class = request.class;
        let default_caps;
        let caps = match request.capabilities {
            Some(caps) => caps,
            None => {
                default_caps = class.capabilities();
                &default_caps
            }
        };
        let decision = match &request.source {
            Source::Original => plan::original(descriptor, class, caps, &tracks)?,
            Source::Profile(name) => {
                let profile = inner
                    .store
                    .optimized_profile(name)
                    .await?
                    .ok_or_else(|| DownloadError::NoProfile(name.clone()))?;
                plan::profile(descriptor, &profile, caps, &tracks)?
            }
        };
        let stamp = crate::files::stamp_text(request.media)
            .await
            .map_err(DownloadError::Media)?;
        let audio = tracks.audio(descriptor);
        let ways = plan::subtitles(
            descriptor,
            class,
            &tracks.subtitles(descriptor),
            request.bitmap,
            inner.subtitles.ocr(),
        );
        let decision = plan::settled(decision, &ways);
        // As `DownloadOptions` estimates it, with every track.
        let expected_size = plan::estimate(
            descriptor,
            media_size(request.media).await?,
            plan::video_rate(descriptor, &decision),
        );
        let mut left_out = Vec::new();
        let mut written = Vec::new();
        let mut ocr = Vec::new();
        let mut sidecars = Vec::new();
        let mut parts = vec![
            "download:1".to_owned(),
            request.media.display().to_string(),
            stamp.clone(),
            class.as_str().to_owned(),
            format!("{decision:?}"),
            format!("audio:{audio:?}"),
        ];
        for (position, way) in &ways {
            match way {
                Subtitle::LeftOut(why) => {
                    left_out.push((*position, why.clone()));
                    continue;
                }
                Subtitle::ReadAsText => ocr.push(*position),
                Subtitle::Written => {}
            }
            written.push(*position);
            let stream = &descriptor.subtitles[*position as usize];
            let mut part = format!("subtitle:{position}:{way:?}");
            if let SubtitleSource::External { path } = &stream.source {
                // As it is served now (PX-03): its timing is in the file.
                let served = inner.timings.resolve(path).await;
                let served_stamp = crate::files::stamp_text(&served)
                    .await
                    .map_err(DownloadError::Media)?;
                part.push_str(&format!(":{}:{served_stamp}", served.display()));
                if *way == Subtitle::Written {
                    sidecars.push(SubtitleFile {
                        position: *position,
                        own: inner.jobs.is_own_subtitle(&served),
                        vobsub: codecs::subtitle_format(&stream.codec)
                            == spoolframe_types::SubtitleFormat::VobSub,
                        path: served,
                    });
                }
            }
            parts.push(part);
        }
        if !left_out.is_empty() {
            tracing::info!(media = %request.media.display(), left_out = ?left_out, "subtitles left out of a download");
        }
        let (copy, converts) = self
            .copy_for(
                request.media_id,
                request.media,
                &stamp,
                &decision,
                &mut parts,
            )
            .await?;
        let format = match class {
            DeviceClass::Linux => MuxFormat::Matroska,
            DeviceClass::Apple => {
                let codec = match &decision {
                    Decision::Convert { video, .. } if !video.copied => video.codec,
                    _ => descriptor
                        .video
                        .as_ref()
                        .map_or(spoolframe_types::VideoCodec::Unknown, |v| {
                            codecs::video_codec(&v.codec)
                        }),
                };
                MuxFormat::Mp4 {
                    hvc1: codec == spoolframe_types::VideoCodec::Hevc,
                }
            }
        };
        // The viewer's pick is the file's default: two users who pick
        // differently get two files.
        let default_subtitle = request
            .default_subtitle
            .filter(|position| written.contains(position));
        if let Some(position) = default_subtitle {
            parts.push(format!("default-subtitle:{position}"));
        }
        let content_key = crate::files::hash_parts(&parts).to_hex().to_string();
        let carried = Carried {
            audio: audio.clone(),
            subtitles: written.clone(),
            container: None,
        };
        let request_text = serde_json::to_string(&RequestKey {
            class: class.as_str(),
            source: &request.source,
            tracks: &tracks,
        })
        .expect("a request is JSON");
        let job = Job {
            key: content_key,
            media: request.media.to_path_buf(),
            stamp,
            descriptor: descriptor.clone(),
            decision: decision.clone(),
            copy,
            converts,
            writes: Writes::Film(format),
            picks: MuxPicks {
                audio: Some(audio),
                subtitles: Some(written),
                default_subtitle: DefaultSubtitle::Only(default_subtitle),
            },
            sidecars,
            ocr,
        };
        self.register(
            Asked {
                principal: request.principal,
                media_id: request.media_id,
                request: request_text,
                container: class.container(),
                left_out,
                carried,
                expected_size,
            },
            job,
        )
        .await
    }

    /// Prepare track `request` (PX-51), as [`Downloads::prepare`] does a
    /// film: its one audio track, as [`music::plan`] says.
    pub async fn prepare_music(
        &self,
        request: MusicRequest<'_>,
    ) -> Result<Prepared, DownloadError> {
        let class = request.class;
        let planned = music::plan(request.descriptor, class, request.quality)?;
        let stamp = crate::files::stamp_text(request.media)
            .await
            .map_err(DownloadError::Media)?;
        let expected_size = music::estimate(
            request.descriptor,
            class,
            request.quality,
            &planned.decision,
            media_size(request.media).await?,
        );
        let request_text = serde_json::to_string(&MusicKey {
            class: class.as_str(),
            music: request.quality,
        })
        .expect("a request is JSON");
        self.prepare_one_audio(OneAudio {
            tag: "music-download:1",
            principal: request.principal,
            media_id: request.media_id,
            media: request.media,
            descriptor: request.descriptor,
            class,
            stamp,
            kind: request.quality.as_str().to_owned(),
            format: format!("{:?}", planned.format),
            decision: planned.decision,
            request_text,
            container: planned.container,
            // As it is, the file is the track's own: nothing written.
            writes: Writes::Track(planned.format.unwrap_or(MusicFormat::Matroska)),
            audio: 0,
            expected_size,
        })
        .await
    }

    /// Prepare `request`, a film's audio track as a file of its own
    /// (`spoolframe:download-addons`), as [`Downloads::prepare`] does a
    /// film: as [`addon::audio`] says, a download of its own.
    pub async fn prepare_audio_addon(
        &self,
        request: AddonRequest<'_>,
    ) -> Result<Prepared, DownloadError> {
        let class = request.class;
        let place = request.audio;
        let planned = addon::audio(request.descriptor, class, place)?;
        let stamp = crate::files::stamp_text(request.media)
            .await
            .map_err(DownloadError::Media)?;
        let expected_size = addon::estimate(request.descriptor, place, &planned.decision);
        let request_text = serde_json::to_string(&AddonKey {
            class: class.as_str(),
            addon_audio: place,
        })
        .expect("a request is JSON");
        self.prepare_one_audio(OneAudio {
            tag: "audio-addon:1",
            principal: request.principal,
            media_id: request.media_id,
            media: request.media,
            descriptor: request.descriptor,
            class,
            stamp,
            kind: format!("audio:{place}"),
            format: format!("{:?}", planned.format),
            decision: planned.decision,
            request_text,
            container: planned.format.container(),
            writes: Writes::Addon(planned.format),
            audio: place,
            expected_size,
        })
        .await
    }

    /// Register a download of one audio track on its own, which a track
    /// (PX-51) and a film's audio add-on both are: only the key, the file
    /// written and the track picked differ, as `one` says.
    async fn prepare_one_audio(&self, one: OneAudio<'_>) -> Result<Prepared, DownloadError> {
        let mut parts = vec![
            one.tag.to_owned(),
            one.media.display().to_string(),
            one.stamp.clone(),
            one.class.as_str().to_owned(),
            one.kind,
            format!("{:?}", one.decision),
            one.format,
        ];
        let (copy, converts) = self
            .copy_for(
                one.media_id,
                one.media,
                &one.stamp,
                &one.decision,
                &mut parts,
            )
            .await?;
        let carried = Carried {
            audio: vec![one.audio],
            subtitles: Vec::new(),
            container: Some(one.container),
        };
        let job = Job {
            key: crate::files::hash_parts(&parts).to_hex().to_string(),
            media: one.media.to_path_buf(),
            stamp: one.stamp,
            descriptor: one.descriptor.clone(),
            decision: one.decision,
            copy,
            converts,
            writes: one.writes,
            picks: MuxPicks {
                audio: Some(vec![one.audio]),
                subtitles: Some(Vec::new()),
                default_subtitle: DefaultSubtitle::Only(None),
            },
            sidecars: Vec::new(),
            ocr: Vec::new(),
        };
        self.register(
            Asked {
                principal: one.principal,
                media_id: one.media_id,
                request: one.request_text,
                container: one.container,
                left_out: Vec::new(),
                carried,
                expected_size: one.expected_size,
            },
            job,
        )
        .await
    }

    /// About each option of a download of `media`, with every track:
    /// original quality, which would be `original`, then each of
    /// `profiles` in their order. The device plays every one of them, as
    /// `caps` says; an option the plan refuses is left out.
    pub async fn estimates(
        &self,
        media: &Path,
        descriptor: &MediaDescriptor,
        original: Decision,
        profiles: &[crate::store::optimized::Profile],
        caps: &ClientCapabilities,
    ) -> Result<Vec<DownloadEstimate>, DownloadError> {
        let size = media_size(media).await?;
        let stamp = crate::files::stamp_text(media)
            .await
            .map_err(DownloadError::Media)?;
        let mut options = vec![(DownloadSource::Original, original)];
        for profile in profiles {
            if let Ok(decision) = plan::profile(descriptor, profile, caps, &Tracks::All) {
                let source = DownloadSource::Profile {
                    name: profile.name.clone(),
                };
                options.push((source, decision));
            }
        }
        let mut estimates = Vec::with_capacity(options.len());
        for (source, decision) in options {
            let readiness = match &decision {
                Decision::AsIs | Decision::Remux => DownloadReadiness::Ready,
                Decision::Convert { target, video, .. } => {
                    let made = self
                        .inner
                        .store
                        .live_optimized_copy(&media.display().to_string(), target, video)
                        .await?
                        .is_some_and(|c| c.state == CopyState::Ready && c.source_stamp == stamp);
                    if made {
                        DownloadReadiness::Ready
                    } else {
                        DownloadReadiness::ConvertsFirst
                    }
                }
            };
            estimates.push(DownloadEstimate {
                source,
                size_bytes: plan::estimate(
                    descriptor,
                    size,
                    plan::video_rate(descriptor, &decision),
                ),
                readiness,
            });
        }
        Ok(estimates)
    }

    /// Keep `asked`, a download of `job`'s file, as the user's, and begin
    /// the file: what [`Downloads::prepare`] and
    /// [`Downloads::prepare_music`] end with.
    async fn register(&self, asked: Asked<'_>, job: Job) -> Result<Prepared, DownloadError> {
        // A paired server's users keep at most [`MAX_PAIR_DOWNLOADS`]
        // together (G8-01): each download asked another way is a row of
        // its own, and a pair's users, which it names, could keep asking.
        // Those used least recently go, as a revoked grant's do, to make
        // room.
        // Room is made in the same write as the new row (Z8-06): one asked
        // for again takes none, and two at once never pass the cap.
        let prefix = match asked.principal {
            Principal::RemoteUser { server, .. } => Some(format!("remote:{server}:")),
            _ => None,
        };
        let carried = serde_json::to_string(&asked.carried).expect("tracks are JSON");
        let (row, displaced) = self
            .inner
            .store
            .put_download_held(
                NewDownload {
                    principal: &asked.principal,
                    media_id: asked.media_id,
                    request: &asked.request,
                    content_key: &job.key,
                    carried: &carried,
                    stamp: &job.stamp,
                    expected_size: asked.expected_size,
                },
                prefix.as_deref().map(|prefix| DownloadCap {
                    prefix,
                    most: self
                        .inner
                        .pair_downloads
                        .load(std::sync::atomic::Ordering::Relaxed),
                }),
            )
            .await?;
        if !displaced.is_empty() {
            tracing::info!(
                gone = displaced.len(),
                "a paired server's users' downloads past their most went"
            );
            self.released(&displaced).await?;
        }
        let (content_key, decision) = (job.key.clone(), job.decision.clone());
        let state = self.begin(&row, job).await?;
        Ok(Prepared {
            id: row.id,
            content_key,
            container: asked.container,
            decision,
            left_out: asked.left_out,
            carried: asked.carried,
            state,
            expected_size: asked.expected_size,
        })
    }

    /// The pool's copy a `decision` to convert reads, asked for now, and
    /// whether it is not made yet; each stored track it reads, by id, goes
    /// into the content key's `parts`: one made again (its file evicted,
    /// say) is another file.
    async fn copy_for(
        &self,
        media_id: &MediaId,
        media: &Path,
        stamp: &str,
        decision: &Decision,
        parts: &mut Vec<String>,
    ) -> Result<(Option<OptimizedCopyId>, bool), DownloadError> {
        let Decision::Convert { target, video, .. } = decision else {
            return Ok((None, false));
        };
        let inner = &self.inner;
        let row = inner
            .pool
            .request(NewCopy {
                media_id: media_id.clone(),
                media_path: media.display().to_string(),
                source_stamp: stamp.to_owned(),
                target: target.clone(),
                video: *video,
            })
            .await?;
        for track in inner.store.optimized_copy_tracks(&row.id).await? {
            parts.push(format!("track:{}", track.id));
        }
        let converts = row.state != CopyState::Ready;
        Ok((Some(row.id), converts))
    }

    /// `row`'s file: ready already (its own, or another download's of the
    /// same content), being made, or made from now as `job` says.
    async fn begin(&self, row: &DownloadRow, job: Job) -> Result<DownloadState, DownloadError> {
        let inner = &self.inner;
        if let StoredState::Ready { file, .. } = &row.state
            && exists(Path::new(file)).await
        {
            return Ok(DownloadState::of(&row.state));
        }
        if let Some(making) = inner.state.lock().making.get_mut(&row.content_key) {
            return Ok(making.join());
        }
        let mut shared = None;
        for r in inner.store.downloads_of_content(&row.content_key).await? {
            if let StoredState::Ready { file, .. } = &r.state
                && exists(Path::new(file)).await
            {
                shared = Some(r);
                break;
            }
        }
        if let Some(ready) = shared {
            inner
                .store
                .set_download_state(Of::Id(&row.id), &ready.state)
                .await?;
            return Ok(DownloadState::of(&ready.state));
        }
        let (cancel, cancelled) = watch::channel(false);
        {
            let mut state = inner.state.lock();
            // Begun by another prepare meanwhile: joined.
            if let Some(making) = state.making.get_mut(&row.content_key) {
                return Ok(making.join());
            }
            state
                .making
                .insert(row.content_key.clone(), Making::new(cancel, 0));
        }
        inner
            .store
            .set_download_state(Of::Content(&row.content_key), &StoredState::Waiting)
            .await?;
        tokio::spawn(inner.clone().make(job, cancelled));
        Ok(DownloadState::Waiting)
    }

    /// Download `id`'s state, if it is `principal`'s.
    pub async fn state(
        &self,
        principal: &Principal,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<Option<DownloadState>, DownloadError> {
        Ok(self.status(principal, id).await?.map(|status| status.state))
    }

    /// Download `id` as `principal` may know it, if it is theirs: its
    /// state, its class and the tracks it carries.
    /// The source download `id`'s item was in when it was prepared
    /// (P9-12); `None` for one from before that was kept.
    pub async fn source(
        &self,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<Option<String>, DownloadError> {
        Ok(self.inner.store.download_source(id).await?)
    }

    /// Record that download `id`'s item is in source `source` (P9-12).
    pub async fn set_source(
        &self,
        id: &spoolframe_protocol::DownloadId,
        source: &str,
    ) -> Result<(), DownloadError> {
        Ok(self.inner.store.set_download_source(id, source).await?)
    }

    pub async fn status(
        &self,
        principal: &Principal,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<Option<Status>, DownloadError> {
        Ok(self
            .own(principal, id)
            .await?
            .map(|row| self.status_of(&row)))
    }

    /// Downloads `ids` as [`Downloads::status`] says, in one query: those
    /// that are `principal`'s, by id.
    pub async fn statuses(
        &self,
        principal: &Principal,
        ids: &[spoolframe_protocol::DownloadId],
    ) -> Result<HashMap<spoolframe_protocol::DownloadId, Status>, DownloadError> {
        Ok(self
            .inner
            .store
            .downloads_by_id(ids)
            .await?
            .into_iter()
            .filter(|row| row.principal == *principal)
            .map(|row| {
                let status = self.status_of(&row);
                (row.id, status)
            })
            .collect())
    }

    /// Download `row` as its user may know it.
    fn status_of(&self, row: &DownloadRow) -> Status {
        let state = match self.inner.state.lock().making.get(&row.content_key) {
            Some(making) => making.state.clone(),
            None => DownloadState::of(&row.state),
        };
        let class = serde_json::from_str::<serde_json::Value>(&row.request)
            .ok()
            .and_then(|request| request["class"].as_str().and_then(DeviceClass::parse));
        let carried = serde_json::from_str(&row.carried).ok();
        Status {
            state,
            class,
            carried,
            expected_size: row.expected_size,
            media_id: row.media_id.clone(),
        }
    }

    /// Download `id`'s file, to read, if it is `principal`'s and ready.
    pub async fn open_read(
        &self,
        principal: &Principal,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<DownloadRead, DownloadError> {
        let row = self
            .own(principal, id)
            .await?
            .ok_or(DownloadError::NotFound)?;
        let StoredState::Ready {
            file,
            size_bytes,
            sha256,
        } = row.state
        else {
            return Err(DownloadError::NotReady);
        };
        // Held before the file is opened: the sweep skips it from now.
        *self
            .inner
            .state
            .lock()
            .readers
            .entry(row.content_key.clone())
            .or_default() += 1;
        let reading = Reading {
            inner: self.inner.clone(),
            key: row.content_key.clone(),
        };
        let path = PathBuf::from(file);
        // Off the async threads: the file may be the media itself, on a
        // network mount. Without waiting, and only a regular file: a FIFO
        // in its place would hold a thread of the blocking pool until
        // something wrote to it, whoever gave up on the read.
        let opened = crate::files::open_nonblocking(&path)
            .await
            .map_err(DownloadError::Open)?
            .into_std()
            .await;
        // Sent as it is, the file is the media file itself: one changed
        // since is not the file its size and SHA-256 are of. Checked once
        // open, so a file replaced before is caught too.
        if !path.starts_with(&self.inner.dir) && !unchanged(&path, &row.stamp).await {
            tracing::warn!(download = %id, file = %path.display(), "a download's media file changed");
            self.inner
                .fail(&row.content_key, FailureCause::SourceMissing, MEDIA_CHANGED)
                .await?;
            return Err(DownloadError::NotReady);
        }
        if note_read(row.last_read_at, self.inner.store.now()) {
            self.inner.store.download_read(id).await?;
        }
        Ok(DownloadRead {
            file: opened,
            path,
            size: size_bytes,
            sha256,
            _reading: reading,
        })
    }

    /// Cancel download `id`, if it is `principal`'s (the device also does
    /// once it has the file): whether it was. Its file goes once no
    /// download of it is left and nobody reads it; one being made stops.
    pub async fn cancel(
        &self,
        principal: &Principal,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<bool, DownloadError> {
        if self.own(principal, id).await?.is_none() {
            return Ok(false);
        }
        let Some(row) = self.inner.store.delete_download(id).await? else {
            return Ok(false);
        };
        self.released(std::slice::from_ref(&row)).await?;
        Ok(true)
    }

    /// `rows` were deleted with their user: as for a cancel, the making
    /// of a file no download is left of stops, and the files no download
    /// names go.
    pub async fn deleted(&self, rows: &[DownloadRow]) -> Result<(), DownloadError> {
        self.released(rows).await
    }

    /// `rows` are gone from the store: the making of a file no download
    /// is left of stops, and the files no download names go.
    ///
    /// A prepare of the same file can insert its row and join the making
    /// while the store is asked what is left: the store said none, but
    /// the join came too late to be told of a cancel. So the making is
    /// seen before the store is asked, and cancelled only if it is the
    /// same one and none joined it since (bulk review P2-3).
    async fn released(&self, rows: &[DownloadRow]) -> Result<(), DownloadError> {
        for row in rows {
            let key = &row.content_key;
            release(
                &self.inner.state,
                key,
                self.inner.store.downloads_of_content(key),
            )
            .await?;
        }
        self.inner.sweep().await?;
        Ok(())
    }

    /// Hold a paired server's users to `most` downloads together, in
    /// place of [`MAX_PAIR_DOWNLOADS`]: for tests, which fill it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_pair_downloads(&self, most: u32) {
        self.inner
            .pair_downloads
            .store(most, std::sync::atomic::Ordering::Relaxed);
    }

    /// Tell `change` as one of this server's own downloads' (P8-07): a
    /// paired server's news of a download this server keeps for its user.
    pub fn tell(&self, change: DownloadChange) {
        let _ = self.inner.changes.send(change);
    }

    /// Cancel each of `rows` (a paired server's users' downloads, P8-07):
    /// a revoked grant or an unpairing ends what was being made for them.
    /// How many.
    pub async fn cancel_rows(&self, rows: Vec<DownloadRow>) -> Result<usize, DownloadError> {
        let mut cancelled = 0;
        for row in rows {
            if self.cancel(&row.principal, &row.id).await? {
                cancelled += 1;
            }
        }
        Ok(cancelled)
    }

    /// Remove the files no download names, and those kept a day past
    /// their last read, now: as the area does every [`SWEEP_EVERY`], and
    /// whenever a download is cancelled or the last read of a file it
    /// kept ends.
    pub async fn sweep(&self) -> Result<(), StoreError> {
        self.inner.sweep().await
    }

    /// Download `id`, if it is `principal`'s.
    async fn own(
        &self,
        principal: &Principal,
        id: &spoolframe_protocol::DownloadId,
    ) -> Result<Option<DownloadRow>, StoreError> {
        Ok(self
            .inner
            .store
            .download(id)
            .await?
            .filter(|row| row.principal == *principal))
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.inner.stop.send_replace(true);
    }
}

/// How making a file ended other than ready.
enum Ended {
    /// Cancelled, or the server stops: nothing to say.
    Stopped,
    Failed(FailureCause, String),
}

impl Ended {
    /// Failed for `why`, of no cause more telling.
    fn other(why: impl Into<String>) -> Self {
        Self::Failed(FailureCause::Other, why.into())
    }

    /// Failed for `why`: the media file is gone or changed.
    fn source_missing(why: impl Into<String>) -> Self {
        Self::Failed(FailureCause::SourceMissing, why.into())
    }

    /// Failed for `why`: the conversion failed or was stopped.
    fn conversion(why: impl Into<String>) -> Self {
        Self::Failed(FailureCause::ServerStoppedConverting, why.into())
    }
}

impl From<RunError> for Ended {
    fn from(e: RunError) -> Self {
        match e {
            RunError::Stopped => Self::Stopped,
            RunError::Failed(why) => Self::other(why),
        }
    }
}

impl From<StoreError> for Ended {
    fn from(e: StoreError) -> Self {
        Self::other(format!("the server's database failed: {e}"))
    }
}

impl Inner {
    /// Make `job`'s file, in the background, until it is ready, fails, or
    /// `cancelled` says no download wants it.
    async fn make(self: Arc<Self>, job: Job, mut cancelled: watch::Receiver<bool>) {
        let mut stop = self.stop.subscribe();
        let ended = loop {
            let ended = tokio::select! {
                made = self.made(&job, &mut cancelled) => made,
                () = stopped(&mut stop) => Err(Ended::Stopped),
            };
            let _ = tokio::fs::remove_dir_all(self.making.join(&job.key)).await;
            if !matches!(ended, Err(Ended::Stopped)) || *stop.borrow() {
                break ended;
            }
            // Cancelled. Joined meanwhile by a download prepared since, it
            // is made again for it; else it goes, in the same look, so a
            // download prepared from now begins its own.
            let again = {
                let mut state = self.state.lock();
                match state.making.get_mut(&job.key) {
                    Some(making) if making.again => {
                        let (cancel, receiver) = watch::channel(false);
                        *making = Making::new(cancel, making.run.wrapping_add(1));
                        Some(receiver)
                    }
                    _ => {
                        state.making.remove(&job.key);
                        None
                    }
                }
            };
            let Some(receiver) = again else {
                break ended;
            };
            cancelled = receiver;
            tracing::info!(
                key = job.key,
                "a cancelled download's file is made again for a download asked for since"
            );
            let waiting = self
                .store
                .set_download_state(Of::Content(&job.key), &StoredState::Waiting)
                .await;
            if let Err(e) = waiting {
                tracing::warn!(error = %e, "cannot record a download's wait");
            }
            self.tell(&job.key, DownloadState::Waiting).await;
        };
        let stored = match ended {
            Ok(ready) => Some(ready),
            Err(Ended::Failed(cause, reason)) => {
                tracing::warn!(key = job.key, media = %job.media.display(), reason, cause = cause.as_str(), "a download failed");
                Some(StoredState::failed(cause, reason))
            }
            Err(Ended::Stopped) => None,
        };
        let state = match &stored {
            Some(stored) => Some(self.finish(&job.key, stored).await),
            None => None,
        };
        // Only this run's entry: a cancelled run removed its own above,
        // and a prepare since may have begun a new one, which goes on.
        self.state.lock().ended(&job.key, &cancelled);
        if let Some(stored) = &stored {
            // Again: a download asked for while the first was recorded
            // joined this file, and its row may have missed it.
            if let Err(e) = self
                .store
                .set_download_state(Of::Content(&job.key), stored)
                .await
            {
                tracing::warn!(error = %e, "cannot record a download's end");
            }
        }
        if let Some(state) = state {
            self.tell(&job.key, state).await;
        }
        // Its reserved room is free, and a cancelled one's file may go.
        self.room.notify_waiters();
        self.sweep_wake.notify_one();
    }

    /// File `key` ended `stored` (ready or failed): recorded, and the
    /// state to tell.
    async fn finish(&self, key: &str, stored: &StoredState) -> DownloadState {
        match self
            .store
            .set_download_state(Of::Content(key), stored)
            .await
        {
            Ok(()) => DownloadState::of(stored),
            Err(e) => {
                tracing::warn!(error = %e, "cannot record a download's end");
                DownloadState::Failed {
                    reason: format!("the server's database failed: {e}"),
                    cause: FailureCause::Other,
                }
            }
        }
    }

    /// Every download of file `key`, sent as it is, fails for `why`, of
    /// `cause`: its media file changed. Recorded and told.
    async fn fail(&self, key: &str, cause: FailureCause, why: &str) -> Result<(), StoreError> {
        let failed = StoredState::failed(cause, why);
        self.store
            .set_download_state(Of::Content(key), &failed)
            .await?;
        self.tell(key, DownloadState::of(&failed)).await;
        Ok(())
    }

    /// [`Inner::make`]'s work: the file ready, as the database keeps it.
    async fn made(
        self: &Arc<Self>,
        job: &Job,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<StoredState, Ended> {
        match crate::files::stamp_text(&job.media).await {
            Ok(stamp) if stamp == job.stamp => {}
            Ok(_) => {
                return Err(Ended::source_missing(
                    "the media file changed since the download was asked for: prepare it again",
                ));
            }
            Err(e) => {
                return Err(Ended::source_missing(format!(
                    "the media file cannot be read: {e}"
                )));
            }
        }
        if job.decision == Decision::AsIs {
            self.set(&job.key, DownloadState::Writing { progress: None })
                .await?;
            let sha256 = self.hash_as_is(&job.media, &job.stamp).await?;
            let size = tokio::fs::metadata(&job.media).await.map_or(0, |m| m.len());
            return Ok(StoredState::Ready {
                file: job.media.display().to_string(),
                size_bytes: size,
                sha256,
            });
        }
        let mut stored_size = 0;
        if let Some(copy) = &job.copy {
            stored_size = self
                .copy_made(&job.key, copy, job.converts, cancelled)
                .await?;
        }
        let mut subtitles = job.sidecars.clone();
        for &position in &job.ocr {
            let text = self.read_as_text(job, position, cancelled).await?;
            subtitles.push(SubtitleFile {
                position,
                path: text,
                own: true,
                vobsub: false,
            });
        }
        let media_size = tokio::fs::metadata(&job.media).await.map_or(0, |m| m.len());
        let expected = media_size + stored_size;
        if expected > self.max_size {
            return Err(Ended::other(format!(
                "the file may grow to {} MiB, more than the download area holds \
                 (downloads.max_size_mb)",
                expected >> 20
            )));
        }
        self.room_for(&job.key, expected, cancelled).await?;
        let _slot = self.place(&job.key, cancelled).await?;
        let lease = match &job.copy {
            Some(copy) => Some(self.pool.lease(copy).await?.ok_or_else(|| {
                Ended::conversion("the converted copy was removed: prepare it again")
            })?),
            None => None,
        };
        let stored = lease
            .as_ref()
            .map_or_else(CopyFiles::default, |l| l.files().clone());
        let dir = self.making.join(&job.key);
        let part = dir.join(format!("{}.part", job.key));
        let run = Run {
            jobs: &self.jobs,
            dir: &dir,
            media: &job.media,
            descriptor: &job.descriptor,
            stored: &stored,
            subtitles: &subtitles,
            picks: &job.picks,
            max_size: self.max_size,
        };
        self.set(&job.key, DownloadState::Writing { progress: None })
            .await?;
        tracing::info!(key = job.key, media = %job.media.display(), "writing a download's file");
        let key = job.key.clone();
        let progress = |fraction: Option<f64>| self.progress(&key, fraction);
        match job.writes {
            Writes::Film(format) => write::write(&run, format, &part, progress, cancelled).await?,
            Writes::Track(format) => {
                write::write_music(&run, format, &part, progress, cancelled).await?;
            }
            Writes::Addon(format) => {
                write::write_addon(&run, format, &part, progress, cancelled).await?;
            }
        }
        drop(lease);
        let (sha256, size) = write::sha256(&part)
            .await
            .map_err(|e| Ended::other(format!("the file cannot be read back: {e}")))?;
        let ext = job.writes.extension();
        let file = self.dir.join(format!("{}.{ext}", job.key));
        tokio::fs::rename(&part, &file)
            .await
            .map_err(|e| Ended::other(format!("cannot keep the file: {e}")))?;
        tracing::info!(key = job.key, bytes = size, "a download's file is ready");
        Ok(StoredState::Ready {
            file: file.display().to_string(),
            size_bytes: size,
            sha256,
        })
    }

    /// Until `copy` is made: the size of its stored tracks. Converting
    /// while it is made, waiting while it waits. One made for this
    /// download (`converts`) is told converted, whole, once made, so a
    /// conversion done between two looks is still told.
    async fn copy_made(
        &self,
        key: &str,
        copy: &OptimizedCopyId,
        converts: bool,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<u64, Ended> {
        loop {
            let Some(progress) = self.pool.progress(copy).await? else {
                return Err(Ended::conversion(
                    "the converted copy was removed: prepare it again",
                ));
            };
            match progress.state {
                CopyState::Ready => {
                    if converts {
                        self.set(
                            key,
                            DownloadState::Converting {
                                progress: Some(1.0),
                                eta: Some(Duration::ZERO),
                            },
                        )
                        .await?;
                    }
                    let row = self.store.optimized_copy(copy).await?;
                    return Ok(row.and_then(|r| r.size_bytes).unwrap_or(0));
                }
                CopyState::Failed => {
                    let why = self
                        .store
                        .optimized_copy(copy)
                        .await?
                        .and_then(|r| r.failure)
                        .unwrap_or_else(|| "the conversion failed".into());
                    return Err(Ended::conversion(format!("the conversion failed: {why}")));
                }
                CopyState::Waiting => self.set(key, DownloadState::Waiting).await?,
                CopyState::Making => {
                    self.set(
                        key,
                        DownloadState::Converting {
                            progress: progress.fraction,
                            eta: progress.eta,
                        },
                    )
                    .await?;
                }
            }
            pause(COPY_LOOK, cancelled).await?;
        }
    }

    /// Picture subtitle `position` of `job`'s file read as text: the text
    /// file, in the subtitles' cache.
    async fn read_as_text(
        &self,
        job: &Job,
        position: u32,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Ended> {
        let stream = &job.descriptor.subtitles[position as usize];
        let mut text = self
            .subtitles
            .text(TextSource {
                path: &job.media,
                stream,
                to: spoolframe_types::SubtitleFormat::Srt,
            })
            .await;
        loop {
            let now = text.borrow_and_update().clone();
            match now {
                TextState::Ready(path) => return Ok(path),
                TextState::Failed(why) => {
                    return Err(Ended::conversion(format!(
                        "subtitle {position} could not be read as text: {why}"
                    )));
                }
                TextState::Waiting => self.set(&job.key, DownloadState::Waiting).await?,
                TextState::Reading { done_percent } => {
                    self.set(
                        &job.key,
                        DownloadState::Converting {
                            progress: Some(f64::from(done_percent) / 100.0),
                            eta: None,
                        },
                    )
                    .await?;
                }
            }
            tokio::select! {
                changed = text.changed() => {
                    if changed.is_err() && !text.borrow().finished() {
                        return Err(Ended::conversion(format!(
                            "subtitle {position} could not be read as text"
                        )));
                    }
                }
                () = stopped(cancelled) => return Err(Ended::Stopped),
            }
        }
    }

    /// Until the area has room for `expected` more bytes beside its
    /// files and those being written, then held for file `key`.
    async fn room_for(
        &self,
        key: &str,
        expected: u64,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<(), Ended> {
        loop {
            let room = self.room.notified();
            let used = self.used(key).await?;
            if used + expected <= self.max_size {
                if let Some(making) = self.state.lock().making.get_mut(key) {
                    making.reserved = expected;
                }
                return Ok(());
            }
            self.set(key, DownloadState::Waiting).await?;
            tokio::select! {
                () = room => {}
                () = tokio::time::sleep(WAIT_FALLBACK) => {}
                () = stopped(cancelled) => return Err(Ended::Stopped),
            }
        }
    }

    /// What the area holds besides file `key`: its ready files, and what
    /// those being written may grow to.
    async fn used(&self, key: &str) -> Result<u64, StoreError> {
        let mut counted = HashSet::new();
        let mut used = 0;
        for row in self.store.downloads().await? {
            if let StoredState::Ready {
                file, size_bytes, ..
            } = &row.state
                && Path::new(file).starts_with(&self.dir)
                && counted.insert(row.content_key.clone())
            {
                used += size_bytes;
            }
        }
        let state = self.state.lock();
        used += state
            .making
            .iter()
            .filter(|(k, _)| k.as_str() != key)
            .map(|(_, m)| m.reserved)
            .sum::<u64>();
        Ok(used)
    }

    /// A place in the encode budget for a remux, once there is one.
    async fn place(
        &self,
        key: &str,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<crate::encode::job::Slot, Ended> {
        loop {
            match self.jobs.hold(Load::Remux, None) {
                Ok(slot) => return Ok(slot),
                Err(JobError::Busy) => {
                    self.set(key, DownloadState::Waiting).await?;
                    pause(Duration::from_secs(1), cancelled).await?;
                }
                Err(e) => return Err(Ended::other(e.to_string())),
            }
        }
    }

    /// The SHA-256 of `media` sent as it is: a ready download's of it at
    /// `stamp`, else hashed, once per path and stamp however many ask at
    /// a time.
    async fn hash_as_is(&self, media: &Path, stamp: &str) -> Result<String, Ended> {
        if let Some(sha) = self
            .store
            .ready_sha256_of(&media.display().to_string(), stamp)
            .await?
        {
            return Ok(sha);
        }
        let key = (media.to_path_buf(), stamp.to_owned());
        let once = self.hashes.lock().entry(key).or_default().clone();
        let sha = once
            .get_or_try_init(|| async {
                write::sha256(media).await.map(|(sha, _)| sha).map_err(|e| {
                    Ended::source_missing(format!("the media file cannot be read: {e}"))
                })
            })
            .await?
            .clone();
        let mut hashes = self.hashes.lock();
        if hashes.len() > MAX_HASHES {
            // Those being hashed stay; the rows keep the others.
            hashes.retain(|_, once| !once.initialized());
        }
        Ok(sha)
    }

    /// File `key` is in `state` now: kept, recorded when it is a step
    /// (not a progress), and told.
    async fn set(&self, key: &str, state: DownloadState) -> Result<(), StoreError> {
        let step = {
            let mut guard = self.state.lock();
            let Some(making) = guard.making.get_mut(key) else {
                return Ok(());
            };
            if making.state == state {
                return Ok(());
            }
            let step = std::mem::discriminant(&making.state) != std::mem::discriminant(&state);
            if !step && !making.due(&state) {
                making.state = state;
                return Ok(());
            }
            making.state = state.clone();
            step
        };
        if step && let Some(stored) = state.stored() {
            self.store
                .set_download_state(Of::Content(key), &stored)
                .await?;
        }
        self.tell(key, state).await;
        Ok(())
    }

    /// File `key`'s writing has got to `fraction`, from ffmpeg's progress:
    /// told from a task of its own, as ffmpeg's progress cannot wait. It
    /// is told only while that run is still writing, checked as it is
    /// sent: one that comes once the file is ready or failed (recorded,
    /// its making gone) is dropped, so it never follows the end.
    fn progress(self: &Arc<Self>, key: &str, fraction: Option<f64>) {
        let state = DownloadState::Writing { progress: fraction };
        let run = {
            let mut guard = self.state.lock();
            let Some(making) = guard.making.get_mut(key) else {
                return;
            };
            let due = making.due(&state);
            making.state = state.clone();
            if !due {
                return;
            }
            making.run
        };
        let inner = self.clone();
        let key = key.to_owned();
        tokio::spawn(async move {
            let Some(rows) = rows_of(&inner.store, &key).await else {
                return;
            };
            let guard = inner.state.lock();
            if guard.writing(&key, run) {
                send(&inner.changes, rows, &state);
            }
        });
    }

    /// Tell every download of file `key` that it is in `state`.
    async fn tell(&self, key: &str, state: DownloadState) {
        tell(&self.store, &self.changes, key, state).await;
    }

    /// [`Downloads::sweep`] every `every`, and when woken, until stopped.
    async fn sweep_every(self: Arc<Self>, every: Duration) {
        let mut stop = self.stop.subscribe();
        loop {
            tokio::select! {
                () = tokio::time::sleep(every) => {}
                () = self.sweep_wake.notified() => {}
                () = stopped(&mut stop) => return,
            }
            if let Err(e) = self.sweep().await {
                tracing::warn!(error = %e, "cannot remove download files");
            }
        }
    }

    /// [`Downloads::sweep`].
    async fn sweep(&self) -> Result<(), StoreError> {
        let rows = self.store.downloads().await?;
        let now = self.store.now();
        let mut by_key: HashMap<&str, Vec<&DownloadRow>> = HashMap::new();
        for row in &rows {
            by_key.entry(&row.content_key).or_default().push(row);
        }
        let busy = |key: &str| self.state.lock().busy(key);
        let mut removed = false;
        // A file no download names: cancelled, or a key no longer asked.
        if let Ok(mut entries) = tokio::fs::read_dir(&self.dir).await {
            loop {
                // An entry that cannot be read is passed over, and the
                // look goes on to the next, as the listing does.
                let entry = match entries.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!(error = %e, dir = %self.dir.display(), "a download file cannot be listed");
                        continue;
                    }
                };
                let path = entry.path();
                if !entry.file_type().await.is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Some(key) = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(written_key)
                else {
                    continue;
                };
                let named = by_key.get(key).is_some_and(|rows| {
                    rows.iter().any(|r| {
                        matches!(&r.state, StoredState::Ready { file, .. } if Path::new(file) == path)
                    })
                });
                if !named && !busy(key) {
                    tracing::info!(file = %path.display(), "a download file no download wants is removed");
                    remove_file(&path).await;
                    removed = true;
                }
            }
        }
        // A file kept a day past its last read.
        let kept = KEPT_AFTER_READ.as_secs() as i64;
        for (key, rows) in &by_key {
            let Some(StoredState::Ready { file, .. }) = rows.first().map(|r| &r.state) else {
                continue;
            };
            let file = Path::new(file);
            let in_area = file.starts_with(&self.dir);
            let last = rows
                .iter()
                .map(|r| r.last_read_at.unwrap_or(r.created_at))
                .max()
                .unwrap_or(now);
            if !in_area || last + kept > now || busy(key) {
                continue;
            }
            tracing::info!(file = %file.display(), "a download file is removed a day after its last read");
            remove_file(file).await;
            removed = true;
            let gone = StoredState::failed(
                FailureCause::Other,
                "the file was removed a day after it was last read: prepare it again",
            );
            self.store
                .set_download_state(Of::Content(key), &gone)
                .await?;
            tell(&self.store, &self.changes, key, DownloadState::of(&gone)).await;
        }
        if removed {
            self.room.notify_waiters();
        }
        Ok(())
    }
}

/// File `key`'s making cancelled if `left`, the store's downloads of it,
/// finds none, and no download joined the making while `left` was asked
/// ([`Downloads::released`]): the making is seen before `left` runs.
async fn release(
    state: &Mutex<State>,
    key: &str,
    left: impl Future<Output = Result<Vec<DownloadRow>, StoreError>>,
) -> Result<(), StoreError> {
    let seen = state.lock().making.get(key).map(Making::seen);
    let left = left.await?;
    if left.is_empty()
        && let Some(seen) = seen
        && let Some(making) = state.lock().making.get(key)
    {
        making.cancel_unless_joined_since(&seen);
    }
    Ok(())
}

impl State {
    /// File `key`'s making removed once its run, told by `cancelled`,
    /// ended: only if it is still that run's. A cancelled run removed
    /// its entry already, and a prepare in between begins a new making
    /// under the key; removing that one too lost its state, and the next
    /// prepare began a second writer of the same file.
    fn ended(&mut self, key: &str, cancelled: &watch::Receiver<bool>) {
        if self
            .making
            .get(key)
            .is_some_and(|making| making.cancel.subscribe().same_channel(cancelled))
        {
            self.making.remove(key);
        }
    }

    /// Whether file `key`, one the sweep would remove, is made or read
    /// now: kept. One kept for a read is looked at again when the read
    /// ends ([`State::read_ended`]).
    fn busy(&mut self, key: &str) -> bool {
        if self.readers.contains_key(key) {
            self.held.insert(key.to_owned());
            return true;
        }
        self.making.contains_key(key)
    }

    /// A read of file `key` ended: whether it was the last of a file the
    /// sweep kept for it, which it looks at again now.
    fn read_ended(&mut self, key: &str) -> bool {
        match self.readers.get_mut(key) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            _ => {
                self.readers.remove(key);
                self.held.remove(key)
            }
        }
    }

    /// Whether file `key` is still being written in `run`.
    fn writing(&self, key: &str, run: u32) -> bool {
        self.making
            .get(key)
            .is_some_and(|m| m.run == run && matches!(m.state, DownloadState::Writing { .. }))
    }
}

impl Making {
    /// A file to make from now, in `run`, until `cancel` says otherwise.
    fn new(cancel: watch::Sender<bool>, run: u32) -> Self {
        Self {
            state: DownloadState::Waiting,
            reserved: 0,
            cancel,
            told: None,
            again: false,
            joins: 0,
            run,
        }
    }

    /// This making as a release saw it before it asked the store what
    /// is left of it.
    fn seen(&self) -> Seen {
        Seen {
            cancel: self.cancel.clone(),
            joins: self.joins,
        }
    }

    /// Cancelled, if it is the making `seen` was of and no download
    /// joined it since: one that did wants it, and was not told of a
    /// cancel to make it again. Whether it was cancelled.
    fn cancel_unless_joined_since(&self, seen: &Seen) -> bool {
        if !self.cancel.same_channel(&seen.cancel) || self.joins != seen.joins {
            return false;
        }
        self.cancel.send_replace(true);
        true
    }

    /// Joined by a download asked for now: its state. One cancelled
    /// already is stopping, and is made again for it once stopped
    /// ([`Inner::make`]): it waits.
    fn join(&mut self) -> DownloadState {
        self.joins = self.joins.wrapping_add(1);
        if *self.cancel.borrow() {
            self.again = true;
            return DownloadState::Waiting;
        }
        self.state.clone()
    }

    /// Whether a progress to `next` is worth telling: a percent more, or
    /// two seconds since the last.
    fn due(&mut self, next: &DownloadState) -> bool {
        let percent = match next {
            DownloadState::Converting { progress, .. } | DownloadState::Writing { progress } => {
                progress.map(|p| (p * 100.0) as u32)
            }
            _ => None,
        };
        let now = Instant::now();
        let due = match self.told {
            None => true,
            Some((at, told)) => told != percent || now.duration_since(at) >= Duration::from_secs(2),
        };
        if due {
            self.told = Some((now, percent));
        }
        due
    }
}

/// Tell every download of file `key` that it is in `state`.
async fn tell(
    store: &Store,
    changes: &broadcast::Sender<DownloadChange>,
    key: &str,
    state: DownloadState,
) {
    if let Some(rows) = rows_of(store, key).await {
        send(changes, rows, &state);
    }
}

/// The downloads of file `key`, to tell; `None`, said, when they cannot
/// be read.
async fn rows_of(store: &Store, key: &str) -> Option<Vec<DownloadRow>> {
    match store.downloads_of_content(key).await {
        Ok(rows) => Some(rows),
        Err(e) => {
            tracing::warn!(error = %e, "cannot tell a download's change");
            None
        }
    }
}

/// Tell each of `rows` that it is in `state`.
fn send(
    changes: &broadcast::Sender<DownloadChange>,
    rows: Vec<DownloadRow>,
    state: &DownloadState,
) {
    for row in rows {
        // Nobody listening is fine.
        let _ = changes.send(DownloadChange {
            id: row.id.into_string(),
            principal: row.principal.to_string(),
            state: state.clone(),
        });
    }
}

/// Whether `path` is there, asked on the blocking pool: no on any error,
/// as [`Path::exists`] says.
async fn exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

/// Whether the media file at `path` is as its `stamp` says: a file sent
/// as it is is the one its size and SHA-256 are of only then.
async fn unchanged(path: &Path, stamp: &str) -> bool {
    crate::files::stamp_text(path)
        .await
        .is_ok_and(|now| now == stamp)
}

/// The content key of a file the area wrote, from its name: 64 hex
/// digits and an extension it writes, a film's or a track's (PX-51). The
/// sweep removes no other file: a file of someone else's in a directory
/// chosen wrongly stays.
fn written_key(name: &str) -> Option<&str> {
    let (key, extension) = name.split_once('.')?;
    let written = Writes::all().any(|w| w.extension() == extension);
    (content_key(key) && written).then_some(key)
}

/// Area `dir` claimed as the copy pool's folder is, and its `making`
/// emptied, off the runtime's workers: whether `making` held anything.
async fn claim(store: &Store, dir: &Path, making: &Path) -> Result<bool, DownloadsStartError> {
    // One from before the mark is adopted where a download's file is in
    // it: rows alone are not, as `downloads.dir` may have moved since.
    let in_use = match dir.join("").to_str() {
        Some(prefix) => store.download_written_in(prefix).await?,
        None => false,
    };
    tokio::task::spawn_blocking({
        let (dir, making) = (dir.to_path_buf(), making.to_path_buf());
        move || {
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let claimed =
                crate::files::fresh_making_dir(&dir, &making, "downloads.dir", in_use, content_key);
            claimed
        }
    })
    .await
    .map_err(|e| DownloadsStartError::Dir {
        dir: dir.to_path_buf(),
        source: std::io::Error::other(e),
    })?
    .map_err(|(dir, source)| DownloadsStartError::Dir { dir, source })
}

/// Whether `name` is as a download's content key is (64 lowercase hex
/// digits): what each directory the area writes in `making` is called.
fn content_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `wait`, unless `cancelled` says to stop first.
async fn pause(wait: Duration, cancelled: &mut watch::Receiver<bool>) -> Result<(), Ended> {
    tokio::select! {
        () = tokio::time::sleep(wait) => Ok(()),
        () = stopped(cancelled) => Err(Ended::Stopped),
    }
}

/// The download area's place and size, read from `downloads { .. }`
/// (`config::DownloadsConfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSettings {
    pub dir: PathBuf,
    pub max_size_bytes: u64,
}

pub use crate::store::device_class::DeviceClass;

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    #[test]
    fn a_progress_is_told_once_per_percent() {
        let (cancel, _) = watch::channel(false);
        let mut making = Making::new(cancel, 0);
        let at = |p| DownloadState::Writing { progress: Some(p) };
        let told = [0.101, 0.104, 0.111].map(|p| making.due(&at(p)));
        assert_eq!(told, [true, false, true]);
    }

    /// Finding 2 of the 0.14.0 review: a file cancelled while it was made
    /// and then asked for again is made again, not left waiting.
    #[test]
    fn a_cancelled_file_joined_again_is_made_again() {
        let (cancel, _) = watch::channel(false);
        let mut making = Making::new(cancel, 0);
        making.state = DownloadState::Writing {
            progress: Some(0.5),
        };
        making.cancel.send_replace(true);
        assert_eq!(
            (making.join(), making.again),
            (DownloadState::Waiting, true)
        );
    }

    /// Bulk review P2-3: a release asks the store what is left of a
    /// file, finds nothing, and a prepare of the same file inserts its
    /// row and joins the making before the release cancels it. The join
    /// saw no cancel, so nothing would make the file again and the new
    /// download would wait forever: the making is not cancelled.
    #[test]
    fn a_release_does_not_cancel_a_making_joined_while_it_looked() {
        let (cancel, cancelled) = watch::channel(false);
        let mut making = Making::new(cancel, 0);
        let seen = making.seen();
        // The release's store query runs here, and the prepare joins.
        assert_eq!(making.join(), DownloadState::Waiting);
        assert!(!making.cancel_unless_joined_since(&seen));
        assert!(!*cancelled.borrow(), "the joined making goes on");
    }

    /// The same through [`release`], as [`Downloads::released`] runs it:
    /// the prepare joins while the store is asked, which finds none.
    #[tokio::test]
    async fn a_release_through_the_store_does_not_cancel_a_making_joined_meanwhile() {
        let state = Mutex::new(State::default());
        let (cancel, cancelled) = watch::channel(false);
        state
            .lock()
            .making
            .insert("k".into(), Making::new(cancel, 0));
        let left = async {
            state.lock().making.get_mut("k").unwrap().join();
            Ok(Vec::new())
        };
        release(&state, "k", left).await.unwrap();
        assert!(!*cancelled.borrow(), "the joined making goes on");
    }

    /// And with no join while the store is asked, it is cancelled.
    #[tokio::test]
    async fn a_release_through_the_store_cancels_a_making_no_one_joined() {
        let state = Mutex::new(State::default());
        let (cancel, cancelled) = watch::channel(false);
        state
            .lock()
            .making
            .insert("k".into(), Making::new(cancel, 0));
        release(&state, "k", async { Ok(Vec::new()) })
            .await
            .unwrap();
        assert!(*cancelled.borrow());
    }

    /// Codex P3 / bulk P3-1: a cancelled run removes its making, a
    /// prepare begins a new one under the same key, and only then does
    /// the old run end: the new making stays.
    #[test]
    fn a_run_that_ends_leaves_a_making_begun_after_it_was_cancelled() {
        let mut state = State::default();
        let (old, old_cancelled) = watch::channel(false);
        state.making.insert("k".into(), Making::new(old, 0));
        // The old run is cancelled and removes its own entry.
        state.making.remove("k");
        let (new, _) = watch::channel(false);
        state.making.insert("k".into(), Making::new(new, 0));
        state.ended("k", &old_cancelled);
        assert!(state.making.contains_key("k"), "the new making goes on");
    }

    /// The run that ends removes its own making.
    #[test]
    fn a_run_that_ends_removes_its_own_making() {
        let mut state = State::default();
        let (cancel, cancelled) = watch::channel(false);
        state.making.insert("k".into(), Making::new(cancel, 0));
        state.ended("k", &cancelled);
        assert!(!state.making.contains_key("k"));
    }

    /// With no join since it looked, the release cancels the making.
    #[test]
    fn a_release_cancels_a_making_no_one_joined() {
        let (cancel, cancelled) = watch::channel(false);
        let making = Making::new(cancel, 0);
        let seen = making.seen();
        assert!(making.cancel_unless_joined_since(&seen));
        assert!(*cancelled.borrow());
    }

    /// A making begun again (a new run, a new cancel) after the release
    /// looked is a new download's: not cancelled.
    #[test]
    fn a_release_does_not_cancel_a_making_begun_since() {
        let (old, _) = watch::channel(false);
        let seen = Making::new(old, 0).seen();
        let (cancel, cancelled) = watch::channel(false);
        let making = Making::new(cancel, 0);
        assert!(!making.cancel_unless_joined_since(&seen));
        assert!(!*cancelled.borrow());
    }

    #[test]
    fn a_file_still_wanted_joined_is_not_made_again() {
        let (cancel, _) = watch::channel(false);
        let mut making = Making::new(cancel, 0);
        assert_eq!(
            (making.join(), making.again),
            (DownloadState::Waiting, false)
        );
    }

    /// A read writes the last read only once it is ten minutes old.
    #[test]
    fn a_read_is_noted_when_the_last_is_ten_minutes_old() {
        let now = 1_000_000;
        assert_eq!(
            [None, Some(now - 599), Some(now - 600)].map(|last| note_read(last, now)),
            [true, false, true]
        );
    }

    /// Only the end of the last read of a file the sweep kept for it
    /// wakes the sweep: every other read's end leaves it to its timer.
    #[test]
    fn only_the_last_read_of_a_kept_file_wakes_the_sweep() {
        let mut state = State::default();
        state.readers.insert("kept".into(), 2);
        state.readers.insert("wanted".into(), 1);
        assert!(state.busy("kept"));
        assert_eq!(
            [
                state.read_ended("kept"),
                state.read_ended("wanted"),
                state.read_ended("kept"),
            ],
            [false, false, true]
        );
    }

    /// Finding 5: a progress sent once its file is ready (its making
    /// gone), or from a run that stopped, is dropped.
    #[test]
    fn a_progress_after_the_end_or_of_a_stopped_run_is_not_told() {
        let mut state = State::default();
        let (cancel, _) = watch::channel(false);
        let mut making = Making::new(cancel, 1);
        making.state = DownloadState::Writing { progress: None };
        state.making.insert("k".into(), making);
        let now = [state.writing("k", 1), state.writing("k", 0)];
        state.making.remove("k");
        assert_eq!((now, state.writing("k", 1)), ([true, false], false));
    }

    /// `downloads.dir` set to someone else's folder: neither closed nor
    /// its `making` emptied, and refused. One the area wrote before the
    /// mark (only content keys in `making`) is adopted and marked.
    #[tokio::test]
    async fn only_a_folder_the_area_owns_is_emptied() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-downloads-claim").await;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let theirs = tmp.as_ref().join("theirs");
        std::fs::create_dir_all(theirs.join(MAKING_DIR)).unwrap();
        std::fs::write(theirs.join(MAKING_DIR).join("notes.txt"), "mine").unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = crate::files::fresh_making_dir(
            &theirs,
            &theirs.join(MAKING_DIR),
            "downloads.dir",
            false,
            content_key,
        );
        assert_eq!(
            (
                refused.is_err(),
                mode(&theirs),
                theirs.join(MAKING_DIR).join("notes.txt").exists()
            ),
            (true, 0o755, true)
        );
        let ours = tmp.as_ref().join("ours");
        let key = "0123456789abcdef".repeat(4);
        std::fs::create_dir_all(ours.join(MAKING_DIR).join(&key)).unwrap();
        std::fs::write(ours.join(format!("{key}.mkv")), "a download").unwrap();
        let emptied = crate::files::fresh_making_dir(
            &ours,
            &ours.join(MAKING_DIR),
            "downloads.dir",
            false,
            content_key,
        )
        .unwrap();
        assert_eq!(
            (
                emptied,
                ours.join(crate::files::OWNED_MARK).exists(),
                ours.join(format!("{key}.mkv")).exists()
            ),
            (true, true, true)
        );
    }

    /// A ready download whose file is in `dir`, written as the area
    /// writes one.
    async fn ready_in(store: &Store, dir: &Path, key: &str) {
        let asked = NewDownload {
            principal: &"local:00000000-0000-0000-0000-00000000000a"
                .parse()
                .unwrap(),
            media_id: &"plex:movie:1".parse().unwrap(),
            request: "{}",
            content_key: key,
            carried: "{}",
            stamp: "1 2",
            expected_size: None,
        };
        store.put_download(asked).await.unwrap();
        let file = dir.join(format!("{key}.mkv"));
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&file, "a download").unwrap();
        let ready = StoredState::Ready {
            file: file.display().to_string(),
            size_bytes: 10,
            sha256: "ab".into(),
        };
        store
            .set_download_state(Of::Content(key), &ready)
            .await
            .unwrap();
    }

    /// The store's downloads make a folder the area's only where their
    /// files are: `downloads.dir` moved to a media folder, on a server
    /// with downloads, is refused untouched.
    #[tokio::test]
    async fn a_media_folder_is_refused_though_the_store_has_downloads() {
        use std::os::unix::fs::PermissionsExt as _;
        let store = crate::store::test_helpers::test_store("downloads-claim-rows").await;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-downloads-claim-rows").await;
        ready_in(&store, &tmp.as_ref().join("area"), &"ab".repeat(32)).await;
        let theirs = tmp.as_ref().join("theirs");
        std::fs::create_dir_all(theirs.join(MAKING_DIR)).unwrap();
        std::fs::write(theirs.join("Alien (1979).mkv"), "a film").unwrap();
        std::fs::write(theirs.join(MAKING_DIR).join("notes.txt"), "mine").unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = claim(&store, &theirs, &theirs.join(MAKING_DIR)).await;
        let mode = std::fs::metadata(&theirs).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (
                refused.is_err(),
                mode,
                theirs.join(MAKING_DIR).join("notes.txt").exists(),
                theirs.join(crate::files::OWNED_MARK).exists(),
            ),
            (true, 0o755, true, false)
        );
    }

    /// An area from before the mark with a download's file in it is
    /// adopted, whatever its `making` holds.
    #[tokio::test]
    async fn an_area_holding_a_download_s_file_is_adopted() {
        let store = crate::store::test_helpers::test_store("downloads-claim-adopt").await;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-downloads-claim-adopt").await;
        let area = tmp.as_ref().join("area");
        ready_in(&store, &area, &"ab".repeat(32)).await;
        std::fs::create_dir_all(area.join(MAKING_DIR)).unwrap();
        std::fs::write(area.join(MAKING_DIR).join("left.txt"), "whatever").unwrap();
        claim(&store, &area, &area.join(MAKING_DIR)).await.unwrap();
        assert_eq!(
            (
                area.join(crate::files::OWNED_MARK).exists(),
                area.join(format!("{}.mkv", "ab".repeat(32))).exists(),
            ),
            (true, true)
        );
    }

    /// Finding 1: the sweep takes only names the area writes.
    #[test]
    fn only_a_written_name_is_the_area_s() {
        let key = "0123456789abcdef".repeat(4);
        let names = [
            format!("{key}.mkv"),
            format!("{key}.mp4"),
            "Alien (1979).mkv".to_owned(),
            format!("{}.mkv", "0123456789ABCDEF".repeat(4)),
            format!("{key}.nfo"),
            format!("{key}.mkv.part"),
            format!("{key}.flac"),
        ];
        assert_eq!(
            names.map(|n| written_key(&n).is_some()),
            [true, true, false, false, false, false, true]
        );
    }
}
