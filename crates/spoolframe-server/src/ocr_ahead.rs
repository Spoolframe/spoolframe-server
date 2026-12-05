//! Picture subtitles read as text in the background, ahead of any play:
//! every bitmap track (PGS, VobSub, DVB) of every library, in a language
//! tesseract reads, so no playback waits on its OCR. A Blu-ray's PGS
//! track took 24–68 s on production, and its playback waited.
//!
//! It runs while `subtitles.ocr` is `always` or `if_not_supported`;
//! `never` reads nothing. The order is the keyframes read ahead's
//! ([`crate::index_ahead`], its walk shared): the catalog's newest items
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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use spoolframe_catalog::Catalog;
use spoolframe_media::{Prober, SubtitleKind};
use spoolframe_types::{MediaId, MediaKind, SubtitleFormat};
use tokio::sync::{Notify, watch};

use crate::encode::Encoding;
use crate::index_ahead::{Queue, Walked, sweep_loop};
use crate::metrics::Counter;
use crate::previews::ahead::LibraryEpisodes;
use crate::subtitles::{Background, Subtitles, TextSource};

/// How often a wait looks again at whether a playback's OCR is over.
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// What the tracks are found and read with.
pub struct OcrAheadSources {
    pub catalog: Arc<dyn Catalog>,
    /// A TV library's episodes in pages; `None` walks show by show.
    pub episodes: Option<Arc<dyn LibraryEpisodes>>,
    pub prober: Arc<Prober>,
    pub subtitles: Arc<Subtitles>,
    /// The conversions running and playbacks being prepared.
    pub encoding: Encoding,
    /// The catalog's changes, when it tells them: every library is walked
    /// again.
    pub changes: Option<watch::Receiver<u64>>,
}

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

/// The file as it was when it was last looked at: its size and its
/// modification time, ns.
type Seen = (u64, u128);

pub struct OcrAhead {
    sources: OcrAheadSources,
    on: AtomicBool,
    stopped: AtomicBool,
    queue: Mutex<Queue>,
    /// Woken when anything is queued, the switch changes, or the work
    /// stops.
    wake: Arc<Notify>,
    /// Files whose every track was looked at, as they were then. Not
    /// looked at again until they change or the server restarts.
    seen: Mutex<HashMap<PathBuf, Seen>>,
    state: Mutex<OcrAheadState>,
    done: Counter,
    failed: Counter,
    cached: Counter,
}

impl std::fmt::Debug for OcrAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OcrAhead")
            .field("on", &self.on)
            .finish_non_exhaustive()
    }
}

impl Walked for OcrAhead {
    const WHAT: &'static str = "items queued for picture subtitles read in the background";

    fn walk_on(&self) -> bool {
        self.on()
    }

    fn walk_stopped(&self) -> bool {
        self.stopped()
    }

    fn walk_catalog(&self) -> (&dyn Catalog, Option<&dyn LibraryEpisodes>) {
        (
            self.sources.catalog.as_ref(),
            self.sources.episodes.as_deref(),
        )
    }

    fn walk_queue(&self, ids: Vec<MediaId>) {
        let ids = ids
            .into_iter()
            .filter(|id| matches!(id.kind(), MediaKind::Movie | MediaKind::Episode));
        self.queue.lock().ahead_of_the_rest(ids);
        // A walk is a fresh start for a cache that was full.
        let mut state = self.state.lock();
        if *state == OcrAheadState::CacheFull {
            *state = OcrAheadState::Idle;
        }
        drop(state);
        self.wake.notify_waiters();
    }
}

impl OcrAhead {
    /// The background OCR, on if `on` (`subtitles.ocr` is not `never`),
    /// with its walk and its worker started.
    pub fn start(sources: OcrAheadSources, on: bool) -> Arc<Self> {
        let encoding = sources.encoding.watch();
        let changes = sources.changes.clone();
        let ahead = Arc::new(Self {
            sources,
            on: AtomicBool::new(on),
            stopped: AtomicBool::new(false),
            queue: Mutex::default(),
            wake: Arc::default(),
            seen: Mutex::default(),
            state: Mutex::new(if on {
                OcrAheadState::Idle
            } else {
                OcrAheadState::Off
            }),
            done: Counter::default(),
            failed: Counter::default(),
            cached: Counter::default(),
        });
        tokio::spawn(sweep_loop(
            Arc::downgrade(&ahead),
            ahead.wake.clone(),
            changes,
        ));
        tokio::spawn(work_loop(
            Arc::downgrade(&ahead),
            ahead.wake.clone(),
            encoding,
        ));
        ahead
    }

    /// Whether tracks are read in the background.
    pub fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    /// Read from now on, or not: off empties the queue and stops the
    /// track being read; on walks every library at once.
    pub fn set_on(&self, on: bool) {
        if self.on.swap(on, Ordering::SeqCst) != on {
            tracing::info!(on, "picture subtitles read in the background");
        }
        if !on {
            self.queue.lock().clear();
            *self.state.lock() = OcrAheadState::Off;
        }
        self.wake.notify_waiters();
    }

