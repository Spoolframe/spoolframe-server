//! Picture subtitles read as text in the background, ahead of any play:
//! every bitmap track (PGS, VobSub, DVB) of every library, in a language
//! tesseract reads, so no playback waits on its OCR. A Blu-ray's PGS
//! track took 24–68 s on production, and its playback waited.
//!
//! It runs while `subtitles.ocr` is `always` or `if_not_supported`;
//! `never` reads nothing. The items come from the walk shared with the
//! keyframes read ahead ([`crate::ahead`]): the catalog's newest items
//! first, then every movie and episode of every library.
//!
//! One track at a time, at the lowest CPU and I/O priority, through the
//! subtitle cache's own read ahead ([`Subtitles::read_in_background`]):
//! a playback asking for the track takes it over. It waits while any
//! conversion runs or playback is being prepared ([`Encoding`]), while a
//! playback's OCR waits or runs, and while tracks wait to be read ahead
//! for a next episode or an opened item; a track being read when one of
//! them starts is stopped and read again later.
//!
//! What is done is the cache: after a restart, a track already there is
//! passed over at once. The cache is bounded, so the background stops at
//! nine tenths of it ([`Subtitles::room_for_background`]) rather than push
//! out what playbacks read; the next walk looks again.

use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use spoolframe_media::{Prober, SubtitleKind};
use spoolframe_types::{MediaId, SubtitleFormat};

use crate::ahead::{AheadJob, AheadWalk, AheadWorker};
use crate::encode::Encoding;
use crate::metrics::Counter;
use crate::subtitles::{Background, OcrMode, Subtitles, TextSource};

/// What the background OCR is doing now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OcrAheadState {
    /// `subtitles.ocr` is `never`.
    #[default]
    Off,
    /// Nothing queued.
    Idle,
    /// Waiting for a conversion, a playback's OCR, or a read ahead.
    Waiting,
    /// Reading a track of this item.
    Reading(MediaId),
    /// The cache is nearly full: nothing more until the next walk.
    CacheFull,
}

impl OcrAheadState {
    /// Its name in the metrics and the admin API.
    pub fn as_str(&self) -> &'static str {
        match self {
            OcrAheadState::Off => "off",
            OcrAheadState::Idle => "idle",
            OcrAheadState::Waiting => "waiting",
            OcrAheadState::Reading(_) => "reading",
            OcrAheadState::CacheFull => "cache_full",
        }
    }
}

/// The background OCR's work now, and done since the server started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OcrAheadCounts {
    /// Items waiting to have their tracks looked at.
    pub queued: u64,
    pub done: u64,
    pub failed: u64,
    /// Tracks found read already, in the cache: after a restart, those
    /// read before it.
    pub cached: u64,
    /// Files whose every bitmap track is done (read, cached, or in a
    /// language tesseract has no data for): not looked at again until
    /// they change. One with a track that failed or was passed over is
    /// looked at again on the next walk.
    pub settled: u64,
    pub state: OcrAheadState,
}

/// The background OCR's worker.
pub type OcrAhead = AheadWorker<OcrJob>;

/// Picture subtitles read as text in the background.
pub struct OcrJob {
    prober: Arc<Prober>,
    subtitles: Arc<Subtitles>,
    state: Mutex<OcrAheadState>,
    done: Counter,
    failed: Counter,
    cached: Counter,
}

impl OcrAhead {
    /// The background OCR, on if `on` (it runs only while `subtitles.ocr`
    /// is not `never` in effect besides), fed by `walk`.
    pub fn start(
        walk: &Arc<AheadWalk>,
        prober: Arc<Prober>,
        subtitles: Arc<Subtitles>,
        encoding: Encoding,
        on: bool,
    ) -> Arc<Self> {
        let changes = subtitles.changes();
        let job = OcrJob {
            prober,
            subtitles,
            state: Mutex::new(OcrAheadState::Idle),
            done: Counter::default(),
            failed: Counter::default(),
            cached: Counter::default(),
        };
        AheadWorker::spawn(walk, job, encoding, Some(changes), on)
    }

    /// The work now, and what was done.
    pub fn counts(&self) -> OcrAheadCounts {
        let job = self.job();
        OcrAheadCounts {
            queued: self.queued(),
            done: job.done.get(),
            failed: job.failed.get(),
            cached: job.cached.get(),
            settled: self.settled(),
            // Turned off, or `never` in effect, whatever it was doing.
            state: if self.on() {
                job.state.lock().clone()
            } else {
                OcrAheadState::Off
            },
        }
    }
}