    /// Read nothing more, and stop the track being read: for a stopping
    /// server.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.queue.lock().clear();
        self.wake.notify_waiters();
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// The work now, and what was done.
    pub fn counts(&self) -> OcrAheadCounts {
        OcrAheadCounts {
            queued: self.queue.lock().len() as u64,
            done: self.done.get(),
            failed: self.failed.get(),
            cached: self.cached.get(),
            settled: self.seen.lock().len() as u64,
            // Turned off, or `never` in effect, whatever it was doing.
            state: if self.on() {
                self.state.lock().clone()
            } else {
                OcrAheadState::Off
            },
        }
    }

    fn set_state(&self, state: OcrAheadState) {
        *self.state.lock() = state;
    }

    /// Whether the background must wait: a conversion runs or a playback
    /// is being prepared, a playback's OCR waits or runs, or tracks wait
    /// to be read ahead.
    fn must_wait(&self) -> bool {
        self.sources.encoding.running() > 0 || self.sources.subtitles.busy_for_background()
    }

    /// Resolves once the background must wait ([`OcrAhead::must_wait`]),
    /// or is turned off or stopped: what stops the track being read.
    async fn until_it_must_wait(&self) {
        let mut encoding = self.sources.encoding.watch();
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.must_wait() || self.stopped() || !self.on() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep(LOOK_AGAIN) => {}
                _ = encoding.changed() => {}
                () = &mut woken => {}
            }
        }
    }

    /// Wait while the background must; whether it may go on (on, and not
    /// stopped).
    async fn wait_its_turn(&self) -> bool {
        let mut encoding = self.sources.encoding.watch();
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.stopped() || !self.on() {
                return false;
            }
            if !self.must_wait() {
                return true;
            }
            self.set_state(OcrAheadState::Waiting);
            tokio::select! {
                () = tokio::time::sleep(LOOK_AGAIN) => {}
                _ = encoding.changed() => {}
                () = &mut woken => {}
            }
        }
    }

    /// Read `id`'s bitmap tracks not in the cache, one at a time, if its
    /// file was not looked at as it is now.
    async fn work(&self, id: &MediaId) {
        let path = match self.sources.catalog.media_path(id).await {
            Ok(path) => path,
            // Plex or the mount is away: the next walk asks again.
            Err(e) => {
                tracing::debug!(%id, error = %e, "no file to read picture subtitles of");
                return;
            }
        };
        let Ok(now) = crate::files::stamp(&path).await else {
            return;
        };
        if self.seen.lock().get(&path) == Some(&now) {
            return;
        }
        let descriptor = match self.sources.prober.describe_idle(&path).await {
            Ok(descriptor) => descriptor,
            Err(e) => {
                tracing::debug!(%id, error = %e, "cannot describe a file to read its picture subtitles");
                return;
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
                if !self.wait_its_turn().await {
                    return;
                }
                if !self.sources.subtitles.room_for_background().await {
                    tracing::info!(
                        "the subtitle cache is nearly full: no more picture subtitles read in the background until the next walk"
                    );
                    self.queue.lock().clear();
                    self.set_state(OcrAheadState::CacheFull);
                    return;
                }
                self.set_state(OcrAheadState::Reading(id.clone()));
                let source = TextSource {
                    path: &path,
                    stream,
                    to: SubtitleFormat::Srt,
                };
                let read = self
                    .sources
                    .subtitles
                    .read_in_background(source, self.until_it_must_wait())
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
        if settled {
            self.seen.lock().insert(path, now);
        }
    }
}

impl Drop for OcrAhead {
    fn drop(&mut self) {
        // The loops hold only a weak reference: wake them to find that
        // the work is gone, and end.
        self.wake.notify_waiters();
    }
}

/// Read the queued items one at a time, for as long as the work exists.
async fn work_loop(ahead: Weak<OcrAhead>, wake: Arc<Notify>, mut encoding: watch::Receiver<usize>) {
    loop {
        let woken = wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(now) = ahead.upgrade() else {
            return;
        };
        if now.stopped() {
            return;
        }
        let next = now.on().then(|| now.queue.lock().pop()).flatten();
        let Some(id) = next else {
            let state = now.state.lock().clone();
            if now.on() && !matches!(state, OcrAheadState::CacheFull) {
                now.set_state(OcrAheadState::Idle);
            }
            drop(now);
            tokio::select! {
                () = &mut woken => {}
                changed = encoding.changed() => if changed.is_err() {
                    return;
                },
            }
            continue;
        };
        // Turned off or stopped, the track being read is stopped (its
        // tools killed) and the work ends: never dropped part-way, which
        // would leave the tools running.
        now.work(&id).await;
    }
}