impl AheadJob for OcrJob {
    const WHAT: &'static str = "picture subtitles read in the background";
    // A PGS or VobSub file beside a film is read too.
    const SIDECARS: bool = true;

    /// Not in `never` in effect (as the mode set says, or while a
    /// required decoder check has not passed), and tesseract has a
    /// language: with none, no track can be read, and a walk would only
    /// probe every file, settle none, and do it again next time.
    fn wanted(&self) -> bool {
        self.subtitles.mode() != OcrMode::Never && !self.subtitles.ocr().languages().is_empty()
    }

    fn work<'a>(
        &'a self,
        worker: &'a OcrAhead,
        id: &'a MediaId,
        path: &'a Path,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            // A walk after the cache was full starts afresh.
            self.set_state(OcrAheadState::Idle);
            let settled = self.read(worker, id, path).await;
            let mut state = self.state.lock();
            if *state != OcrAheadState::CacheFull {
                *state = OcrAheadState::Idle;
            }
            settled
        })
    }
}

impl OcrJob {
    fn set_state(&self, state: OcrAheadState) {
        *self.state.lock() = state;
    }

    /// Whether the background must wait: a conversion runs or a playback
    /// is being prepared, a playback's OCR waits or runs, or tracks wait
    /// to be read ahead.
    fn must_wait(&self, worker: &OcrAhead) -> bool {
        worker.encoding().running() > 0 || self.subtitles.busy_for_background()
    }

    /// Resolves once the background must wait, or is turned off or
    /// stopped: what stops the track being read.
    async fn until_it_must_wait(&self, worker: &OcrAhead) {
        worker
            .wait_for(Some(self.subtitles.changes()), || {
                self.must_wait(worker) || !worker.going()
            })
            .await;
    }

    /// Wait while the background must; whether it may go on.
    async fn wait_its_turn(&self, worker: &OcrAhead) -> bool {
        if self.must_wait(worker) {
            self.set_state(OcrAheadState::Waiting);
        }
        worker
            .wait_for(Some(self.subtitles.changes()), || {
                !worker.going() || !self.must_wait(worker)
            })
            .await;
        worker.going()
    }

    /// Read `path`'s bitmap tracks not in the cache, one at a time;
    /// whether every one is done for good.
    async fn read(&self, worker: &OcrAhead, id: &MediaId, path: &Path) -> bool {
        // Before the probe too: finding out a file has nothing to read
        // runs ffprobe, which is foreground work's disk and CPU as well.
        if !self.wait_its_turn(worker).await {
            return false;
        }
        let descriptor = match self.prober.describe_idle(path).await {
            Ok(descriptor) => descriptor,
            Err(e) => {
                tracing::debug!(%id, error = %e, "cannot describe a file to read its picture subtitles");
                return false;
            }
        };
        // Whether every track is done for good; else the next walk looks
        // again (a failed one waits out its backoff, `Subtitles`').
        let mut settled = true;
        for stream in descriptor
            .subtitles
            .iter()
            .filter(|s| s.kind == SubtitleKind::Bitmap)
        {
            // Stopped part-way, a track is read again once it may be.
            loop {
                if !self.wait_its_turn(worker).await {
                    return false;
                }
                if !self.subtitles.room_for_background() {
                    tracing::info!(
                        "the subtitle cache is nearly full: no more picture subtitles read in the background until the next walk"
                    );
                    worker.clear();
                    self.set_state(OcrAheadState::CacheFull);
                    return false;
                }
                self.set_state(OcrAheadState::Reading(id.clone()));
                let source = TextSource {
                    path,
                    stream,
                    to: SubtitleFormat::Srt,
                };
                let read = self
                    .subtitles
                    .read_in_background(source, self.until_it_must_wait(worker))
                    .await;
                match read {
                    Background::Done => self.done.inc(),
                    Background::Failed => {
                        self.failed.inc();
                        settled = false;
                    }
                    Background::Cached => self.cached.inc(),
                    // No data for its language: nothing a later walk
                    // does differently, until tesseract changes (a
                    // restart).
                    Background::NoLanguage => {}
                    Background::Skipped => settled = false,
                    Background::Stopped => {
                        self.set_state(OcrAheadState::Waiting);
                        continue;
                    }
                }
                break;
            }
        }
        settled
    }
}
