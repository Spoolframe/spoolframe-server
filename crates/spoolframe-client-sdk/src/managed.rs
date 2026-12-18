//! Playback ownership independent of any UI or media engine.
//!
//! Clones share a handle. Recovery replaces it for readers, progress and controls
//! together. Call `finish`/`close` before shutting down the runtime: Drop cleanup
//! is best effort and cannot run after runtime shutdown.
//!
//! # Resuming a playback the server ended
//!
//! The server ends a playback it has not heard from for a while (a long
//! pause), when it restarts, and when it lets a device's playbacks go. The
//! next use of the old handle is [`SdkError::PlaybackExpired`]. A
//! [`ManagedPlayback`] then starts the item again with the tracks and
//! options it was opened with, at the last known position, swaps the new
//! handle in behind every clone, and tries the operation once more:
//!
//! - direct reads, HLS playlists, HLS segments read from offset 0,
//!   progress reports, seeks, subtitle changes and `finish` go on with no
//!   error. An HLS resume starts at the segment asked for: segments are
//!   numbered on the item's own time, so the playlist does not change;
//! - a progressive read ([`ManagedPlayback::read_chunk`]) and the rest of
//!   an HLS segment read part-way get [`SdkError::PlaybackResumed`]: a new
//!   encode's bytes do not continue the old one's.
//!
//! It does not resume a playback the app closed ([`SdkError::PlaybackClosed`]),
//! one whose start is refused for good (signed out, no longer served,
//! cannot play, stopped by an admin: that error, every time after), one
//! whose new plan plays differently ([`SdkError::PlaybackChanged`]), or
//! more than [`ManagedPlayback::MAX_RESUMES`] times in
//! [`ManagedPlayback::RESUME_WINDOW`] ([`SdkError::PlaybackExpired`]).
use crate::call_scope::in_this_call;
use crate::{
    Chunk, ChunkStream, Playback, PlaybackChange, PlaybackOptions, PlaybackQuality, SdkError,
    Session, Subtitle,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use spoolframe_protocol::{BitmapSubtitles, ManifestKind, PlaybackHandle, PlaybackPlan, Selection};
use spoolframe_types::{MediaId, MediaKind};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use tokio::time::Instant;

mod cadence;
mod choice;
mod events;
mod next;
mod owed;
mod player_session;
mod relink;
mod revival;
mod routed;
pub(crate) mod seek_gate;
mod stall;
mod subtitle_file;
pub use cadence::PlayerState;
pub use events::PlaybackEvent;
pub use owed::Reacquire;
pub use player_session::PlayerSession;
pub use revival::{PlaybackStopped, RestartCause};
pub use subtitle_file::SubtitleFile;

/// What a re-plan of a playing playback goes with
/// ([`PlaybackBackend::subtitle`], [`PlaybackBackend::change_quality`],
/// [`PlaybackBackend::limit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replan {
    /// How a picked bitmap subtitle is shown.
    pub bitmap: BitmapSubtitles,
    /// Where the viewer is: a converted playback's encode starts again
    /// here.
    pub position: Duration,
    /// The display the playback was opened for
    /// ([`PlaybackOptions::display`]); `None` is the screen the app said
    /// last ([`crate::Client::set_display`]).
    pub display: Option<spoolframe_types::DisplayCapabilities>,
}

/// The track a viewer picked mid-play ([`ManagedPlayback::change_subtitle`],
/// [`ManagedPlayback::change_audio`]).
#[derive(Debug, Clone, Copy)]
enum TrackPick {
    /// A subtitle track, or none.
    Subtitle(Option<u32>),
    /// An audio track.
    Audio(u32),
}

impl TrackPick {
    /// Set the picked track in `selection`, leaving the other one as is.
    fn apply(self, selection: &mut Selection) {
        match self {
            Self::Subtitle(selected) => selection.subtitle = selected,
            Self::Audio(audio) => selection.audio = Some(audio),
        }
    }
}

/// Small transport port for media adapters and deterministic client tests.
///
/// Every method playback reaches has no default (the subtitle file, a
/// stall, a track change, a re-plan, the route), so a backend that misses
/// one fails to compile rather than mid-playback.
#[async_trait]
pub trait PlaybackBackend: Send + Sync + 'static {
    async fn start(
        &self,
        item: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<Playback, SdkError>;
    async fn read(
        &self,
        handle: &PlaybackHandle,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, SdkError>;
    async fn read_chunk(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError>;
    async fn seek(&self, handle: &PlaybackHandle, position: Duration) -> Result<u32, SdkError>;
    async fn subtitle(
        &self,
        handle: &PlaybackHandle,
        selected: Option<u32>,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError>;
    async fn progress(&self, handle: &PlaybackHandle, position: Duration) -> Result<(), SdkError>;
    async fn stop(&self, handle: &PlaybackHandle) -> Result<(), SdkError>;
    /// The app's own end of the playback on `handle`, its current one: a
    /// [`ManagedPlayback::close`] or `finish`, or a drop of it. `last` is
    /// where the player was, and since when ([`Place`]), unless that is
    /// saved by item already. The
    /// stops a restart sends for the handle it replaced, and the stop sent
    /// again later for one the link could not carry, are [`Self::stop`].
    /// The default is that stop, saving nothing; a backend whose stop
    /// leaves the user's own server without the last position saves
    /// `last` here, and says so ([`Ended::saved`]).
    async fn end(&self, handle: &PlaybackHandle, last: Option<Place>) -> Ended {
        let _ = last;
        Ended {
            stopped: self.stop(handle).await,
            saved: false,
        }
    }
    /// Whether [`Self::end`] of `handle` saves the last place itself, by
    /// item and with its age. The playback then sends no last report of
    /// its own at its end, and whatever becomes of that save, its stop's
    /// answer is its end's: a report by item would be written whatever was
    /// watched since, where the save is refused. `false` by default: the
    /// last position is reported on the handle, then the stop.
    fn end_saves(&self, handle: &PlaybackHandle) -> bool {
        let _ = handle;
        false
    }
    /// Plan the playback again for the quality the viewer chose
    /// ([`Session::change_quality`]). A backend that cannot keeps the
    /// default, which refuses.
    async fn change_quality(
        &self,
        handle: &PlaybackHandle,
        quality: PlaybackQuality,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let _ = (handle, quality, replan);
        Err(SdkError::InvalidInput(
            "this playback backend cannot change a playback's quality".into(),
        ))
    }
    /// Another audio track for the playback ([`Session::change_audio`]).
    /// A backend that cannot keeps the default, which refuses as a server
    /// without the feature does.
    async fn audio(
        &self,
        handle: &PlaybackHandle,
        audio: u32,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let _ = (handle, audio, replan);
        Err(SdkError::FeatureOff {
            feature: spoolframe_protocol::Feature::ChangeAudio,
        })
    }
    /// Plan the playback again for a link found slow
    /// ([`Session::limit_playback`]). A backend with no link keeps the
    /// default, which refuses.
    async fn limit(
        &self,
        handle: &PlaybackHandle,
        link_bitrate: u64,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let _ = (handle, link_bitrate, replan);
        Err(SdkError::InvalidInput(
            "this playback backend cannot plan for its link".into(),
        ))
    }
    /// Experimental: the playback's HTTP URL
    /// ([`Session::http_playback_url`]). A backend with no server keeps
    /// the default: off.
    async fn http_playback_url(
        &self,
        handle: &PlaybackHandle,
    ) -> Result<crate::HttpPlayback, SdkError> {
        let _ = handle;
        Ok(crate::HttpPlayback::Refused(
            crate::HttpPlaybackRefusal::Off,
        ))
    }
    /// An HLS playlist ([`Session::manifest`]). A backend with no HLS
    /// keeps the default, which refuses.
    async fn manifest(
        &self,
        handle: &PlaybackHandle,
        kind: ManifestKind,
        variant: u32,
    ) -> Result<String, SdkError> {
        let _ = (handle, kind, variant);
        Err(no_hls())
    }
    /// Part of HLS segment `n` of rung `variant` ([`Session::read_segment`]).
    async fn read_segment(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        let _ = (handle, epoch, variant, n, offset, length);
        Err(no_hls())
    }
    /// [`Self::read_segment`], its bytes handed on as they arrive
    /// ([`Session::read_segment_stream`]). A backend that reads
    /// whole keeps the default: its chunk, as one piece.
    async fn open_segment(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        self.read_segment(handle, epoch, variant, n, offset, length)
            .await
            .map(ChunkStream::from)
    }
    /// [`Self::read`], its bytes handed on as they arrive
    /// ([`Session::read_stream`]). A backend that reads whole keeps the
    /// default: its bytes, as one piece, of a size it does not know (0);
    /// [`ManagedPlayback::read_stream`] says the playback's.
    async fn open_read(
        &self,
        handle: &PlaybackHandle,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        self.read(handle, offset, length)
            .await
            .map(|bytes| ChunkStream::whole(bytes, 0))
    }
    /// [`Self::read_chunk`], its bytes handed on as they arrive
    /// ([`Session::read_chunk_stream`]). A backend that reads whole
    /// keeps the default: its chunk, as one piece.
    async fn open_chunk(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        self.read_chunk(handle, epoch, offset, length)
            .await
            .map(ChunkStream::from)
    }
    /// Save where the viewer stopped in `item`, with no playback
    /// ([`crate::On::save_position`]): the end of a playback the server
    /// ended. A backend or server that cannot keeps the default,
    /// [`SdkError::FeatureOff`]: a `finish` then resumes the playback to
    /// save it, and a close drops it. `place` says since when the viewer
    /// was there: the save goes with that age, taken as it is sent, so one
    /// that comes late is not written over what was watched since
    /// ([`crate::On::save_position_as_of`]).
    async fn save_position(&self, item: &MediaId, place: Place) -> Result<(), SdkError> {
        let _ = (item, place);
        Err(SdkError::FeatureOff {
            feature: spoolframe_protocol::Feature::SavePosition,
        })
    }
    /// The backend again, later, without holding it now: what sends a
    /// stop the link could not carry after the app gave the playback up
    /// ([`ManagedPlayback::close`]), and must not keep a client open for
    /// half an hour. `None`, the default, has that task hold the backend
    /// itself: a backend with no client to keep open.
    fn reacquire(&self) -> Option<Reacquire> {
        None
    }
    /// The session the item after this backend's playback opens through
    /// ([`ManagedPlayback::open_next`]); `None` opens it through this
    /// backend.
    fn next_session(&self) -> Option<Session> {
        None
    }
    // The six below have no default: playback reaches each of them
    // (the subtitle file, a stall, a track change, a re-plan), and a
    // default that refused would compile and only fail mid-playback. A
    // backend with nothing to give says so itself: `None`, or an error.

    /// How fast the link to the server carries media, for the
    /// direct reader to feed; `None` with no link.
    fn link_meter(&self) -> Option<Arc<crate::LinkMeter>>;
    /// Playbacks whose share of the server's uplink changed: a
    /// managed playback in Auto plans itself again on its own; `None`
    /// with no server.
    fn shares(&self) -> Option<broadcast::Receiver<PlaybackShare>>;
    /// Keep `selection` for the item's series or movie
    /// ([`Session::set_track_override`]).
    async fn set_track_override(
        &self,
        item: &MediaId,
        selection: Selection,
    ) -> Result<(), SdkError>;
    /// The playback's subtitle file, whole ([`Session::read_subtitle`]).
    async fn read_subtitle(&self, handle: &PlaybackHandle) -> Result<Subtitle, SdkError>;
    /// The server's subtitle timing changes, and the server's key they
    /// name: a managed playback follows its own track's; `None` with no
    /// server.
    fn subtitle_timings(
        &self,
    ) -> Option<(
        spoolframe_protocol::EndpointKey,
        broadcast::Receiver<crate::SubtitleTimingEvent>,
    )>;
    /// How a paired server's item plays now
    /// ([`ManagedPlayback::route`]); `None` for any other backend.
    fn route(&self) -> Option<crate::RemoteMode>;
    /// HLS subtitle segment `n` ([`Session::read_subtitle_segment`]).
    async fn subtitle_segment(
        &self,
        handle: &PlaybackHandle,
        n: u32,
    ) -> Result<Subtitle, SdkError> {
        let _ = (handle, n);
        Err(no_hls())
    }
    /// The connection state of the server it plays from: a managed
    /// playback that plays when a new connection replaces a lost one asks
    /// the server whether it still holds it, by a position report, and
    /// is resumed if it does not ([`relink`]). Called again when the
    /// watch ends, as the client replaced the server's link. `None`, the
    /// default, with no link to follow.
    fn connection(&self) -> Option<crate::StateWatch> {
        None
    }
}

fn no_hls() -> SdkError {
    SdkError::InvalidInput("this playback backend has no HLS".into())
}

#[async_trait]
impl PlaybackBackend for Session {
    fn next_session(&self) -> Option<Session> {
        Some(self.clone())
    }
    async fn start(
        &self,
        item: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<Playback, SdkError> {
        self.start_playback_with(item, selection, options).await
    }
    async fn read(&self, h: &PlaybackHandle, o: u64, n: u64) -> Result<Vec<u8>, SdkError> {
        self.read(h, o, n).await
    }
    async fn read_chunk(
        &self,
        h: &PlaybackHandle,
        e: u32,
        o: u64,
        n: u64,
    ) -> Result<Chunk, SdkError> {
        self.read_chunk(h, e, o, n).await
    }
    async fn seek(&self, h: &PlaybackHandle, p: Duration) -> Result<u32, SdkError> {
        self.seek_playback(h, p).await
    }
    async fn subtitle(
        &self,
        h: &PlaybackHandle,
        s: Option<u32>,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        self.change_subtitle_on(h, s, replan).await
    }
    async fn progress(&self, h: &PlaybackHandle, p: Duration) -> Result<(), SdkError> {
        self.update_progress(h, p).await
    }
    async fn stop(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
        self.stop_playback(h).await
    }
    async fn save_position(&self, item: &MediaId, place: Place) -> Result<(), SdkError> {
        self.feature::<crate::gate::SavePosition>()?
            .save_place(item, place)
            .await
    }
    fn reacquire(&self) -> Option<Reacquire> {
        let weak = crate::session::WeakSession::of(self);
        Some(Box::new(move || {
            weak.upgrade()
                .map(|session| Arc::new(session) as Arc<dyn PlaybackBackend>)
        }))
    }
    async fn limit(
        &self,
        h: &PlaybackHandle,
        l: u64,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        self.limit_playback_on(h, l, replan).await
    }
    async fn change_quality(
        &self,
        h: &PlaybackHandle,
        q: PlaybackQuality,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        self.change_quality_on(h, q, replan).await
    }
    async fn audio(
        &self,
        h: &PlaybackHandle,
        a: u32,
        replan: &Replan,
    ) -> Result<PlaybackChange, SdkError> {
        self.change_audio_on(h, a, replan).await
    }
    async fn manifest(
        &self,
        h: &PlaybackHandle,
        k: ManifestKind,
        v: u32,
    ) -> Result<String, SdkError> {
        Session::manifest(self, h, k, v).await
    }
    async fn http_playback_url(&self, h: &PlaybackHandle) -> Result<crate::HttpPlayback, SdkError> {
        Session::http_playback_url(self, h).await
    }
    async fn read_segment(
        &self,
        h: &PlaybackHandle,
        e: u32,
        v: u32,
        n: u32,
        o: u64,
        l: u64,
    ) -> Result<Chunk, SdkError> {
        Session::read_segment(self, h, e, v, n, o, l).await
    }
    async fn subtitle_segment(&self, h: &PlaybackHandle, n: u32) -> Result<Subtitle, SdkError> {
        self.read_subtitle_segment(h, n).await
    }
    async fn read_subtitle(&self, h: &PlaybackHandle) -> Result<Subtitle, SdkError> {
        Session::read_subtitle(self, h).await
    }
    async fn set_track_override(&self, item: &MediaId, s: Selection) -> Result<(), SdkError> {
        Session::set_track_override(self, item, s).await
    }
    async fn open_segment(
        &self,
        h: &PlaybackHandle,
        e: u32,
        v: u32,
        n: u32,
        o: u64,
        l: u64,
    ) -> Result<ChunkStream, SdkError> {
        Session::read_segment_stream(self, h, e, v, n, o, l).await
    }
    async fn open_read(&self, h: &PlaybackHandle, o: u64, l: u64) -> Result<ChunkStream, SdkError> {
        Session::read_stream(self, h, o, l).await
    }
    async fn open_chunk(
        &self,
        h: &PlaybackHandle,
        e: u32,
        o: u64,
        l: u64,
    ) -> Result<ChunkStream, SdkError> {
        Session::read_chunk_stream(self, h, e, o, l).await
    }
    fn link_meter(&self) -> Option<Arc<crate::LinkMeter>> {
        Some(self.client.link(self.server).meter())
    }
    fn shares(&self) -> Option<broadcast::Receiver<PlaybackShare>> {
        Some(self.client.inner.shares.subscribe())
    }
    fn subtitle_timings(
        &self,
    ) -> Option<(
        spoolframe_protocol::EndpointKey,
        broadcast::Receiver<crate::SubtitleTimingEvent>,
    )> {
        Some((
            crate::client::endpoint_key(&self.server),
            self.client.subtitle_timing_events(),
        ))
    }
    /// The user's own server's item: no route.
    fn route(&self) -> Option<crate::RemoteMode> {
        None
    }
    fn connection(&self) -> Option<crate::StateWatch> {
        Some(self.client.link(self.server).watch())
    }
}

struct State {
    playback: Playback,
    selection: Option<Selection>,
    options: PlaybackOptions,
    pending: Option<Pending>,
    /// When a report was last sent: a report waits its turn from then
    /// ([`ManagedPlayback::report_position`]).
    reported: Option<Instant>,
    /// `pending` does not wait its turn: a seek, a pause, a new playback.
    report_now: bool,
    /// Where the viewer last was: reported, sought to, or where a subtitle
    /// change restarted the encode. A resume starts there.
    position: Option<Duration>,
    /// One more each time the player says where it is
    /// ([`ManagedPlayback::set_state`], [`ManagedPlayback::report_position`]).
    /// A re-plan that took `position` before its answer came puts it back
    /// only if this has not moved since ([`State::replanned_at`]): one
    /// that put back the place it began at undid what the player said
    /// while it waited, and a stop right after sent that old place.
    moved: u64,
    /// Where each HLS segment starts (segment `n` at `[n - 1]`), from the
    /// media playlist last read: a segment read says where the player is.
    segments: Vec<Duration>,
    /// One more each time the player must move ([`moves_player`]): the
    /// encode replaced with the handle (a resume), or under it (a seek, a subtitle or quality
    /// change, a re-plan for the link), as the server serves segments by
    /// number from its encode now. Only [`State::set_playback`] moves it,
    /// and [`Inner::generation`] with it.
    generation: u64,
    /// What each HLS segment (by rung and number) was last opened from
    /// offset 0 under, for a read of its rest that names no
    /// reader ([`ManagedPlayback::read_segment`] and
    /// [`ManagedPlayback::segment_stream`] from past 0): the rest must
    /// come from the same encode. One entry per segment, so with two
    /// readers of it in different encodes it holds the last to open; a
    /// [`SegmentStream`] reads on with [`SegmentStream::reopen`], which
    /// checks its own.
    segment_reads: HashMap<(u32, u32), Opened>,
    /// Where a resume (not a seek) started the current handle: a reader of
    /// an older handle is told so.
    resumed_at: Option<Duration>,
    /// When the resumes of the last [`ManagedPlayback::RESUME_WINDOW`]
    /// were asked for, oldest first.
    resumes: VecDeque<Instant>,
    /// Why the playback is over for good: a resume refused for a reason
    /// that starting again would not change.
    ended: Option<SdkError>,
    finishing: bool,
    closed: bool,
    /// The server ended the playback while its player was paused (or
    /// never said it plays): a pause's report, or a keep-alive, found it
    /// ended. Nothing is started for it, and a paused tick sends nothing,
    /// until the player plays, a read or a control resumes it, or it is
    /// started again ([`ManagedPlayback::set_state`]).
    server_ended: bool,
    /// The place last saved by item: on a playback the server ended (a
    /// paused one's keep-alive, or the last report of a `finish` or
    /// `close`), or where a playback whose end saves by item paused
    /// ([`ManagedPlayback::save_pause_locked`]). The same visit is not
    /// saved again, and counts as saved at the end, a paused player's
    /// jitter off it too. A visit, not a position: the player back at a
    /// position it was saved at, after it moved on, is somewhere new, and
    /// saved again. Cleared when the playback is started again.
    saved_by_item: Option<Place>,
    /// `position`, and since when the player has been there: set with it
    /// ([`State::set_position`]). What a save by item is aged by.
    place: Option<Place>,
    /// A `finish` resumes the playback to save its position, on a server
    /// that cannot save one without: the one start while `finishing`.
    finish_resume: bool,
    /// The last few whole HLS segments read: their bytes and their time,
    /// what the stream needs of the link.
    recent_segments: VecDeque<(u64, Duration)>,
    /// When a slow link last made this ask to be planned again for it.
    limit_asked: Option<std::time::Instant>,
    /// The share of the server's uplink it was last told.
    share: Option<PlaybackShare>,
    /// What the app's player last said it does ([`ManagedPlayback::set_state`]);
    /// `None` until it says.
    player: Option<PlayerState>,
    /// When the server last heard from this playback: a read or a report.
    contact: Instant,
    /// When the user's own server last took a report or a save of this
    /// playback, or one was last tried while paused: what a paired
    /// server's film played from there keeps its play there open by
    /// ([`ManagedPlayback::keep_home`]).
    home_heard: Instant,
    /// The last of [`ManagedPlayback::keep_home`]'s saves failed: the app
    /// was told of the first, and is not told again each minute until one
    /// goes through.
    home_failing: bool,
    /// When bytes were last read of it.
    read_at: Instant,
    /// Since when it has played without a pause or a restart: the
    /// restart budget is whole again after [`ManagedPlayback::REFILL_AFTER`].
    playing_since: Option<Instant>,
    /// Whether an idle playback must be used to stay alive. A server that
    /// keeps paused playbacks needs no keep-alive.
    keepalive_needed: bool,
    /// A stall the app reported made this ask to be planned for the link.
    stall_limited: bool,
    /// Each subtitle track's timing, as the server last said.
    timings: HashMap<u32, spoolframe_types::SubtitleTiming>,
    /// A seek the player has not landed yet: positions until it does are
    /// reported as its target ([`ManagedPlayback::seek_started`]).
    gate: seek_gate::SeekGate,
}

/// Whether a player reading `before` must move to `after`, made of it
/// since: another plan, another encode of it, or the playback started
/// again under a new handle. The player gets a new reader of `after`
/// where the viewer was. [`ManagedPlayback::generation`] goes up on each.
pub fn moves_player(before: &Playback, after: &Playback) -> bool {
    before.plan != after.plan || before.epoch != after.epoch || before.handle != after.handle
}

impl State {
    /// Whether where the player was is saved by item already
    /// ([`State::saved_by_item`]).
    fn position_saved(&self) -> bool {
        self.place.is_some_and(|place| self.visit_saved(&place))
    }
    /// Whether `place`'s visit is the one saved by item last.
    fn visit_saved(&self, place: &Place) -> bool {
        self.saved_by_item
            .is_some_and(|saved| saved.same_visit(place))
    }
    /// Where the player is at `position` ([`State::place_of`]), to send,
    /// marked paused if the player is.
    fn pending_at(&self, position: Duration) -> Pending {
        Pending {
            place: self.place_of(position),
            paused: self.paused(),
        }
    }
    /// Where the player is now, to send.
    fn queue_here(&mut self) {
        self.pending = self.position.map(|at| self.pending_at(at));
    }
    /// A place went home (or was tried): the next report waits its turn
    /// from now.
    fn took_turn(&mut self) {
        self.reported = Some(Instant::now());
        self.report_now = false;
    }
    /// Where the player was and since when, for a backend's end to save
    /// ([`PlaybackBackend::end`]): `None` when it is saved by item
    /// already.
    fn unsaved_place(&self) -> Option<Place> {
        let position = self.position.filter(|_| !self.position_saved())?;
        Some(self.place_of(position))
    }
    /// The player is at `position`: since now, unless it was there
    /// already.
    fn set_position(&mut self, position: Duration) {
        self.arrive(Place::now(position));
    }
    /// The player got to `place`, unless it was there already: a player
    /// that stays (a pause) has been there since it got there, however
    /// often it says so. Its end, hours later, is as old as the pause, and
    /// is not written over what was watched elsewhere meanwhile.
    fn arrive(&mut self, place: Place) {
        self.position = Some(place.position);
        if self.place.is_none_or(|was| was.position != place.position) {
            self.place = Some(place);
        }
    }
    /// A paused player says it is at `place` again (a tick, or a
    /// `finish`'s last word): within [`ManagedPlayback::BACKWARDS`] of
    /// where it paused, it is the same place, there since the pause.
    fn stay(&mut self, place: Place) {
        match self.place {
            Some(was) if was.position.abs_diff(place.position) < ManagedPlayback::BACKWARDS => {
                self.position = Some(place.position);
                self.place = Some(was.at(place.position));
            }
            _ => self.arrive(place),
        }
    }
    /// Whether the app's player last said it is paused.
    fn paused(&self) -> bool {
        matches!(self.player, Some(crate::PlayerState::Paused { .. }))
    }
    /// Whether the app's player last said it plays.
    fn plays(&self) -> bool {
        matches!(self.player, Some(crate::PlayerState::Playing { .. }))
    }
    /// `position`, and since when the player was there: now, for one that
    /// is not where the player last was.
    fn place_of(&self, position: Duration) -> Place {
        self.place
            .filter(|place| place.position == position)
            .unwrap_or_else(|| Place::now(position))
    }
    /// A re-plan at `position`, taken when [`State::moved`] was `seen`,
    /// came back: the viewer is there, unless the player said otherwise
    /// while it was asked.
    fn replanned_at(&mut self, position: Duration, seen: u64) {
        if self.moved == seen {
            self.set_position(position);
        }
    }

    /// How long `pending` waits for its turn.
    fn report_wait(&self) -> Duration {
        match self.reported {
            Some(reported) if self.pending.is_some() && !self.report_now => (reported
                + ManagedPlayback::PROGRESS_EVERY)
                .saturating_duration_since(Instant::now()),
            _ => Duration::ZERO,
        }
    }

    /// The playback as it is now: the generation goes up where it moves
    /// the player ([`moves_player`]), in `generation` too.
    fn set_playback(&mut self, next: Playback, generation: &AtomicU64) {
        if moves_player(&self.playback, &next) {
            self.generation += 1;
            generation.store(self.generation, std::sync::atomic::Ordering::Release);
        }
        self.playback = next;
    }
}

/// What a segment read was opened under: the handle it went to and the
/// playback's generation then, taken together before it was awaited. Its
/// bytes are that encode's, whatever replaced the handle, or the encode
/// under it, while they were on the link.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Opened {
    handle: PlaybackHandle,
    generation: u64,
}

impl Opened {
    fn now(state: &State) -> Self {
        Self {
            handle: state.playback.handle.clone(),
            generation: state.generation,
        }
    }

    /// The playback still runs the encode this was opened in.
    fn current(&self, state: &State) -> bool {
        self.generation == state.generation && self.handle == state.playback.handle
    }
}

struct Inner {
    /// [`State::generation`], to read without the lock
    /// ([`ManagedPlayback::generation`]).
    generation: AtomicU64,
    backend: Arc<dyn PlaybackBackend>,
    item: MediaId,
    state: Mutex<State>,
    control: tokio::sync::Mutex<()>,
    changed: watch::Sender<Playback>,
    errors: broadcast::Sender<SdkError>,
    events: broadcast::Sender<PlaybackEvent>,
    notify: Arc<Notify>,
    runtime: tokio::runtime::Handle,
    /// Never sent: dropped with the playback, which ends the task that
    /// follows the server's share events (B2). That task holds only a
    /// weak reference, so nothing else would wake it.
    gone: watch::Sender<()>,
    /// What keeps a track's bytes as they are read.
    keeper: std::sync::OnceLock<Arc<crate::downloads::Keeper>>,
    /// Where an HLS play's segment reads go to be kept.
    segment_feed: std::sync::OnceLock<crate::downloads::SegmentFeed>,
    /// The read ahead of a kept track's file was started.
    reading_ahead: std::sync::atomic::AtomicBool,
    /// True once its player read a byte, or it ended or was closed: what
    /// opening the next one waits for ([`ManagedPlayback::open_after`]).
    settled: watch::Sender<bool>,
    /// Held from its start until it is closed or dropped, when its backend
    /// is a session's (each way the SDK opens one: [`Session::open_playback`],
    /// [`Session::open_any_playback`]'s paired route, the next item, a
    /// player session): the read back of done downloads waits meanwhile,
    /// so it takes no disk from the playback.
    playing: Mutex<Option<crate::downloads::Busy>>,
}

/// A live playback with shared recovery, bounded progress reporting and cleanup.
#[derive(Clone)]
pub struct ManagedPlayback(Arc<Inner>);

/// One playback's share of the server's uplink, as the server moves it
/// ([`ManagedPlayback::watch_share`]).
pub struct ShareWatch {
    shares: Shares,
    playback: WeakPlayback,
}

/// The server's share events for a playback's session, until the
/// playback is dropped.
struct Shares {
    shares: broadcast::Receiver<PlaybackShare>,
    /// Ends as the playback is dropped.
    gone: watch::Receiver<()>,
}

/// What a playback's [`Shares`] heard next.
enum Heard {
    /// A share event, for any playback of the session.
    Share(PlaybackShare),
    /// Events were missed while behind: one of them may have been this
    /// playback's.
    Missed,
}

impl Shares {
    /// The next share event, or that some were missed; `None` once the
    /// playback or the client is gone.
    async fn hear(&mut self) -> Option<Heard> {
        let received = tokio::select! {
            received = self.shares.recv() => received,
            // Only ever an error: the playback was dropped.
            _ = self.gone.changed() => return None,
        };
        match received {
            Ok(share) => Some(Heard::Share(share)),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Heard::Missed),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }

    /// The next share event, for any playback of the session; `None` once
    /// the playback or the client is gone. Events missed while behind are
    /// skipped.
    async fn recv(&mut self) -> Option<PlaybackShare> {
        loop {
            if let Heard::Share(share) = self.hear().await? {
                return Some(share);
            }
        }
    }
}

/// A [`ManagedPlayback`] held without keeping it
/// ([`ManagedPlayback::downgrade`]).
#[derive(Clone)]
pub struct WeakPlayback(std::sync::Weak<Inner>);

impl std::fmt::Debug for WeakPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WeakPlayback").finish_non_exhaustive()
    }
}

impl WeakPlayback {
    /// The playback, while any clone of it is held.
    pub fn upgrade(&self) -> Option<ManagedPlayback> {
        self.0.upgrade().map(ManagedPlayback)
    }

    /// [`ManagedPlayback::share`]; `None` once the playback is gone too.
    pub fn share(&self) -> Option<PlaybackShare> {
        self.upgrade()?.share()
    }
}

impl std::fmt::Debug for ShareWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareWatch").finish_non_exhaustive()
    }
}

impl ShareWatch {
    /// [`ManagedPlayback::share`]; `None` once the playback is gone too.
    pub fn current(&self) -> Option<PlaybackShare> {
        self.playback.share()
    }

    /// The next move of the playback's share; `None` once the playback
    /// or the client is gone. Moves missed while behind are skipped: the
    /// next one is the share now.
    pub async fn next(&mut self) -> Option<PlaybackShare> {
        loop {
            let share = self.shares.recv().await?;
            if self.playback.upgrade()?.is_handle(&share.handle) {
                return Some(share);
            }
        }
    }
}
impl std::fmt::Debug for ManagedPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ManagedPlayback")
            .field(&self.snapshot())
            .finish()
    }
}

// Owns an admitted start until its caller installs it. A dropped start future
// cannot cancel cleanup: admission and ownership transfer run in a runtime task.
struct Admission {
    backend: Arc<dyn PlaybackBackend>,
    playback: Option<Playback>,
    runtime: tokio::runtime::Handle,
}
impl Drop for Admission {
    fn drop(&mut self) {
        if let Some(p) = self.playback.take() {
            let backend = self.backend.clone();
            self.runtime.spawn(async move {
                let _ = backend.stop(&p.handle).await;
            });
        }
    }
}
/// Start the playback on `runtime`: the caller's when it opens one, the
/// playback's own when it starts one again (B5), whatever thread asks.
async fn admitted(
    runtime: tokio::runtime::Handle,
    backend: Arc<dyn PlaybackBackend>,
    item: MediaId,
    selection: Option<Selection>,
    options: PlaybackOptions,
) -> Result<Admission, SdkError> {
    let (send, receive) = oneshot::channel();
    runtime.clone().spawn(in_this_call(async move {
        let answer = backend
            .start(&item, selection, options)
            .await
            .map(|p| Admission {
                backend,
                playback: Some(p),
                runtime,
            });
        let _ = send.send(answer);
    }));
    receive
        .await
        .map_err(|e| SdkError::Protocol(format!("playback startup task ended: {e}")))?
}

/// What a restart is for.
#[derive(Debug, Clone, Copy)]
enum Restart {
    /// The server ended the playback: go on as it was, from `at` or the
    /// last known position. The new playback must play the same way.
    Resume { at: Option<Duration> },
    /// A seek or subtitle change at `at` met an ended playback: start it
    /// there, as asked. Its plan may differ; the app builds a new reader
    /// from the result either way.
    Control { at: Duration },
    /// The viewer picked other tracks, which the server serves only with
    /// a new playback: start one with them at `at`, and stop the old one,
    /// which is still live. A choice, not a revival: it spends no budget,
    /// and a refusal leaves the old playback playing.
    Reselect { at: Duration, selection: Selection },
}

/// Whether a restart brings back a playback that died, as against one
/// the viewer asked for.
fn revival(restart: Restart) -> bool {
    !matches!(restart, Restart::Reselect { .. })
}

/// Where the player was, and since when. A save of it by item carries its
/// age ([`Place::ago`]), so one sent late (the app dropped the playback
/// on a stalled link) is not written over what was watched since
/// (FD-107).
///
/// The age is counted on two clocks, and the longer one is taken. The
/// monotonic clock never jumps, but on phones it stops while the device
/// sleeps: a player paused before an hour of sleep would seem to have got
/// there a moment ago. The wall clock counts the sleep; when it was set
/// back meanwhile it says nothing, and the monotonic count stands. Set
/// forward, it makes the place older than it is, which only ever leaves
/// the server's newer state alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    position: Duration,
    since: Instant,
    wall: std::time::SystemTime,
    /// Which arrival this is: each [`Place::now`] is a new one, and the
    /// same place said a little differently ([`Place::at`]) keeps it.
    visit: u64,
}

/// The arrivals made so far ([`Place::visit`]).
static VISITS: AtomicU64 = AtomicU64::new(0);

impl Place {
    /// The player is at `position` as of now.
    pub fn now(position: Duration) -> Self {
        Self {
            position,
            since: Instant::now(),
            wall: std::time::SystemTime::now(),
            visit: VISITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
    pub fn position(&self) -> Duration {
        self.position
    }
    /// How long the player has been there: read as the save is sent.
    pub fn ago(&self) -> Duration {
        let awake = self.since.elapsed();
        match self.wall.elapsed() {
            Ok(wall) => awake.max(wall),
            Err(_) => awake,
        }
    }
    /// `position`, since when the player got to this place: the same
    /// place, said a little differently (a paused player's jitter).
    fn at(self, position: Duration) -> Self {
        Self { position, ..self }
    }
    /// Whether `other` is this arrival, said at this position or a
    /// paused player's jitter off it.
    fn same_visit(&self, other: &Self) -> bool {
        self.visit == other.visit
    }
}

/// A place still to send, and whether the player was paused when it was
/// taken: a paused place on a playback whose end saves by item goes home
/// by item, with its age, whichever call sends it
/// ([`ManagedPlayback::flush_locked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pending {
    place: Place,
    paused: bool,
}

/// What [`PlaybackBackend::end`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The stop's answer.
    pub stopped: Result<(), SdkError>,
    /// The position was saved by item: nothing of it is left to send,
    /// whatever its last report did.
    pub saved: bool,
}

/// A playback's share of its server's uplink changed (the server's
/// `PlaybackShare` event): `max_bitrate` is what it may take now,
/// bits/s, `None` for no limit. From [`crate::Client::playback_shares`],
/// and as a managed playback's own [`ManagedPlayback::share`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlaybackShare {
    pub handle: PlaybackHandle,
    pub max_bitrate: Option<u64>,
}

/// A refusal of a start that starting again cannot change: the session
/// ended, the item is no longer served to this user, it cannot play
/// here, or an admin stopped it.
fn ends_for_good(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::SignInRequired
            | SdkError::NotFound(_)
            | SdkError::CannotPlay { .. }
            | SdkError::PlaybackStopped
    )
}

/// Whether `next` goes on where `before` was, with no seam: a direct
/// file of the same size, or the same conversion. HLS segments are
/// numbered on the item's own time, whatever an encode started from
/// (`encode::hls` on the server), so the same plan has the same playlist.
fn continues(before: &Playback, next: &Playback) -> bool {
    match before.plan {
        PlaybackPlan::Direct { .. } => {
            matches!(next.plan, PlaybackPlan::Direct { .. }) && next.size == before.size
        }
        _ => next.plan == before.plan,
    }
}

/// Where each segment of an HLS media playlist starts, from its
/// `#EXTINF` durations.
/// Whether a link carrying `link` bit/s is too slow for a stream whose
/// recent segments held `segments` (bytes, time): under
/// [`spoolframe_protocol::playback::LINK_SHARE`] of it is what a plan for
/// the link takes, so it must be at least what the segments need.
pub(crate) fn too_slow(link: f64, segments: &[(u64, Duration)]) -> bool {
    let bytes: u64 = segments.iter().map(|(b, _)| b).sum();
    let secs: f64 = segments.iter().map(|(_, t)| t.as_secs_f64()).sum();
    if secs <= 0.0 {
        return false;
    }
    let needs = bytes as f64 * 8.0 / secs;
    link * spoolframe_protocol::playback::LINK_SHARE < needs
}

fn segment_starts(playlist: &str) -> Vec<Duration> {
    let mut starts = Vec::new();
    let mut at = Duration::ZERO;
    for line in playlist.lines() {
        let Some(info) = line.strip_prefix("#EXTINF:") else {
            continue;
        };
        starts.push(at);
        let secs: f64 = info
            .split(',')
            .next()
            .and_then(|s| s.trim().parse().ok())
            .filter(|s: &f64| s.is_finite() && *s >= 0.0)
            .unwrap_or(0.0);
        // Saturating: the server's durations add up to past what a
        // `Duration` holds only in a playlist that is wrong, and a wrong
        // playlist is not a panic here.
        at = at.saturating_add(Duration::from_millis((secs * 1000.0).round() as u64));
    }
    starts
}

impl ManagedPlayback {
    /// The most restarts in [`Self::RESUME_WINDOW`]: resumes behind the
    /// app's back and [`Self::restart`]s alike. A playback the server
    /// keeps ending is not started again and again: past this the
    /// operation fails with [`SdkError::PlaybackExpired`]. The budget is
    /// whole again once it has played [`Self::REFILL_AFTER`] on end
    /// ([`Self::set_state`]). An app keeps no budget of its own.
    pub const MAX_RESUMES: usize = 3;
    pub const RESUME_WINDOW: Duration = Duration::from_secs(5 * 60);
    /// How long a stop that could not reach the server is sent again on
    /// its next connection: past it the server has let the playback go by
    /// itself.
    pub const STOP_OWED_FOR: Duration = Duration::from_secs(30 * 60);

    pub async fn open(
        backend: Arc<dyn PlaybackBackend>,
        item: MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<Self, SdkError> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|e| SdkError::InvalidInput(e.to_string()))?;
        let mut admission = admitted(
            runtime,
            backend.clone(),
            item.clone(),
            selection,
            options.clone(),
        )
        .await?;
        let playback = admission.playback.take().expect("admitted playback");
        Ok(Self::adopt(backend, item, selection, options, playback))
    }

    /// Transfer an already-started playback into this owner. Do not keep a second
    /// owner that independently stops or restarts the same handle.
    ///
    /// # Panics
    /// Must be called inside an entered Tokio runtime. For normal startup use
    /// [`Self::open`], which also cleans up when its future is cancelled.
    pub fn adopt(
        backend: Arc<dyn PlaybackBackend>,
        item: MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
        playback: Playback,
    ) -> Self {
        let selection = playback.chosen.map(|c| c.selection).or(selection);
        // A session's playback (a paired server's route answers with its
        // home session): its client's downloads give way to it.
        let playing = backend
            .next_session()
            .map(|session| session.client.inner.downloads.playing());
        let (changed, _) = watch::channel(playback.clone());
        let (errors, _) = broadcast::channel(16);
        let notify = Arc::new(Notify::new());
        let inner = Arc::new(Inner {
            generation: AtomicU64::new(0),
            backend,
            item,
            state: Mutex::new(State {
                playback,
                selection,
                options,
                pending: None,
                reported: None,
                report_now: false,
                position: None,
                moved: 0,
                segments: Vec::new(),
                generation: 0,
                segment_reads: HashMap::new(),
                resumed_at: None,
                resumes: VecDeque::new(),
                ended: None,
                finishing: false,
                closed: false,
                server_ended: false,
                saved_by_item: None,
                place: None,
                finish_resume: false,
                recent_segments: VecDeque::new(),
                limit_asked: None,
                share: None,
                player: None,
                contact: Instant::now(),
                home_heard: Instant::now(),
                home_failing: false,
                read_at: Instant::now(),
                playing_since: None,
                keepalive_needed: true,
                stall_limited: false,
                timings: HashMap::new(),
                gate: seek_gate::SeekGate::default(),
            }),
            control: tokio::sync::Mutex::new(()),
            changed,
            errors,
            events: broadcast::Sender::new(16),
            notify: notify.clone(),
            runtime: tokio::runtime::Handle::current(),
            gone: watch::Sender::new(()),
            keeper: std::sync::OnceLock::new(),
            segment_feed: std::sync::OnceLock::new(),
            reading_ahead: std::sync::atomic::AtomicBool::new(false),
            settled: watch::Sender::new(false),
            playing: Mutex::new(playing),
        });
        // A share of the server's uplink that moved: a playback in
        // Auto plans itself again where the viewer is, as the viewer's own
        // quality change would. A share lifted (the play reached the LAN)
        // plans a quality the viewer chose again too, as chosen: the
        // server plans it with no WAN limit now. Events missed while
        // behind may have held either, so Auto plans again on those.
        if let Some(shares) = inner.backend.shares() {
            let weak = WeakPlayback(Arc::downgrade(&inner));
            let mut shares = Shares {
                shares,
                gone: inner.gone.subscribe(),
            };
            inner.runtime.spawn(async move {
                while let Some(heard) = shares.hear().await {
                    let Some(this) = weak.upgrade() else { return };
                    let follow = {
                        let mut state = this.0.state.lock();
                        let quality = state.options.quality;
                        let auto = quality == PlaybackQuality::Auto;
                        match heard {
                            _ if state.closed => None,
                            Heard::Share(share) if state.playback.handle == share.handle => {
                                let lifted = share.max_bitrate.is_none();
                                state.share = Some(share);
                                (auto || lifted).then(|| (state.playback.handle.clone(), quality))
                            }
                            Heard::Share(_) => None,
                            Heard::Missed => auto.then(|| (state.playback.handle.clone(), quality)),
                        }
                    };
                    // Checked again under the control lock: a pick of the
                    // viewer's on the server now must not be undone.
                    if let Some((handle, quality)) = follow
                        && let Err(error) = this.follow_share(&handle, quality).await
                    {
                        let _ = this.0.errors.send(error);
                    }
                }
            });
        }
        let weak = Arc::downgrade(&inner);
        inner.runtime.spawn(async move {
            loop {
                notify.notified().await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                // Its turn, or sooner: each notice looks again, and the
                // playback's drop is one.
                loop {
                    let Some(inner) = weak.upgrade() else { return };
                    let wait = inner.state.lock().report_wait();
                    drop(inner);
                    if wait.is_zero() {
                        break;
                    }
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = notify.notified() => {}
                    }
                }
                let Some(inner) = weak.upgrade() else { break };
                if let Err(error) = ManagedPlayback(inner.clone()).flush().await {
                    let _ = inner.errors.send(error);
                }
            }
        });
        cadence::follow(&inner);
        events::follow(&inner);
        relink::follow(&inner);
        Self(inner)
    }
    pub fn snapshot(&self) -> Playback {
        self.0.state.lock().playback.clone()
    }
    /// Whether it is planned as `plan` now: a replan's test, with no
    /// copy of the playback.
    /// One more each time the player must move ([`moves_player`]): a
    /// reader made under another must not hand out what it reads now
    /// ([`SdkError::Replanned`]), and its player moves to the playback as
    /// it is.
    pub fn generation(&self) -> u64 {
        self.0.generation.load(std::sync::atomic::Ordering::Acquire)
    }
    /// [`ManagedPlayback::snapshot`] and the generation it is of, read
    /// together: a re-plan between two reads would pair a playback with
    /// a newer generation.
    pub fn snapshot_with_generation(&self) -> (Playback, u64) {
        let state = self.0.state.lock();
        (state.playback.clone(), state.generation)
    }
    /// The playback as it is in `generation`, as its player was given it;
    /// [`SdkError::Replanned`] if it has moved on since.
    pub fn snapshot_at(&self, generation: u64) -> Result<Playback, SdkError> {
        let (playback, now) = self.snapshot_with_generation();
        if now != generation {
            return Err(SdkError::Replanned);
        }
        Ok(playback)
    }
    pub fn is_planned(&self, plan: &PlaybackPlan) -> bool {
        self.0.state.lock().playback.plan == *plan
    }
    /// Whether `finish` or `close` ended it: a `close` always does, the
    /// server reached or not. A `finish` whose position could not be saved
    /// leaves it open, the position still to save: a retry of `finish`
    /// saves it.
    pub fn is_closed(&self) -> bool {
        self.0.state.lock().closed
    }
    /// Whether the server converts it now.
    pub fn is_converted(&self) -> bool {
        matches!(
            self.0.state.lock().playback.plan,
            PlaybackPlan::Converted { .. }
        )
    }
    /// A re-plan of this playback, shown as `bitmap`, from `position`,
    /// for the display it was opened for ([`PlaybackOptions::display`]).
    fn replan(&self, bitmap: BitmapSubtitles, position: Duration) -> Replan {
        Replan {
            bitmap,
            position,
            display: self.0.state.lock().options.display.clone(),
        }
    }
    /// Whether `handle` is the one it reads now: a share or event for an
    /// earlier start of it is not its own.
    pub fn is_handle(&self, handle: &PlaybackHandle) -> bool {
        self.0.state.lock().playback.handle == *handle
    }
    /// The link meter of the server this plays from, if it has one.
    #[cfg(feature = "media-readers")]
    pub(crate) fn link_meter(&self) -> Option<Arc<crate::LinkMeter>> {
        self.0.backend.link_meter()
    }
    /// The playback after each change: a seek, a subtitle change, or a
    /// resume behind the app's back.
    pub fn changes(&self) -> watch::Receiver<Playback> {
        self.0.changed.subscribe()
    }
    /// The server's share events as it sends them, for every playback of
    /// the session (each names its handle); `None` with no server to
    /// say. [`ManagedPlayback::share`] is this playback's last.
    pub fn shares(&self) -> Option<broadcast::Receiver<PlaybackShare>> {
        self.0.backend.shares()
    }
    /// This playback's share as the server moves it; `None` with no
    /// server to say. It holds the playback weakly: kept after the app
    /// drops the playback, it ends instead of keeping it, its session and
    /// the client.
    pub fn watch_share(&self) -> Option<ShareWatch> {
        Some(ShareWatch {
            shares: Shares {
                shares: self.shares()?,
                gone: self.0.gone.subscribe(),
            },
            playback: self.downgrade(),
        })
    }
    /// This playback, held without keeping it.
    pub fn downgrade(&self) -> WeakPlayback {
        WeakPlayback(Arc::downgrade(&self.0))
    }
    /// The share of the server's uplink this playback was last told:
    /// `max_bitrate` is what it may take, bits/s, `None` for no
    /// limit. `None` before the server said, and after the playback
    /// started again under another handle, until it says again.
    pub fn share(&self) -> Option<PlaybackShare> {
        let state = self.0.state.lock();
        state
            .share
            .clone()
            .filter(|share| share.handle == state.playback.handle)
    }
    /// Background reporting failures; explicit `flush` and `finish` return errors.
    pub fn errors(&self) -> broadcast::Receiver<SdkError> {
        self.0.errors.subscribe()
    }
    /// Where the player is: call it on every tick, as often as you like.
    /// A resume starts the new playback at the last one said.
    ///
    /// Each report sent holds one of the user's operations on the server
    /// for a while, so it is sent in the background, the first at once
    /// and then the newest every [`Self::PROGRESS_EVERY`]; a move back of
    /// more than a second and a seek ([`Self::seek_started`]) do not wait.
    /// None is lost: ticks that stop (a pause) have the last one sent
    /// when its turn comes, and [`Self::flush`], [`Self::finish`],
    /// [`Self::close`] and dropping it send it at once.
    ///
    /// While a seek is in flight the position is the seek's target.
    ///
    /// Positions alone do not say the player plays. A playback the server
    /// ended is resumed by a report only once [`Self::set_state`] has said
    /// [`PlayerState::Playing`](crate::PlayerState::Playing): with no state
    /// said, as when paused, the report's position is saved by item with
    /// no playback, and the next read resumes it. An app that reports
    /// positions alone calls `set_state` too.
    pub fn report_position(&self, position: Duration) -> Result<(), SdkError> {
        let mut state = self.0.state.lock();
        let (position, _) = state.gate.position(position);
        if state.finishing || state.closed {
            return Err(SdkError::PlaybackClosed);
        }
        if let Some(ended) = &state.ended {
            return Err(ended.clone());
        }
        if state
            .position
            .is_some_and(|before| position + Self::BACKWARDS < before)
        {
            state.report_now = true;
        }
        // A paused player's jitter is where it paused, and as old: it
        // is not written over what was watched since elsewhere (FD-110).
        if state.paused() {
            state.stay(Place::now(position));
        } else {
            state.set_position(position);
        }
        state.queue_here();
        state.moved += 1;
        self.0.notify.notify_one();
        Ok(())
    }
    pub async fn flush(&self) -> Result<(), SdkError> {
        let this = self.clone();
        self.0
            .runtime
            .spawn(in_this_call(async move { this.flush_inner().await }))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    async fn flush_inner(&self) -> Result<(), SdkError> {
        let _control = self.0.control.lock().await;
        // A `finish` or `close` under way, or a `finish` whose position
        // could not be saved: what is pending is theirs to send (the
        // retry of `finish`). A flush now (the reporter's, woken by a
        // report before) would resume the playback they stopped, and
        // leave it running.
        if self.0.state.lock().finishing {
            return Ok(());
        }
        self.flush_resuming_locked().await
    }
    /// Sends the pending position. A playback the server ended, whose
    /// player says it plays, is resumed there, and the position sent to
    /// the new one. One paused, or whose player never said, is never
    /// started for a report or a keep-alive: its position is saved by
    /// item, with no playback, and it waits for the player to play, or a
    /// read, to resume it ([`State::server_ended`]).
    async fn flush_resuming_locked(&self) -> Result<(), SdkError> {
        if self.paused_on_ended() {
            return self.save_paused_locked().await;
        }
        match self.flush_locked().await {
            Err(SdkError::PlaybackExpired) if !self.0.state.lock().plays() => {
                tracing::debug!("the server ended the paused playback; not started for its report");
                self.0.state.lock().server_ended = true;
                self.save_paused_locked().await
            }
            Err(SdkError::PlaybackExpired) => {
                let old = self.snapshot().handle;
                self.restart_locked(&old, Restart::Resume { at: None })
                    .await?;
                self.flush_locked().await
            }
            answer => answer,
        }
    }
    /// Whether the server ended the playback under a player that does not
    /// play: what it reports is saved by item.
    fn paused_on_ended(&self) -> bool {
        let state = self.0.state.lock();
        state.server_ended && !state.plays()
    }
    /// The pending place of a player that does not play, on a playback
    /// the server ended: saved by item, once for each visit. A server that
    /// cannot save it so has it dropped: the player's play resumes the
    /// playback, which takes the position then.
    async fn save_paused_locked(&self) -> Result<(), SdkError> {
        let (pending, saved) = {
            let mut state = self.0.state.lock();
            state.took_turn();
            let pending = state.pending;
            (
                pending,
                pending.is_some_and(|at| state.visit_saved(&at.place)),
            )
        };
        let Some(at) = pending else {
            return Ok(());
        };
        if !saved {
            self.save_pending_locked().await?;
        }
        let mut state = self.0.state.lock();
        if state.pending == Some(at) {
            state.pending = None;
        }
        Ok(())
    }
    /// Sends the pending place: a report on the playback, or, for one
    /// taken while the player was paused on a playback whose end saves by
    /// item, a save by item ([`Self::save_pause_locked`]), whichever call
    /// sends it (a report's turn, a seek's or a track change's flush, a
    /// keep-alive).
    async fn flush_locked(&self) -> Result<(), SdkError> {
        let taken = {
            let mut state = self.0.state.lock();
            let handle = state.playback.handle.clone();
            state.pending.take().map(|pending| (handle, pending))
        };
        let Some((handle, pending)) = taken else {
            return Ok(());
        };
        if pending.paused && self.0.backend.end_saves(&handle) {
            return self.save_pause_locked(&handle, pending).await;
        }
        self.report_locked(&handle, pending).await
    }
    /// `pending`, reported on `handle`.
    async fn report_locked(
        &self,
        handle: &PlaybackHandle,
        pending: Pending,
    ) -> Result<(), SdkError> {
        // On the try, not on success: one refused (RateLimited) waits
        // its turn too.
        self.0.state.lock().took_turn();
        if let Err(error) = self
            .0
            .backend
            .progress(handle, pending.place.position())
            .await
        {
            self.latch(handle, &error);
            self.restore(pending);
            return Err(error);
        }
        let mut state = self.0.state.lock();
        state.contact = Instant::now();
        state.home_heard = state.contact;
        Ok(())
    }
    /// The player stays paused on a playback whose end saves by item: its
    /// place, saved home again with its age, a [`Self::KEEP_ALIVE`] after
    /// home last heard of it ([`State::home_heard`]). The user's own server
    /// keeps the play of a paired server's item played from there open
    /// only while that item's reports or saves come, and closes it after
    /// 30 minutes without (its idle sweep): a longer pause split one
    /// viewing into two plays (FD-110). One write a minute, which home
    /// tells the person's other devices of; none while the player plays,
    /// whose reports keep the play open, and none once it is finished.
    /// The age keeps it from being written over a newer place from another
    /// device. Uncapped, by design: a play paused for hours stays one play.
    ///
    /// `place` is the tick's; under the control lock the player is checked
    /// to be there still, paused (a play or a seek since has its own word).
    /// A save that fails is tried at the next minute. While home is away
    /// only the first failure goes to [`Self::errors`] (and is logged as a
    /// warning); the rest are logged at debug, and the first save that
    /// goes through after them is logged, which arms the next failure's
    /// report again.
    pub(super) async fn keep_home(&self, place: Place) {
        let _control = self.0.control.lock().await;
        let place = {
            let state = self.0.state.lock();
            if state.finishing || state.closed || state.ended.is_some() || !state.paused() {
                return;
            }
            match state.place {
                Some(now) if now.same_visit(&place) => now,
                _ => return,
            }
        };
        let saved = self.save_by_item_locked(place).await;
        let mut state = self.0.state.lock();
        match saved {
            Ok(_) => {
                if state
                    .pending
                    .is_some_and(|pending| pending.place.same_visit(&place))
                {
                    state.pending = None;
                }
                if std::mem::replace(&mut state.home_failing, false) {
                    tracing::info!("a paused playback's place is saved home again");
                }
            }
            Err(error) if std::mem::replace(&mut state.home_failing, true) => {
                tracing::debug!(%error, "a paused playback's place is still not saved home");
            }
            Err(error) => {
                drop(state);
                tracing::warn!(%error, "a paused playback's place was not saved home again; tried each minute");
                let _ = self.0.errors.send(error);
            }
        }
    }
    /// `pending` was not sent: it is again, as it was, with when the
    /// player got there, unless a newer place took its turn meanwhile.
    fn restore(&self, pending: Pending) {
        let mut state = self.0.state.lock();
        if !state.closed && state.pending.is_none() {
            state.pending = Some(pending);
        }
    }
    /// A paused place of a playback whose end saves by item
    /// ([`PlaybackBackend::end_saves`]: a paired server's film or episode
    /// played from there, on a home that saves by item): saved home by
    /// item, with its age, rather than reported. Home's throttle holds a
    /// report that comes soon after the last one it wrote until a stop,
    /// which home never sees of a direct play, so until the end's save it
    /// showed an older place (FD-110: an Android TV paused at 414.7 s, its
    /// app read home for the next screen as it finished the playback, and
    /// resumed 8.5 s early). Nor is a paused place ever a plain report:
    /// home would write it as now, over what was watched since on another
    /// device. The same visit is saved once.
    ///
    /// A save that fails leaves the place pending, logged: it is tried
    /// again at the reporter's next turn (once, [`Self::PROGRESS_EVERY`]
    /// after), at any flush (a report, a control), each
    /// [`Self::KEEP_ALIVE`] while the player stays paused (with or without
    /// a keep-alive to carry it), and by the end.
    /// A refusal for good does not end a playback the paired server still
    /// plays. A backend that cannot save by item is sent the place as a
    /// report, as before.
    async fn save_pause_locked(
        &self,
        handle: &PlaybackHandle,
        pending: Pending,
    ) -> Result<(), SdkError> {
        let place = pending.place;
        {
            let mut state = self.0.state.lock();
            state.took_turn();
            if state.visit_saved(&place) {
                return Ok(());
            }
        }
        match self.save_by_item_locked(place).await {
            Ok(true) => Ok(()),
            Ok(false) => self.report_locked(handle, pending).await,
            Err(error) => {
                tracing::warn!(
                    %error,
                    position_ms = u64::try_from(place.position().as_millis()).unwrap_or(u64::MAX),
                    "a paused playback's place was not saved home; tried again later"
                );
                if self.0.state.lock().ended.is_none() {
                    self.restore(pending);
                }
                Err(error)
            }
        }
    }
    fn live(&self) -> Result<Playback, SdkError> {
        self.live_opened().map(|(playback, _)| playback)
    }
    /// `error` came of a call on `handle`: an admin's stop
    /// ([`SdkError::PlaybackStopped`]) ends the playback for good, while
    /// `handle` is still its own. Nothing starts it again afterwards,
    /// neither a use that finds it ended nor a new connection ([`relink`]).
    fn latch(&self, handle: &PlaybackHandle, error: &SdkError) {
        if !matches!(error, SdkError::PlaybackStopped) {
            return;
        }
        let mut state = self.0.state.lock();
        if &state.playback.handle != handle || state.ended.is_some() {
            return;
        }
        tracing::info!(handle = %handle.as_str(), "an admin stopped the playback");
        state.ended = Some(SdkError::PlaybackStopped);
        drop(state);
        self.over_for_good();
    }

    /// Ended for good, or closed: what opening the next one waits for is
    /// settled, and the read back of done downloads waits on it no more,
    /// though the app may hold it on to show how it ended.
    fn over_for_good(&self) {
        self.0.settled.send_replace(true);
        self.0.playing.lock().take();
    }
    /// The live playback, and what a read of it now is opened under, taken
    /// together.
    fn live_opened(&self) -> Result<(Playback, Opened), SdkError> {
        let state = self.0.state.lock();
        if state.finishing || state.closed {
            Err(SdkError::PlaybackClosed)
        } else if let Some(ended) = &state.ended {
            Err(ended.clone())
        } else {
            Ok((state.playback.clone(), Opened::now(&state)))
        }
    }
    /// `op` on the live handle; if the server had ended the playback, it
    /// is resumed (from `at`, or the last known position) and `op` tried
    /// once more on the new handle.
    async fn resuming<T, F, Fut>(&self, at: Option<Duration>, op: F) -> Result<T, SdkError>
    where
        F: Fn(Playback) -> Fut,
        Fut: Future<Output = Result<T, SdkError>>,
    {
        self.resuming_opened(at, op).await.map(|(answer, _)| answer)
    }
    /// [`Self::resuming`], with what the answer was opened under: the
    /// handle `op` went to and the generation then, taken before it was
    /// awaited. A resume while it was on the link does not relabel it.
    async fn resuming_opened<T, F, Fut>(
        &self,
        at: Option<Duration>,
        op: F,
    ) -> Result<(T, Opened), SdkError>
    where
        F: Fn(Playback) -> Fut,
        Fut: Future<Output = Result<T, SdkError>>,
    {
        let (playback, opened) = self.live_opened()?;
        match op(playback.clone()).await {
            Err(SdkError::PlaybackExpired) => {
                self.replace(&playback.handle, Restart::Resume { at })
                    .await?;
                let (playback, opened) = self.live_opened()?;
                let answer = op(playback.clone()).await;
                if let Err(error) = &answer {
                    self.latch(&playback.handle, error);
                }
                answer.map(|answer| (answer, opened))
            }
            Err(error) => {
                self.latch(&playback.handle, &error);
                Err(error)
            }
            answer => answer.map(|answer| (answer, opened)),
        }
    }
    /// Up to `length` bytes of a direct playback's file from `offset`. A
    /// playback the server ended is resumed and the read goes on.
    ///
    /// A track kept as it plays is read ahead, whole, from its
    /// first read: the reads come from what is here once it is, and the
    /// track is in the cache before it has played to its end.
    pub async fn read(&self, offset: u64, length: u64) -> Result<Vec<u8>, SdkError> {
        let Some(keeper) = self.0.keeper.get() else {
            return self.read_remote(offset, length).await;
        };
        let size = self.snapshot().size;
        if let Some(bytes) = keeper.local(size, offset, length).await {
            return Ok(bytes);
        }
        let bytes = self.read_remote(offset, length).await?;
        keeper.direct(self.snapshot().size, offset, &bytes).await;
        self.read_ahead();
        Ok(bytes)
    }

    /// [`Self::read`], its bytes handed on as they arrive: a direct
    /// reader answers a read from the first bytes of a block while the
    /// rest is on the link. A playback the server ended is resumed when
    /// it is opened; an error part-way through the body ends the stream:
    /// open another from `offset + received()`. A track kept as it plays
    /// is read whole, as [`Self::read`] reads it, so the keeper gets its
    /// bytes.
    ///
    /// Its `size` is the file's, whoever read it: a body read whole knows
    /// none of its own, and a caller ending at a `size` of 0 stopped after
    /// its first range.
    pub async fn read_stream(&self, offset: u64, length: u64) -> Result<ChunkStream, SdkError> {
        if self.0.keeper.get().is_some() {
            let bytes = self.read(offset, length).await?;
            return Ok(ChunkStream::whole(bytes, self.snapshot().size));
        }
        let backend = &self.0.backend;
        let stream = self
            .resuming(None, move |p| async move {
                let mut stream = backend.open_read(&p.handle, offset, length).await?;
                if stream.size == 0 {
                    stream.size = p.size;
                }
                Ok(stream)
            })
            .await?;
        self.read_now();
        Ok(stream)
    }

    async fn read_remote(&self, offset: u64, length: u64) -> Result<Vec<u8>, SdkError> {
        let backend = &self.0.backend;
        let bytes = self
            .resuming(None, move |p| async move {
                backend.read(&p.handle, offset, length).await
            })
            .await?;
        self.read_now();
        Ok(bytes)
    }

    /// Bytes were read: the server heard from the playback.
    fn read_now(&self) {
        let mut state = self.0.state.lock();
        let now = Instant::now();
        state.read_at = now;
        state.contact = now;
        drop(state);
        self.0.settled.send_replace(true);
    }

    /// The player seeks to `target`, by itself (its own scrubber) or as
    /// asked: its positions are the old place's until it lands, so
    /// [`Self::report_position`] and [`Self::set_state`] save the target
    /// meanwhile, never the place it left. Call it as the player's seek
    /// begins; [`Self::seek_done`] from its own seek-complete signal.
    /// Without that, the seek is over once a position lands within
    /// [`seek_gate::SEEK_LANDED`] of the target, or after
    /// [`seek_gate::SEEK_GIVE_UP`].
    pub fn seek_started(&self, target: Duration) {
        let mut state = self.0.state.lock();
        state.gate.started(target);
        // The next position said goes out at once: the seek's.
        state.report_now = true;
    }

    /// The player's seek is done: its positions count again.
    pub fn seek_done(&self) {
        self.0.state.lock().gate.done();
    }

    /// Where the player is for the app's own progress (a scrubber), the
    /// player at `at`: a seek's target ([`Self::seek_started`]) until it
    /// lands. Takes the same ticks as [`Self::report_position`], before or
    /// after it, in any number.
    pub fn position(&self, at: Duration) -> Duration {
        self.gated(at).0
    }

    /// The player at `at` through the seek gate: where it is for the
    /// progress and the markers, and whether that is settled.
    pub fn gated(&self, at: Duration) -> (Duration, bool) {
        self.0.state.lock().gate.position(at)
    }

    /// Where the viewer last was: reported, sought to, or set.
    pub(crate) fn last_position(&self) -> Option<Duration> {
        self.0.state.lock().position
    }

    /// Wait `time` on the playback's runtime, from any thread or
    /// executor: the timer is the runtime's. The sleep is made in the
    /// task, as making one needs a runtime and the caller may have none.
    pub(crate) async fn delay(&self, time: Duration) {
        let sleep = async move { tokio::time::sleep(time).await };
        let _ = self.0.runtime.spawn(sleep).await;
    }

    /// Fetch what the keeper is missing of the file, a piece at a time,
    /// once: until it is all here, the keeper gives up, a read fails, or
    /// the playback goes. The task holds the playback only for a read.
    fn read_ahead(&self) {
        if self
            .0
            .reading_ahead
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let weak = Arc::downgrade(&self.0);
        self.0.runtime.spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let playback = ManagedPlayback(inner);
                let Some(keeper) = playback.0.keeper.get().cloned() else {
                    return;
                };
                let Some((offset, length)) = keeper.gap().await else {
                    return;
                };
                match playback.read_remote(offset, length).await {
                    Ok(bytes) if !bytes.is_empty() => {
                        keeper
                            .direct(playback.snapshot().size, offset, &bytes)
                            .await;
                    }
                    Ok(_) => return,
                    Err(e) => {
                        tracing::debug!(error = %e, "a track's read ahead stopped");
                        return;
                    }
                }
            }
        });
    }
    /// A reader remains pinned to its handle and epoch snapshot. On a seek
    /// ([`SdkError::PlaybackRestarted`]) or a resume
    /// ([`SdkError::PlaybackResumed`]) the media engine must retire that
    /// reader and create a replacement from byte zero of [`Self::snapshot`].
    pub async fn read_chunk(
        &self,
        source: &Playback,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        let p = self.live()?;
        if p.handle != source.handle || p.epoch != source.epoch {
            return Err(self.moved_on(source));
        }
        match self
            .0
            .backend
            .read_chunk(&p.handle, source.epoch, offset, length)
            .await
        {
            Err(SdkError::PlaybackExpired) => {
                self.replace(&p.handle, Restart::Resume { at: None })
                    .await?;
                Err(self.moved_on(source))
            }
            Err(error) => {
                self.latch(&p.handle, &error);
                Err(error)
            }
            Ok(chunk) => {
                self.read_now();
                if let Some(keeper) = self.0.keeper.get() {
                    keeper.chunk(source, offset, &chunk).await;
                }
                Ok(chunk)
            }
        }
    }
    /// What a reader of `source` is told now that the playback is not it.
    fn moved_on(&self, source: &Playback) -> SdkError {
        let state = self.0.state.lock();
        match state.resumed_at {
            Some(at) if state.playback.handle != source.handle => SdkError::PlaybackResumed { at },
            _ => SdkError::PlaybackRestarted {
                epoch: state.playback.epoch,
            },
        }
    }
    /// Experimental (`http-playback`): where a player with no Iroh
    /// (an AirPlay receiver) fetches this playback over plain HTTP, or why
    /// not ([`Session::http_playback_url`]). The URL is bound to the
    /// playback as it is now: one the SDK starts again behind the app (a
    /// resume) has a new handle, and the old URL stops working; ask again.
    pub async fn http_playback_url(&self) -> Result<crate::HttpPlayback, SdkError> {
        let backend = &self.0.backend;
        self.resuming(None, move |p| async move {
            backend.http_playback_url(&p.handle).await
        })
        .await
    }
    /// An HLS playlist; a media playlist of rung `variant` (0 for
    /// one encode, and for the other kinds). One the server ended is
    /// resumed: the playlist of the same plan is the same, so the
    /// player's copy stays good.
    pub async fn manifest(&self, kind: ManifestKind, variant: u32) -> Result<String, SdkError> {
        let backend = &self.0.backend;
        let text = self
            .resuming(None, move |p| async move {
                backend.manifest(&p.handle, kind, variant).await
            })
            .await?;
        if matches!(kind, ManifestKind::Media) {
            let starts = segment_starts(&text);
            if let Some(keeper) = self.0.keeper.get() {
                keeper.set_segments(starts.len());
            }
            self.0.state.lock().segments = starts;
        }
        Ok(text)
    }
    /// Up to `length` bytes of HLS segment `n` (0 is the init segment) from
    /// `offset`. Segments are numbered on the item's own time, so one read
    /// from offset 0 goes on through a resume with no error: the new
    /// playback starts at segment `n`. The rest of a segment read part-way
    /// cannot come from another encode: that read is
    /// [`SdkError::PlaybackResumed`] (or [`SdkError::PlaybackRestarted`],
    /// for an encode replaced under the same handle), and the segment is
    /// read again from 0.
    /// `variant` is a ladder's rung, as `v{n}/` in its playlist; 0
    /// for one encode. The rungs share the grid and the segment numbers.
    pub async fn read_segment(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        let at = self.segment_start(n);
        let backend = &self.0.backend;
        if offset == 0 {
            let (chunk, opened) = self
                .resuming_opened(at, move |p| async move {
                    backend
                        .read_segment(&p.handle, p.epoch, variant, n, 0, length)
                        .await
                })
                .await?;
            self.opened_segment(variant, n, &opened);
            self.read_now();
            self.segment_read(n, 0, chunk.bytes.len() as u64, chunk.size, chunk.complete);
            let (bytes, size, complete) = (&chunk.bytes, chunk.size, chunk.complete);
            self.tee_segment(&opened, variant, n, 0, bytes, size, complete);
            return Ok(chunk);
        }
        let (p, opened) = self.rest_of(variant, n, at)?;
        match backend
            .read_segment(&p.handle, p.epoch, variant, n, offset, length)
            .await
        {
            Err(SdkError::PlaybackExpired) => {
                self.replace(&p.handle, Restart::Resume { at }).await?;
                Err(self.resumed_error(at))
            }
            Ok(chunk) => {
                self.read_now();
                let read = chunk.bytes.len() as u64;
                self.segment_read(n, offset, read, chunk.size, chunk.complete);
                let (bytes, size, complete) = (&chunk.bytes, chunk.size, chunk.complete);
                self.tee_segment(&opened, variant, n, offset, bytes, size, complete);
                Ok(chunk)
            }
            answer => answer,
        }
    }

    /// The one place segment reads reach the track's keeper
    /// ([`Self::read_segment`] and [`SegmentStream::next`]): `bytes` at
    /// `offset` of segment `n`, read in the encode `opened` names, of a
    /// segment `size` bytes so far and whole once `complete`. Handed on
    /// without waiting: the read never waits on the disk.
    #[allow(clippy::too_many_arguments)]
    fn tee_segment(
        &self,
        opened: &Opened,
        variant: u32,
        n: u32,
        offset: u64,
        bytes: &[u8],
        size: u64,
        complete: bool,
    ) {
        if let Some(feed) = self.0.segment_feed.get() {
            feed.offer(crate::downloads::SegmentRead {
                generation: opened.generation,
                variant,
                n,
                offset,
                bytes,
                size,
                complete,
            });
        }
    }

    /// [`Self::read_segment`], its bytes handed on as they arrive:
    /// the answer first (its length, the segment's size and whether it is
    /// whole), so a bridge can promise a player the length and start the
    /// body at once, then the body piece by piece. The same rules as a
    /// read: from offset 0 it goes on through a resume; the rest of a
    /// segment begun in an encode since replaced is
    /// [`SdkError::PlaybackResumed`]. A resume while it is arriving ends it
    /// with that error too: read the segment again from 0. The link meter
    /// and the step-down count it as they count a read.
    ///
    /// The stream knows the encode it was opened in: to read on after an
    /// error part-way, [`SegmentStream::reopen`] checks that encode, where
    /// a call here from past 0 can only check the last reader of the
    /// segment to open it.
    pub async fn segment_stream(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<SegmentStream, SdkError> {
        let at = self.segment_start(n);
        let backend = &self.0.backend;
        let (body, opened) = if offset == 0 {
            let (body, opened) = self
                .resuming_opened(at, move |p| async move {
                    backend
                        .open_segment(&p.handle, p.epoch, variant, n, 0, length)
                        .await
                })
                .await?;
            self.opened_segment(variant, n, &opened);
            (body, opened)
        } else {
            let (p, opened) = self.rest_of(variant, n, at)?;
            let body = self.open_rest(&p, variant, n, offset, length, at).await?;
            (body, opened)
        };
        self.read_now();
        let stream = SegmentStream {
            playback: self.clone(),
            body,
            variant,
            n,
            offset,
            at,
            opened,
            counted: false,
        };
        stream.tee_answer();
        Ok(stream)
    }

    /// Segment `n` of rung `variant` was opened from 0 under `opened`.
    /// Opens can finish out of order: one made before a seek or a resume
    /// may answer after one made since. The newest encode is kept (B3).
    /// The generation goes up with every new encode, under the handle or
    /// with a new one, so it alone orders them.
    fn opened_segment(&self, variant: u32, n: u32, opened: &Opened) {
        let mut state = self.0.state.lock();
        let entry = state
            .segment_reads
            .entry((variant, n))
            .or_insert_with(|| opened.clone());
        if opened.generation > entry.generation {
            *entry = opened.clone();
        }
    }

    /// The live playback for a read of the rest of segment `n` that names
    /// no reader: refused ([`Self::segment_moved_on`]) if the segment was
    /// last opened from 0 in an encode since replaced.
    fn rest_of(
        &self,
        variant: u32,
        n: u32,
        at: Option<Duration>,
    ) -> Result<(Playback, Opened), SdkError> {
        let (p, opened) = self.live_opened()?;
        let begun = self
            .0
            .state
            .lock()
            .segment_reads
            .get(&(variant, n))
            .filter(|begun| **begun != opened)
            .cloned();
        if let Some(begun) = begun {
            return Err(self.segment_moved_on(&begun, at));
        }
        Ok((p, opened))
    }

    /// What a reader of a segment opened under `opened` is told now that
    /// the encode is another: [`SdkError::PlaybackRestarted`] with the
    /// epoch now if it was replaced under the same handle (a seek, a
    /// change, a re-plan), as a progressive reader is told; else
    /// [`SdkError::PlaybackResumed`]. Either way, read the segment again
    /// from 0.
    fn segment_moved_on(&self, opened: &Opened, at: Option<Duration>) -> SdkError {
        {
            let state = self.0.state.lock();
            if state.playback.handle == opened.handle {
                return SdkError::PlaybackRestarted {
                    epoch: state.playback.epoch,
                };
            }
        }
        self.resumed_error(at)
    }

    /// The rest of segment `n` from `offset`, from `p`. A playback the
    /// server ended is resumed, and the read is
    /// [`SdkError::PlaybackResumed`]: the rest cannot come from another
    /// encode.
    async fn open_rest(
        &self,
        p: &Playback,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
        at: Option<Duration>,
    ) -> Result<ChunkStream, SdkError> {
        match self
            .0
            .backend
            .open_segment(&p.handle, p.epoch, variant, n, offset, length)
            .await
        {
            Err(SdkError::PlaybackExpired) => {
                self.replace(&p.handle, Restart::Resume { at }).await?;
                Err(self.resumed_error(at))
            }
            answer => answer,
        }
    }

    /// [`Self::read_chunk`], its bytes handed on as they arrive.
    pub async fn chunk_stream(
        &self,
        source: &Playback,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        let p = self.live()?;
        if p.handle != source.handle || p.epoch != source.epoch {
            return Err(self.moved_on(source));
        }
        match self
            .0
            .backend
            .open_chunk(&p.handle, source.epoch, offset, length)
            .await
        {
            Err(SdkError::PlaybackExpired) => {
                self.replace(&p.handle, Restart::Resume { at: None })
                    .await?;
                Err(self.moved_on(source))
            }
            answer => {
                if answer.is_ok() {
                    self.read_now();
                }
                answer
            }
        }
    }

    /// The most whole segments a stream's need is worked out over.
    const RECENT_SEGMENTS: usize = 4;
    /// The least time between two asks to be planned for the link.
    const LIMIT_EVERY: Duration = Duration::from_secs(30);

    /// HLS segment `n` read from `offset`: once it is whole, what
    /// it held is noted against its time, and an Auto playback whose
    /// link carries less than its segments need asks to be planned again
    /// for the link, as the direct reader does when it stalls. A
    /// ladder is left to the player, which moves between its rungs.
    fn segment_read(&self, n: u32, offset: u64, read: u64, size: u64, complete: bool) {
        if n == 0 || !complete || offset + read != size {
            return;
        }
        let link = self
            .0
            .backend
            .link_meter()
            .and_then(|meter| meter.rate(std::time::Instant::now()));
        let mut state = self.0.state.lock();
        let index = n as usize - 1;
        let (Some(start), Some(end)) = (state.segments.get(index), state.segments.get(index + 1))
        else {
            return;
        };
        let time = end.saturating_sub(*start);
        state.recent_segments.push_back((size, time));
        while state.recent_segments.len() > Self::RECENT_SEGMENTS {
            state.recent_segments.pop_front();
        }
        let ladder = matches!(
            &state.playback.plan,
            PlaybackPlan::Converted { ladder, .. } if !ladder.is_empty()
        );
        let Some(link) = link.map(|bytes| bytes * 8.0) else {
            return;
        };
        if ladder
            || state.options.quality != PlaybackQuality::Auto
            || state.recent_segments.len() < 2
            || state
                .limit_asked
                .is_some_and(|at| at.elapsed() < Self::LIMIT_EVERY)
            || !too_slow(link, state.recent_segments.make_contiguous())
        {
            return;
        }
        state.limit_asked = Some(std::time::Instant::now());
        drop(state);
        let this = self.clone();
        self.0.runtime.spawn(async move {
            if let Err(error) = this.limit(link as u64).await {
                let _ = this.0.errors.send(error);
            }
        });
    }
    /// HLS subtitle segment `n` (from 1), resumed through as
    /// [`Self::read_segment`] from offset 0.
    pub async fn read_subtitle_segment(&self, n: u32) -> Result<Subtitle, SdkError> {
        let backend = &self.0.backend;
        self.resuming(self.segment_start(n), move |p| async move {
            backend.subtitle_segment(&p.handle, n).await
        })
        .await
    }
    /// Where media segment `n` starts, once the media playlist was read.
    fn segment_start(&self, n: u32) -> Option<Duration> {
        let index = n.checked_sub(1)? as usize;
        self.0.state.lock().segments.get(index).copied()
    }
    fn resumed_error(&self, at: Option<Duration>) -> SdkError {
        let at = at.or(self.0.state.lock().resumed_at).unwrap_or_default();
        SdkError::PlaybackResumed { at }
    }
    async fn replace(&self, old: &PlaybackHandle, restart: Restart) -> Result<(), SdkError> {
        let _control = self.0.control.lock().await;
        self.restart_locked(old, restart).await
    }
    /// Start the playback again in place of `old`, with the tracks and
    /// options it was started with, and swap the new handle in for every
    /// clone. Concurrent callers share one replacement: one that finds
    /// `old` already replaced does nothing.
    async fn restart_locked(&self, old: &PlaybackHandle, restart: Restart) -> Result<(), SdkError> {
        let (before, selection, options) = {
            let mut state = self.0.state.lock();
            if state.closed {
                return Err(SdkError::PlaybackClosed);
            }
            if let Some(ended) = &state.ended {
                return Err(ended.clone());
            }
            // The app is ending it: nothing starts it again but a finish's
            // own resume on a server that cannot save its position else.
            if state.finishing && !state.finish_resume {
                return Err(SdkError::PlaybackClosed);
            }
            if &state.playback.handle != old {
                return Ok(());
            }
            let now = Instant::now();
            let counted = revival(restart);
            while counted
                && state
                    .resumes
                    .front()
                    .is_some_and(|t| now.duration_since(*t) >= Self::RESUME_WINDOW)
            {
                state.resumes.pop_front();
            }
            if counted && state.resumes.len() >= Self::MAX_RESUMES {
                tracing::warn!(
                    handle = %old.as_str(),
                    "the playback expired again; not resuming it more than {} times in {} s",
                    Self::MAX_RESUMES,
                    Self::RESUME_WINDOW.as_secs()
                );
                return Err(SdkError::PlaybackExpired);
            }
            if counted {
                state.resumes.push_back(now);
            }
            let start = match restart {
                Restart::Resume { at } => at.or(state.position),
                Restart::Control { at } | Restart::Reselect { at, .. } => Some(at),
            }
            .or(state.options.start);
            let options = PlaybackOptions {
                start,
                ..state.options.clone()
            };
            let selection = match restart {
                Restart::Reselect { selection, .. } => Some(selection),
                _ => state.selection,
            };
            (state.playback.clone(), selection, options)
        };
        let admission = admitted(
            self.0.runtime.clone(),
            self.0.backend.clone(),
            self.0.item.clone(),
            selection,
            options.clone(),
        )
        .await;
        let mut admission = match admission {
            Ok(admission) => admission,
            Err(error) => {
                if revival(restart) && ends_for_good(&error) {
                    tracing::info!(handle = %old.as_str(), %error, "the playback cannot be resumed");
                    self.0.state.lock().ended = Some(error.clone());
                    self.over_for_good();
                }
                return Err(error);
            }
        };
        let next = admission.playback.as_ref().expect("admitted playback");
        if matches!(restart, Restart::Resume { .. }) && !continues(&before, next) {
            // Dropping the admission stops the new playback.
            tracing::info!(handle = %old.as_str(), "the resumed playback plays differently; not swapped in");
            self.0.state.lock().ended = Some(SdkError::PlaybackChanged);
            self.over_for_good();
            return Err(SdkError::PlaybackChanged);
        }
        let next = admission.playback.take().expect("admitted playback");
        {
            let mut state = self.0.state.lock();
            state.set_playback(next.clone(), &self.0.generation);
            state.server_ended = false;
            state.saved_by_item = None;
            if let Restart::Reselect { selection, .. } = restart {
                state.selection = Some(selection);
            }
            // The budget refills after a stretch of play since this.
            if state.playing_since.is_some() {
                state.playing_since = Some(Instant::now());
            }
            state.resumed_at = match restart {
                Restart::Resume { .. } => Some(options.start.unwrap_or_default()),
                Restart::Control { .. } | Restart::Reselect { .. } => None,
            };
            // The new playback learns where the viewer is (Continue
            // watching) before the player reports again.
            if state.pending.is_none() && state.position.is_some() {
                state.queue_here();
                state.report_now = true;
                self.0.notify.notify_one();
            }
        }
        tracing::info!(
            old = %old.as_str(),
            new = %next.handle.as_str(),
            start_ms = options.start.map(|s| s.as_millis() as u64),
            "the server had ended the playback; started it again"
        );
        if !revival(restart) {
            let (backend, old) = (self.0.backend.clone(), old.clone());
            self.0.runtime.spawn(async move {
                let _ = backend.stop(&old).await;
            });
        }
        let _ = self.0.events.send(PlaybackEvent::HandleChanged {
            handle: next.handle.clone(),
        });
        self.0.changed.send_replace(next);
        Ok(())
    }
    pub async fn seek(&self, position: Duration) -> Result<Playback, SdkError> {
        let this = self.clone();
        self.0
            .runtime
            .spawn(in_this_call(async move { this.seek_inner(position).await }))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    async fn seek_inner(&self, position: Duration) -> Result<Playback, SdkError> {
        let _control = self.0.control.lock().await;
        let before = self.live()?;
        let at = Restart::Control { at: position };
        match self.flush_locked().await {
            Ok(()) => {}
            Err(SdkError::PlaybackExpired) => {
                // Pending progress must not prevent recovery of an idle encode.
                self.restart_locked(&before.handle, at).await?;
                self.0.state.lock().set_position(position);
                self.flush_locked().await?;
                return Ok(self.snapshot());
            }
            Err(error) => return Err(error),
        }
        match self.0.backend.seek(&before.handle, position).await {
            Ok(epoch) => {
                let mut state = self.0.state.lock();
                // A new encode under the same handle.
                let next = Playback {
                    epoch,
                    ..state.playback.clone()
                };
                state.set_playback(next.clone(), &self.0.generation);
                drop(state);
                self.0.changed.send_replace(next);
            }
            Err(SdkError::PlaybackExpired) => self.restart_locked(&before.handle, at).await?,
            Err(error) => {
                self.latch(&before.handle, &error);
                return Err(error);
            }
        }
        let mut state = self.0.state.lock();
        state.set_position(position);
        // Sought while paused: no tick of the player says so, and the
        // place goes at once, as a pause's does (FD-110).
        if state.paused() {
            state.queue_here();
            state.report_now = true;
            self.0.notify.notify_one();
        }
        drop(state);
        Ok(self.snapshot())
    }
    pub async fn change_subtitle(
        &self,
        selected: Option<u32>,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<Playback, SdkError> {
        self.spawn_track_change(TrackPick::Subtitle(selected), bitmap, position)
            .await
    }
    /// The viewer picked audio track `audio` (its place in the item's
    /// audio tracks) at `position`: the playback is planned again with
    /// it, as [`Self::change_subtitle`] plans one, and the server keeps
    /// it as the person's pick for the series or movie (feature
    /// `spoolframe:change-audio`; [`SdkError::FeatureOff`] without it,
    /// and nothing changes: start again with the track instead).
    pub async fn change_audio(
        &self,
        audio: u32,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<Playback, SdkError> {
        self.spawn_track_change(TrackPick::Audio(audio), bitmap, position)
            .await
    }
    async fn spawn_track_change(
        &self,
        pick: TrackPick,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<Playback, SdkError> {
        let this = self.clone();
        self.0
            .runtime
            .spawn(in_this_call(async move {
                this.change_track_inner(pick, bitmap, position).await
            }))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    /// A subtitle or audio pick: the same lock, flush, re-plan and
    /// restart order for both, so a fix to one is a fix to the other.
    async fn change_track_inner(
        &self,
        pick: TrackPick,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<Playback, SdkError> {
        let _control = self.0.control.lock().await;
        let flushed = self.flush_locked().await;
        let p = self.live()?;
        let answer = match flushed {
            Ok(()) => {
                let replan = self.replan(bitmap, position);
                match pick {
                    TrackPick::Subtitle(selected) => {
                        self.0.backend.subtitle(&p.handle, selected, &replan).await
                    }
                    TrackPick::Audio(audio) => {
                        self.0.backend.audio(&p.handle, audio, &replan).await
                    }
                }
            }
            Err(error) => Err(error),
        };
        let changed = match answer {
            Ok(changed) => changed,
            Err(SdkError::PlaybackExpired) => {
                // Started again with the track asked for, where asked.
                {
                    let mut state = self.0.state.lock();
                    pick.apply(state.selection.get_or_insert(Selection::default()));
                    state.options.bitmap = bitmap;
                }
                self.restart_locked(&p.handle, Restart::Control { at: position })
                    .await?;
                self.0.state.lock().set_position(position);
                self.flush_locked().await?;
                return Ok(self.snapshot());
            }
            Err(error) => return Err(error),
        };
        let mut state = self.0.state.lock();
        // A new encode under the same handle, or (a direct play's) the
        // same bytes.
        let next = Playback {
            plan: changed.plan,
            size: changed.size,
            epoch: changed.epoch,
            wan: changed.wan,
            seen_path: changed.seen_path,
            ..state.playback.clone()
        };
        state.set_playback(next, &self.0.generation);
        pick.apply(state.selection.get_or_insert(Selection::default()));
        state.options.bitmap = bitmap;
        state.set_position(position);
        if let Some(chosen) = state.playback.chosen.as_mut() {
            pick.apply(&mut chosen.selection);
        }
        let next = state.playback.clone();
        drop(state);
        self.0.changed.send_replace(next.clone());
        Ok(next)
    }
    /// The link carries only `link_bitrate` bits per second: the
    /// playback is planned again for it where the viewer last was. A plan
    /// that changes is swapped in for every clone, as a subtitle change's
    /// is, and readers of the old one are told to make new ones
    /// ([`SdkError::PlaybackRestarted`]); one that already fits changes
    /// nothing. The direct reader asks for it when it stalls on a link too
    /// slow for the file; an app need not.
    pub async fn limit(&self, link_bitrate: u64) -> Result<Playback, SdkError> {
        let this = self.clone();
        self.0
            .runtime
            .spawn(in_this_call(
                async move { this.limit_inner(link_bitrate).await },
            ))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    async fn limit_inner(&self, link_bitrate: u64) -> Result<Playback, SdkError> {
        let _control = self.0.control.lock().await;
        // A bitrate or the original was the viewer's choice: the link
        // does not overrule it.
        if self.quality() != PlaybackQuality::Auto {
            return self.live();
        }
        let flushed = self.flush_locked().await;
        let p = self.live()?;
        let (position, seen, bitmap) = {
            let state = self.0.state.lock();
            (
                state.position.unwrap_or_default(),
                state.moved,
                state.options.bitmap,
            )
        };
        // A flush that finds the playback ended goes the way the server's
        // own PlaybackExpired does (B4), as for every other control.
        let answer = match flushed {
            Ok(()) => {
                self.0
                    .backend
                    .limit(&p.handle, link_bitrate, &self.replan(bitmap, position))
                    .await
            }
            Err(error) => Err(error),
        };
        let changed = match answer {
            Ok(changed) => changed,
            // Started again where the viewer was: the start carries the
            // link's rate, so it is planned for it as well.
            Err(SdkError::PlaybackExpired) => {
                self.restart_locked(&p.handle, Restart::Control { at: position })
                    .await?;
                self.0.state.lock().replanned_at(position, seen);
                self.flush_locked().await?;
                return Ok(self.snapshot());
            }
            Err(error) => return Err(error),
        };
        if changed.plan == p.plan && changed.epoch == p.epoch {
            return Ok(self.same_plan(changed.wan, changed.seen_path));
        }
        let mut state = self.0.state.lock();
        // A new encode under the same handle.
        let next = Playback {
            plan: changed.plan,
            size: changed.size,
            epoch: changed.epoch,
            wan: changed.wan,
            seen_path: changed.seen_path,
            ..state.playback.clone()
        };
        state.set_playback(next, &self.0.generation);
        state.replanned_at(position, seen);
        let next = state.playback.clone();
        drop(state);
        tracing::info!(
            handle = %p.handle.as_str(),
            link_bitrate,
            epoch = next.epoch,
            "the playback was planned again for its link"
        );
        self.0.changed.send_replace(next.clone());
        Ok(next)
    }
    /// The quality the viewer chose for this playback.
    pub fn quality(&self) -> PlaybackQuality {
        self.0.state.lock().options.quality
    }
    /// Plan the playback again for `quality`, the viewer's choice now, at
    /// `position`. As [`Self::change_subtitle`]: the app makes a
    /// new reader from the result. A choice that gives the same plan
    /// changes nothing but what the next re-plan is for.
    pub async fn change_quality(
        &self,
        quality: PlaybackQuality,
        position: Duration,
    ) -> Result<Playback, SdkError> {
        let this = self.clone();
        let seen = self.0.state.lock().moved;
        self.0
            .runtime
            .spawn(in_this_call(async move {
                this.change_quality_inner(quality, position, seen).await
            }))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    async fn change_quality_inner(
        &self,
        quality: PlaybackQuality,
        position: Duration,
        seen: u64,
    ) -> Result<Playback, SdkError> {
        let _control = self.0.control.lock().await;
        self.change_quality_locked(quality, position, seen).await
    }
    /// A moved share of the uplink for `handle`: plan again for
    /// `quality`, the playback's when the share was heard, where the
    /// viewer is. Whether to was seen before the control lock; a change
    /// that held it since (the viewer's own pick, or a resume under
    /// another handle) wins, and this one is dropped.
    async fn follow_share(
        &self,
        handle: &PlaybackHandle,
        quality: PlaybackQuality,
    ) -> Result<(), SdkError> {
        let _control = self.0.control.lock().await;
        let (position, seen) = {
            let state = self.0.state.lock();
            if state.options.quality != quality || &state.playback.handle != handle || state.closed
            {
                return Ok(());
            }
            (state.position.unwrap_or_default(), state.moved)
        };
        self.change_quality_locked(quality, position, seen)
            .await
            .map(drop)
    }
    /// `seen` is [`State::moved`] when `position` was taken.
    async fn change_quality_locked(
        &self,
        quality: PlaybackQuality,
        position: Duration,
        seen: u64,
    ) -> Result<Playback, SdkError> {
        let flushed = self.flush_locked().await;
        let p = self.live()?;
        let bitmap = self.0.state.lock().options.bitmap;
        let answer = match flushed {
            Ok(()) => {
                self.0
                    .backend
                    .change_quality(&p.handle, quality, &self.replan(bitmap, position))
                    .await
            }
            Err(error) => Err(error),
        };
        let changed = match answer {
            Ok(changed) => changed,
            Err(SdkError::PlaybackExpired) => {
                // Started again where asked, for the quality asked.
                self.0.state.lock().options.quality = quality;
                self.restart_locked(&p.handle, Restart::Control { at: position })
                    .await?;
                self.0.state.lock().replanned_at(position, seen);
                self.flush_locked().await?;
                return Ok(self.snapshot());
            }
            Err(error) => return Err(error),
        };
        let mut state = self.0.state.lock();
        state.options.quality = quality;
        state.replanned_at(position, seen);
        if changed.plan == p.plan && changed.epoch == p.epoch {
            drop(state);
            return Ok(self.same_plan(changed.wan, changed.seen_path));
        }
        // A new encode under the same handle.
        let next = Playback {
            plan: changed.plan,
            size: changed.size,
            epoch: changed.epoch,
            wan: changed.wan,
            seen_path: changed.seen_path,
            ..state.playback.clone()
        };
        state.set_playback(next, &self.0.generation);
        let next = state.playback.clone();
        drop(state);
        self.0.changed.send_replace(next.clone());
        Ok(next)
    }
    /// A re-plan that came back the same: nothing moves, and the playback
    /// takes the server's verdict of this answer ([`Playback::wan`]) and
    /// the path it saw ([`Playback::seen_path`]), told to
    /// [`Self::changes`] when either is another.
    fn same_plan(&self, wan: Option<bool>, seen_path: Option<crate::SeenPath>) -> Playback {
        let mut state = self.0.state.lock();
        let told = state.playback.wan != wan || state.playback.seen_path != seen_path;
        state.playback.wan = wan;
        state.playback.seen_path = seen_path;
        let now = state.playback.clone();
        drop(state);
        if told {
            self.0.changed.send_replace(now.clone());
        }
        now
    }

    /// Report `final_position` and stop. A playback the server had ended
    /// is not started again for it: the position is saved by item, with no
    /// playback (`spoolframe:save-position`'s `SavePosition`), for Continue
    /// watching. Only a server without that feature has the playback
    /// resumed to take the position, then stopped. When the position cannot
    /// be saved (the error returned) but the playback is not over for good,
    /// it stays open with the position still to save: call `finish` again
    /// to save it, or `close` to give it up.
    pub async fn finish(&self, final_position: Duration) -> Result<(), SdkError> {
        // The player is there as this is called, not once the playback's
        // other work has let the end have its turn.
        self.close_at(Some(Place::now(final_position)), Ending::Finish)
            .await
    }
    /// Give the playback up: it is closed once this returns, whatever the
    /// server answers ([`Self::is_closed`]). A position still pending is
    /// sent; on a playback the server ended it is saved with no playback
    /// where the server can, and dropped where it cannot. A close never
    /// starts a playback. A stop that cannot reach the server (the link is
    /// down) is sent again on the server's next connection; the error is
    /// still returned.
    pub async fn close(&self) -> Result<(), SdkError> {
        self.close_at(None, Ending::Close).await
    }
    async fn close_at(&self, position: Option<Place>, ending: Ending) -> Result<(), SdkError> {
        let this = self.clone();
        self.0
            .runtime
            .spawn(in_this_call(async move {
                this.close_at_inner(position, ending).await
            }))
            .await
            .map_err(|e| SdkError::Protocol(format!("playback control task ended: {e}")))?
    }
    async fn close_at_inner(
        &self,
        position: Option<Place>,
        ending: Ending,
    ) -> Result<(), SdkError> {
        {
            let mut state = self.0.state.lock();
            if state.closed {
                return Ok(());
            }
            // Said before the control lock is waited for: what holds it now
            // (a new connection's check, a read's resume) sees the end
            // coming, and starts nothing ([`Self::restart_locked`]).
            state.finishing = true;
        }
        let _control = self.0.control.lock().await;
        {
            let mut state = self.0.state.lock();
            if state.closed {
                return Ok(());
            }
            if let Some(place) = position {
                // A paused player's last word, a few frames off where it
                // paused, is where it paused, and as old.
                if state.paused() {
                    state.stay(place);
                } else {
                    state.arrive(place);
                }
                state.queue_here();
            }
        }
        // A backend whose end saves the last place takes it there, with
        // its age: no report of it goes first, and nothing of that save
        // fails the end or keeps a `finish` open (FD-107).
        let handle = self.snapshot().handle;
        let by_end = self.0.backend.end_saves(&handle);
        let progress = if by_end {
            Ok(())
        } else {
            self.flush_last_locked(ending).await
        };
        let (handle, last, saved_before) = {
            let state = self.0.state.lock();
            (
                state.playback.handle.clone(),
                state.unsaved_place(),
                state.position_saved(),
            )
        };
        let ended = self.0.backend.end(&handle, last).await;
        let stop = match ended.stopped {
            // Gone on the server already: stopped.
            Err(SdkError::PlaybackExpired) => Ok(()),
            answer => answer,
        };
        // Saved by item, at the end or before it (a paused playback the
        // server ended, the last report's own save): the last report's
        // failure leaves nothing to save, to retry or to owe; the stop's
        // answer stands.
        let progress = if ended.saved || saved_before {
            Ok(())
        } else {
            progress
        };
        let mut state = self.0.state.lock();
        // `finish`'s position was not saved (a timeout, the link down) and
        // the playback is not over for good: it stays pending, and the
        // playback open, so the caller's retry of `finish` saves it. That
        // retry finds the server's playback stopped or ended, and saves the
        // position with no playback (or, on a server without that, resumes
        // it to take the position, then stops it).
        let retry = ending == Ending::Finish
            && progress.is_err()
            && state.ended.is_none()
            && state.pending.is_some();
        // A close's position the link could not carry goes with the stop
        // sent later, as that playback's report; a finish left for its
        // retry keeps its own. A stop that went through takes none: the
        // server no longer holds the playback to report to.
        // Never a paired server's item's: its reports go home by item
        // (`route` is `Some`), and a late one could land over what the
        // person watched since.
        let owed_position = match &progress {
            Err(error) if !retry && error.is_transport() && self.0.backend.route().is_none() => {
                state.pending.map(|pending| pending.place.position())
            }
            _ => None,
        };
        if !retry {
            state.closed = true;
            state.pending = None;
        }
        drop(state);
        if !retry {
            self.over_for_good();
        }
        if let Err(error) = &stop
            && owed::owed_after(error)
        {
            owed::send_later(
                &self.0.runtime,
                &self.0.backend,
                error,
                owed::Owed {
                    handle,
                    position: owed_position,
                },
            );
        }
        progress.and(stop)
    }
    /// The last pending position, sent. On a playback the server ended it
    /// is saved with no playback ([`PlaybackBackend::save_position`]);
    /// on a server without that, a `finish` resumes the playback to take
    /// it, and a close drops it: a close never starts one.
    async fn flush_last_locked(&self, ending: Ending) -> Result<(), SdkError> {
        match self.flush_locked().await {
            Err(SdkError::PlaybackExpired) => {}
            answer => return answer,
        }
        match self.save_pending_locked().await {
            Ok(true) => Ok(()),
            Ok(false) if ending == Ending::Finish => {
                // The one start a finish may make: a server without
                // `spoolframe:save-position` takes the position only on a
                // playback.
                let old = self.snapshot().handle;
                self.0.state.lock().finish_resume = true;
                let resumed = self
                    .restart_locked(&old, Restart::Resume { at: None })
                    .await;
                self.0.state.lock().finish_resume = false;
                resumed?;
                self.flush_locked().await
            }
            Ok(false) => {
                tracing::debug!(
                    "the server ended the playback and cannot save a position without one: \
                     the close drops it"
                );
                self.0.state.lock().pending = None;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
    /// Save the pending position of a playback the server ended by item,
    /// with no playback ([`PlaybackBackend::save_position`]): `true` once
    /// saved (or nothing was pending), `false` when the server cannot. One
    /// that failed stays pending.
    async fn save_pending_locked(&self) -> Result<bool, SdkError> {
        let Some(pending) = self.0.state.lock().pending else {
            return Ok(true);
        };
        let saved = self.save_by_item_locked(pending.place).await;
        if matches!(saved, Ok(true)) {
            let mut state = self.0.state.lock();
            if state.pending == Some(pending) {
                state.pending = None;
            }
        }
        saved
    }
    /// Save `place` by item, with no playback
    /// ([`PlaybackBackend::save_position`]): `true` once saved, or for a
    /// track, which has nothing to save; `false` when the server cannot.
    /// What was saved is what was sent ([`State::saved_by_item`]).
    ///
    /// Refused for good (the item is no longer the user's to see, the
    /// session ended), a playback the server ended, or one being finished,
    /// is over, as a resume refused so is ([`Self::restart_locked`]), and
    /// nothing is left pending. One the paired server still plays (a pause
    /// saved, FD-110) goes on: the refusal is the save's, not the play's.
    async fn save_by_item_locked(&self, place: Place) -> Result<bool, SdkError> {
        // A track has no watch state, only its plays: nothing to save, and
        // nothing that ends it.
        if !matches!(self.0.item.kind(), MediaKind::Movie | MediaKind::Episode) {
            return Ok(true);
        }
        match self.0.backend.save_position(&self.0.item, place).await {
            Ok(()) => {
                // The end is not given it again ([`State::unsaved_place`]).
                let mut state = self.0.state.lock();
                state.saved_by_item = Some(place);
                state.home_heard = Instant::now();
                Ok(true)
            }
            Err(SdkError::FeatureOff { .. }) => Ok(false),
            Err(error) => {
                let mut state = self.0.state.lock();
                if ends_for_good(&error) && (state.server_ended || state.finishing) {
                    tracing::info!(%error, "the playback's position cannot be saved");
                    state.ended.get_or_insert(error.clone());
                    state.pending = None;
                    drop(state);
                    self.over_for_good();
                }
                Err(error)
            }
        }
    }
}

/// How a playback is given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// [`ManagedPlayback::finish`]: its position is saved, the playback
    /// resumed for it only on a server that cannot save it otherwise, and
    /// one not saved is left for a retry.
    Finish,
    /// [`ManagedPlayback::close`] and [`ManagedPlayback::flush_and_close`]:
    /// given up. Nothing is started, and it is closed whatever the server
    /// answers.
    Close,
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.notify.notify_one();
        let state = self.state.get_mut();
        if state.closed {
            return;
        }
        let (backend, handle, pending, last) = (
            self.backend.clone(),
            state.playback.handle.clone(),
            state.pending,
            state.unsaved_place(),
        );
        self.runtime.spawn(async move {
            // Not when the end saves the last place itself
            // ([`PlaybackBackend::end_saves`]).
            if let Some(pending) = pending
                && !backend.end_saves(&handle)
            {
                let _ = backend.progress(&handle, pending.place.position()).await;
            }
            let _ = backend.end(&handle, last).await;
        });
    }
}
impl Session {
    pub async fn open_playback(
        &self,
        item: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<ManagedPlayback, SdkError> {
        // A track is kept as it plays, with music downloads.
        let keeper = crate::downloads::Keeper::of(self, item, &options).await;
        let playback =
            ManagedPlayback::open(Arc::new(self.clone()), item.clone(), selection, options).await?;
        if let Some(keeper) = keeper {
            if let Some(feed) = keeper.attach(&playback.snapshot().plan, &playback.0.runtime) {
                let _ = playback.0.segment_feed.set(feed);
            }
            let _ = playback.0.keeper.set(keeper);
        }
        Ok(playback)
    }
}

/// An HLS segment read as it arrives
/// ([`ManagedPlayback::segment_stream`]).
#[derive(Debug)]
pub struct SegmentStream {
    playback: ManagedPlayback,
    body: ChunkStream,
    variant: u32,
    n: u32,
    offset: u64,
    /// Where the segment starts, for the error a resume ends it with.
    at: Option<Duration>,
    /// The handle and generation it was opened under, taken before the
    /// open was awaited: a resume since means the rest would come from
    /// another encode. Its own, whatever other readers of the segment
    /// opened since.
    opened: Opened,
    /// Counted for the step-down already.
    counted: bool,
}

impl SegmentStream {
    /// Tell the keeper what the answer says before any byte of it: the
    /// segment's size and whether it is whole. A segment whose last bytes
    /// came while it was being written is whole at a later answer that
    /// carries none, and a bridge may end it without reading that.
    fn tee_answer(&self) {
        let (size, complete) = (self.body.size, self.body.complete);
        let at = self.offset;
        let (opened, variant, n) = (&self.opened, self.variant, self.n);
        self.playback
            .tee_segment(opened, variant, n, at, &[], size, complete);
    }

    /// The bytes this answer carries.
    pub fn sent(&self) -> u64 {
        self.body.sent
    }

    /// The segment's bytes written so far: all of it once [`Self::complete`].
    pub fn size(&self) -> u64 {
        self.body.size
    }

    /// The encode has finished the segment: `offset + sent()` of `size()`
    /// is all there will be.
    pub fn complete(&self) -> bool {
        self.body.complete
    }

    pub fn epoch(&self) -> u32 {
        self.body.epoch
    }

    /// The bytes handed on so far.
    pub fn received(&self) -> u64 {
        self.body.received()
    }

    /// The next piece, as much as arrived; `None` once all `sent()` bytes
    /// did. [`SdkError::PlaybackResumed`] if the playback was resumed in
    /// another encode since it opened, [`SdkError::PlaybackRestarted`] if
    /// the encode was replaced under the same handle (a seek, a subtitle
    /// or quality change, a re-plan): read the segment again from 0. Any
    /// other error part-way (a lost connection, a stall): read on from
    /// `offset + received()`.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, SdkError> {
        if !self.opened.current(&self.playback.0.state.lock()) {
            return Err(self.playback.segment_moved_on(&self.opened, self.at));
        }
        let piece = self.body.next().await?;
        if let Some(bytes) = &piece {
            let offset = self.offset + self.body.received() - bytes.len() as u64;
            let (size, complete) = (self.body.size, self.body.complete);
            self.playback.tee_segment(
                &self.opened,
                self.variant,
                self.n,
                offset,
                bytes,
                size,
                complete,
            );
        }
        // Counted at the read that hands on a whole segment's last byte: a
        // consumer that stops once it has the length it promised (the
        // iOS bridge's hyper does) never reads the end. The end counts it
        // otherwise; `segment_read` takes only a whole one. Once, either
        // way.
        let last = self.body.complete && self.offset + self.body.received() == self.body.size;
        if (last || piece.is_none()) && !self.counted {
            self.counted = true;
            self.playback.segment_read(
                self.n,
                self.offset,
                self.body.received(),
                self.body.size,
                self.body.complete,
            );
        }
        Ok(piece)
    }

    /// Read on from where this stream stopped, `offset + received()`, up
    /// to `length` bytes: after an error part-way (a lost connection, a
    /// stall), or an answer shorter than the segment. The rest comes from
    /// the encode this stream was opened in, or not at all:
    /// [`SdkError::PlaybackResumed`] or [`SdkError::PlaybackRestarted`] if
    /// the encode was replaced since, as [`Self::next`] says; read the
    /// segment again from 0.
    pub async fn reopen(&self, length: u64) -> Result<SegmentStream, SdkError> {
        let playback = &self.playback;
        let (p, now) = playback.live_opened()?;
        if now != self.opened {
            return Err(playback.segment_moved_on(&self.opened, self.at));
        }
        let offset = self.offset + self.received();
        let body = playback
            .open_rest(&p, self.variant, self.n, offset, length, self.at)
            .await?;
        let stream = SegmentStream {
            playback: playback.clone(),
            body,
            variant: self.variant,
            n: self.n,
            offset,
            at: self.at,
            opened: self.opened.clone(),
            counted: false,
        };
        stream.tee_answer();
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A playlist whose segment lengths add up past what a `Duration`
    /// holds (a broken or hostile server's) gives starts that stop
    /// growing, and no panic.
    #[test]
    fn segment_lengths_too_long_to_add_up_do_not_panic() {
        let playlist = "#EXTINF:1e300,\nseg.m4s\n".repeat(2000);
        let starts = segment_starts(&playlist);
        assert_eq!(
            (starts.len(), starts.last().copied()),
            (2000, Some(Duration::MAX))
        );
    }
    use spoolframe_types::{Container, MediaKind};
    #[derive(Default)]
    struct Backend {
        events: Mutex<Vec<String>>,
        starts: std::sync::atomic::AtomicUsize,
        expired: std::sync::atomic::AtomicBool,
        stopped: std::sync::atomic::AtomicBool,
        hold_start: std::sync::atomic::AtomicBool,
        hold_seek: std::sync::atomic::AtomicBool,
        /// Hold the next quality change on the server until `release`.
        hold_quality: std::sync::atomic::AtomicBool,
        entered: Notify,
        release: Notify,
        /// The server's share events, once a test sends some (PX-46).
        shares: Mutex<Option<broadcast::Sender<PlaybackShare>>>,
        /// Start a progressive conversion, not a direct play.
        converted: std::sync::atomic::AtomicBool,
        /// Chunks read.
        chunks: std::sync::atomic::AtomicUsize,
        /// The subtitle file's answers, in turn; the plan's subtitle is
        /// read as text while any are left.
        subtitles: Mutex<VecDeque<Result<Subtitle, SdkError>>>,
        /// Plays as a paired server's item, from that server.
        routed: std::sync::atomic::AtomicBool,
        /// Direct reads made.
        reads: std::sync::atomic::AtomicUsize,
        /// Starts refused as Busy before one is let through.
        busy: std::sync::atomic::AtomicUsize,
        /// The converted subtitle is copied into the output.
        copy_subtitle: std::sync::atomic::AtomicBool,
        /// The server's subtitle timing changes, once a test sends some.
        timings: Mutex<Option<broadcast::Sender<crate::SubtitleTimingEvent>>>,
        /// The server's verdict on each re-plan.
        wan: Mutex<Option<bool>>,
        /// The encode each re-plan answers with: 0, the same plan, unless
        /// a test asks for a new one.
        replan_epoch: Mutex<u32>,
        /// HLS segment answers, in turn.
        segments: Mutex<VecDeque<Chunk>>,
        /// Each start, position report and stop, and whether it was made
        /// in an app's call ([`CallScope`]).
        in_call: Mutex<Vec<(&'static str, bool)>>,
        /// The server's link, once a test gives one.
        link: Mutex<Option<Arc<crate::link::Link>>>,
    }
    impl Backend {
        fn sent(&self, request: &'static str) {
            let in_call = crate::CallScope::current().is_some();
            self.in_call.lock().push((request, in_call));
        }
    }
    use std::sync::atomic::Ordering::SeqCst;
    fn item() -> MediaId {
        MediaId::new(spoolframe_types::Namespace::Plex, MediaKind::Movie, "1").unwrap()
    }
    fn playback(n: usize) -> Playback {
        Playback {
            handle: PlaybackHandle::from(n.to_string()),
            plan: PlaybackPlan::Direct {
                container: Container::Matroska,
                video: None,
                audio: None,
                subtitle: None,
                source_codec: None,
            },
            size: 100,
            chosen: None,
            epoch: 0,
            markers: vec![],
            duration: None,
            wan: None,
            seen_path: None,
        }
    }
    #[test]
    fn another_plan_encode_or_handle_moves_the_player_and_the_same_does_not() {
        let before = playback(1);
        let encode = Playback {
            epoch: 1,
            ..playback(1)
        };
        let plan = Playback {
            plan: PlaybackPlan::Unsupported { reasons: vec![] },
            ..playback(1)
        };
        let moved =
            [&before, &encode, &plan, &playback(2)].map(|after| moves_player(&before, after));
        assert_eq!(moved, [false, true, true, true]);
    }

    #[async_trait]
    impl PlaybackBackend for Backend {
        async fn start(
            &self,
            _: &MediaId,
            _: Option<Selection>,
            _: PlaybackOptions,
        ) -> Result<Playback, SdkError> {
            if self
                .busy
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                self.events.lock().push("busy".into());
                return Err(SdkError::Busy);
            }
            self.sent("start");
            let n = self.starts.fetch_add(1, SeqCst) + 1;
            if self.hold_start.load(SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let mut p = playback(n);
            if self.converted.load(SeqCst) {
                p.size = 0;
                p.plan = PlaybackPlan::Converted {
                    delivery: spoolframe_types::Delivery::Progressive,
                    container: Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: if self.copy_subtitle.load(SeqCst) {
                        Some(spoolframe_protocol::ConvertedSubtitle {
                            index: 0,
                            action: spoolframe_protocol::SubtitleAction::Copy {
                                format: spoolframe_types::SubtitleFormat::Srt,
                            },
                        })
                    } else {
                        (!self.subtitles.lock().is_empty()).then_some(
                            spoolframe_protocol::ConvertedSubtitle {
                                index: 0,
                                action: spoolframe_protocol::SubtitleAction::Ocr {
                                    from: spoolframe_types::SubtitleFormat::Pgs,
                                    to: spoolframe_types::SubtitleFormat::Srt,
                                },
                            },
                        )
                    },
                    ladder: Vec::new(),
                    reasons: vec![],
                    source_codec: None,
                };
            }
            Ok(p)
        }
        async fn read(&self, h: &PlaybackHandle, _: u64, _: u64) -> Result<Vec<u8>, SdkError> {
            self.reads.fetch_add(1, SeqCst);
            if self.stopped.load(SeqCst) {
                Err(SdkError::PlaybackStopped)
            } else if h.as_str() == "1" && self.expired.load(SeqCst) {
                Err(SdkError::PlaybackExpired)
            } else {
                Ok(vec![42])
            }
        }
        async fn read_segment(
            &self,
            _: &PlaybackHandle,
            _: u32,
            _: u32,
            _: u32,
            _: u64,
            _: u64,
        ) -> Result<Chunk, SdkError> {
            self.segments
                .lock()
                .pop_front()
                .ok_or_else(|| SdkError::NotFound("no more segment answers".into()))
        }
        async fn read_chunk(
            &self,
            _: &PlaybackHandle,
            e: u32,
            _: u64,
            _: u64,
        ) -> Result<Chunk, SdkError> {
            self.chunks.fetch_add(1, SeqCst);
            Ok(Chunk {
                bytes: vec![42],
                size: 1,
                complete: true,
                epoch: e,
            })
        }
        async fn seek(&self, _: &PlaybackHandle, _: Duration) -> Result<u32, SdkError> {
            if self.hold_seek.load(SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(1)
        }
        async fn subtitle(
            &self,
            _: &PlaybackHandle,
            selected: Option<u32>,
            replan: &Replan,
        ) -> Result<PlaybackChange, SdkError> {
            self.events.lock().push(format!(
                "subtitle-change:{selected:?}:{}",
                replan.position.as_secs()
            ));
            Err(SdkError::Busy)
        }
        async fn progress(&self, h: &PlaybackHandle, p: Duration) -> Result<(), SdkError> {
            self.sent("progress");
            // A paired server's item reports home, which knows nothing of
            // that server's stop.
            if self.stopped.load(SeqCst) && !self.routed.load(SeqCst) {
                return Err(SdkError::PlaybackStopped);
            }
            if h.as_str() == "1" && self.expired.load(SeqCst) {
                return Err(SdkError::PlaybackExpired);
            }
            self.events
                .lock()
                .push(format!("progress:{}:{}", h.as_str(), p.as_secs()));
            Ok(())
        }
        async fn stop(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
            self.sent("stop");
            self.events.lock().push(format!("stop:{}", h.as_str()));
            self.entered.notify_one();
            Ok(())
        }
        async fn change_quality(
            &self,
            h: &PlaybackHandle,
            quality: PlaybackQuality,
            replan: &Replan,
        ) -> Result<PlaybackChange, SdkError> {
            self.events.lock().push(format!(
                "quality:{}:{quality:?}:{}",
                h.as_str(),
                replan.position.as_secs()
            ));
            if self.hold_quality.swap(false, SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(PlaybackChange {
                plan: playback(1).plan,
                size: 100,
                epoch: *self.replan_epoch.lock(),
                wan: *self.wan.lock(),
                seen_path: None,
            })
        }
        fn route(&self) -> Option<crate::RemoteMode> {
            self.routed
                .load(SeqCst)
                .then_some(crate::RemoteMode::Direct)
        }
        fn subtitle_timings(
            &self,
        ) -> Option<(
            spoolframe_protocol::EndpointKey,
            broadcast::Receiver<crate::SubtitleTimingEvent>,
        )> {
            let timings = self.timings.lock();
            Some((
                spoolframe_protocol::EndpointKey::from_bytes([1; 32]),
                timings.as_ref()?.subscribe(),
            ))
        }
        async fn read_subtitle(&self, _: &PlaybackHandle) -> Result<Subtitle, SdkError> {
            self.events.lock().push("subtitle".into());
            self.subtitles.lock().pop_front().expect("an answer")
        }
        fn shares(&self) -> Option<broadcast::Receiver<PlaybackShare>> {
            self.shares
                .lock()
                .as_ref()
                .map(broadcast::Sender::subscribe)
        }
        fn link_meter(&self) -> Option<std::sync::Arc<crate::LinkMeter>> {
            None
        }
        async fn set_track_override(
            &self,
            _: &spoolframe_types::MediaId,
            _: spoolframe_protocol::Selection,
        ) -> Result<(), crate::SdkError> {
            Err(crate::SdkError::InvalidInput(
                "no track choices here".into(),
            ))
        }
        fn connection(&self) -> Option<crate::StateWatch> {
            self.link.lock().as_ref().map(|link| link.watch())
        }
    }
    /// A segment whose last bytes came while it was written is whole at
    /// a later answer with none: the keeper is told so, by that answer
    /// alone, though the bridge reads no byte of it.
    #[tokio::test]
    async fn an_answer_with_no_bytes_tells_the_keeper_its_segment_is_whole() {
        let b = Arc::new(Backend::default());
        b.segments.lock().extend([
            Chunk {
                bytes: b"abc".to_vec(),
                size: 3,
                complete: false,
                epoch: 0,
            },
            Chunk {
                bytes: Vec::new(),
                size: 3,
                complete: true,
                epoch: 0,
            },
        ]);
        let p = open(b).await;
        let (feed, mut pieces) = crate::downloads::SegmentFeed::detached(8);
        let _ = p.0.segment_feed.set(feed);
        let mut stream = p.segment_stream(0, 1, 0, 1 << 20).await.unwrap();
        while stream.next().await.unwrap().is_some() {}
        let rest = stream.reopen(1 << 20).await.unwrap();
        drop((rest, stream, p));
        let mut told = Vec::new();
        while let Some(piece) = pieces.recv().await {
            told.push((piece.offset, piece.bytes.len(), piece.size, piece.complete));
        }
        assert_eq!(told.last(), Some(&(3, 0, 3, true)), "{told:?}");
    }

    async fn open(b: Arc<Backend>) -> ManagedPlayback {
        ManagedPlayback::open(b, item(), None, PlaybackOptions::default())
            .await
            .unwrap()
    }
    async fn until(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !done() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    fn share(handle: &str, max_bitrate: Option<u64>) -> PlaybackShare {
        PlaybackShare {
            handle: PlaybackHandle::from(handle),
            max_bitrate,
        }
    }

    /// The tests a caller makes of it read it as it is now, with no copy.
    #[tokio::test]
    async fn a_playback_is_read_as_it_is_now() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        let p = open(b).await;
        let now = p.snapshot();
        assert_eq!(
            (
                p.is_planned(&now.plan),
                p.is_planned(&playback(1).plan),
                p.is_converted(),
                p.is_handle(&PlaybackHandle::from("1")),
                p.is_handle(&PlaybackHandle::from("2")),
            ),
            (true, false, true, true, false)
        );
    }

    /// PX-46: the server tells this playback its share moved; in Auto it
    /// plans itself again where the viewer is. Another handle's event, or
    /// a quality the viewer chose, changes nothing.
    #[tokio::test]
    async fn a_moved_share_plans_an_auto_playback_again() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(42)).unwrap();
        shares.send(share("someone-else", Some(1_000_000))).unwrap();
        assert_eq!(p.share(), None, "another playback's share");
        shares.send(share("1", Some(4_500_000))).unwrap();
        until(|| {
            b.events
                .lock()
                .iter()
                .any(|e| e.starts_with("quality:1:Auto:42"))
        })
        .await;
        assert_eq!(p.share(), Some(share("1", Some(4_500_000))));
        assert_eq!(
            b.events
                .lock()
                .iter()
                .filter(|e| e.starts_with("quality:"))
                .count(),
            1
        );
        // Chosen by the viewer: the share is not theirs to follow.
        p.change_quality(PlaybackQuality::Bitrate(4_000_000), Duration::from_secs(42))
            .await
            .unwrap();
        shares.send(share("1", Some(3_000_000))).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Kept all the same, for the app to show.
        assert_eq!(p.share(), Some(share("1", Some(3_000_000))));
        assert_eq!(
            b.events
                .lock()
                .iter()
                .filter(|e| e.starts_with("quality:"))
                .cloned()
                .collect::<Vec<_>>(),
            ["quality:1:Auto:42", "quality:1:Bitrate(4000000):42"],
            "planned again only for Auto and the viewer's pick"
        );
    }

    /// A lift of the share (reaching the LAN) plans a quality the viewer
    /// chose again too, for that same quality: the server plans it with
    /// no WAN limit now.
    #[tokio::test]
    async fn a_lifted_share_plans_a_chosen_quality_again_as_chosen() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        p.change_quality(PlaybackQuality::Original, Duration::from_secs(42))
            .await
            .unwrap();
        *b.replan_epoch.lock() = 1;
        shares.send(share("1", None)).unwrap();
        until(|| p.snapshot().epoch == 1).await;
        assert_eq!(
            b.events
                .lock()
                .iter()
                .filter(|e| e.starts_with("quality:"))
                .cloned()
                .collect::<Vec<_>>(),
            ["quality:1:Original:42", "quality:1:Original:42"],
        );
        assert_eq!(p.quality(), PlaybackQuality::Original);
    }

    /// A playback that fell behind the server's share events may have
    /// missed the lift of its share: in Auto it plans itself again where
    /// the viewer is, as for a moved share.
    #[tokio::test]
    async fn share_events_missed_while_behind_plan_an_auto_playback_again() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(1);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(42)).unwrap();
        // Two at once for a channel of one: the follower lags past both,
        // its own lift among them.
        shares.send(share("1", None)).unwrap();
        shares.send(share("someone-else", Some(1_000_000))).unwrap();
        until(|| {
            b.events
                .lock()
                .iter()
                .any(|e| e.starts_with("quality:1:Auto:42"))
        })
        .await;
        assert_eq!(p.share(), None, "what it missed is not known");
    }

    /// A device whose connection reached the LAN after its play was
    /// planned off it: the server lifts the play's share (`PlaybackShare`
    /// with no limit), the playback plans itself again where the viewer
    /// is, and the player moves to the new plan, which the server made as
    /// a LAN one.
    #[tokio::test]
    async fn a_share_lifted_on_reaching_the_lan_plans_the_play_again_where_it_is() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(42)).unwrap();
        let generation = p.generation();
        *b.wan.lock() = Some(false);
        *b.replan_epoch.lock() = 1;
        shares.send(share("1", None)).unwrap();
        until(|| p.snapshot().epoch == 1).await;
        assert_eq!(
            b.events
                .lock()
                .iter()
                .filter(|e| e.starts_with("quality:"))
                .cloned()
                .collect::<Vec<_>>(),
            vec!["quality:1:Auto:42".to_owned()],
            "planned again once, where the viewer was"
        );
        assert_eq!(p.share(), Some(share("1", None)));
        assert_eq!(p.snapshot().wan, Some(false));
        assert_ne!(p.generation(), generation, "the player moves to it");
    }

    /// The iOS build 42 review: the viewer picked Original and ended on
    /// Auto. A share event that arrived while the pick was on the server
    /// found the playback still in Auto and queued a re-plan for Auto
    /// behind it; the re-plan must not undo the pick.
    /// A device that moved off the LAN and re-plans to the same plan:
    /// nothing moves for the player, and the server's verdict is the new
    /// one all the same, told to a watcher.
    #[tokio::test]
    async fn a_re_plan_to_the_same_plan_takes_the_server_s_verdict() {
        let backend = Arc::new(Backend::default());
        *backend.wan.lock() = Some(true);
        let p = open(backend).await;
        assert_eq!(p.snapshot().wan, None);
        let mut changes = p.changes();
        let generation = p.generation();
        let same = p
            .change_quality(PlaybackQuality::Auto, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(same.wan, Some(true));
        assert_eq!(p.snapshot().wan, Some(true));
        assert!(changes.has_changed().unwrap());
        assert_eq!(changes.borrow_and_update().wan, Some(true));
        assert_eq!(p.generation(), generation);
    }

    #[tokio::test]
    async fn a_share_queued_behind_a_quality_pick_does_not_undo_it() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        b.hold_quality.store(true, SeqCst);
        let q = p.clone();
        let pick = tokio::spawn(async move {
            q.change_quality(PlaybackQuality::Original, Duration::from_secs(42))
                .await
        });
        b.entered.notified().await;
        shares.send(share("1", Some(4_500_000))).unwrap();
        // Taken as this playback's, while it was still in Auto.
        until(|| p.share().is_some()).await;
        b.release.notify_one();
        pick.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(p.quality(), PlaybackQuality::Original);
        assert!(
            !b.events
                .lock()
                .iter()
                .any(|e| e.starts_with("quality:1:Auto")),
            "{:?}",
            b.events.lock()
        );
    }

    /// An Auto re-plan takes where the viewer is, then waits for the
    /// server. The player plays on meanwhile; when the answer comes the
    /// place it began at must not replace what the player said since, or
    /// the stop right after it sends that old place (sf-linux on Nimble:
    /// 1806.4 s played, 1800.2 s kept).
    #[tokio::test]
    async fn a_replan_answered_late_keeps_where_the_player_got_to() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        p.set_state(playing(1800)).unwrap();
        b.hold_quality.store(true, SeqCst);
        shares.send(share("1", Some(4_500_000))).unwrap();
        b.entered.notified().await;
        p.set_state(playing(1806)).unwrap();
        b.release.notify_one();
        until(|| p.share().is_some()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        // PlayerSession::end, as the app's stop runs it.
        p.flush_and_close().await.unwrap();
        let events = b.events.lock().clone();
        let tail: Vec<_> = events.iter().rev().take(2).rev().cloned().collect();
        assert_eq!(tail, ["progress:1:1806", "stop:1"], "{events:?}");
    }

    /// B2: the task that follows the server's share events ends with the
    /// playback, instead of staying parked on a channel that never closes
    /// (one task per playback opened, for the life of the app).
    #[tokio::test]
    async fn the_share_task_ends_when_the_playback_is_dropped() {
        let b = Arc::new(Backend::default());
        let (shares, _) = broadcast::channel(4);
        *b.shares.lock() = Some(shares.clone());
        let p = open(b.clone()).await;
        assert_eq!(shares.receiver_count(), 1);
        drop(p);
        until(|| shares.receiver_count() == 0).await;
    }

    /// B3: two opens of one segment from 0, either side of a seek, whose
    /// answers come back in the wrong order. The older one, recorded
    /// last, must not hide the newer: a read of the rest in the current
    /// encode goes on.
    #[tokio::test]
    async fn a_late_older_open_of_a_segment_does_not_hide_a_newer_one() {
        let b = Arc::new(Backend::default());
        let p = open(b).await;
        let older = Opened::now(&p.0.state.lock());
        p.seek(Duration::from_secs(10)).await.unwrap();
        let newer = Opened::now(&p.0.state.lock());
        p.opened_segment(0, 1, &newer);
        p.opened_segment(0, 1, &older);
        assert_eq!(p.rest_of(0, 1, None).map(|(_, o)| o), Ok(newer));
    }

    /// B4: a re-plan for the link whose progress report finds the
    /// playback ended starts it again where the viewer was, as a seek or
    /// a quality change does, instead of failing with PlaybackExpired.
    #[tokio::test]
    async fn a_limit_that_finds_the_playback_ended_starts_it_again() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        b.expired.store(true, SeqCst);
        p.report_position(Duration::from_secs(42)).unwrap();
        let limited = p.limit(1_000_000).await.map(|p| p.handle);
        assert_eq!(limited, Ok(PlaybackHandle::from("2")));
        assert!(
            b.events.lock().contains(&"progress:2:42".into()),
            "{:?}",
            b.events.lock()
        );
    }

    /// Poll `future` to its end on this thread, with no Tokio runtime
    /// entered: as a player's own thread calls the SDK.
    fn block_on_plain_thread<F: Future>(future: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Arc::new(Unpark(std::thread::current())).into();
        let mut cx = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
            std::thread::park();
        }
    }

    /// B5: a read from a thread outside any Tokio runtime that finds the
    /// playback ended resumes it on the playback's own runtime, instead
    /// of failing with InvalidInput.
    #[test]
    fn a_resume_from_outside_a_runtime_starts_the_playback_again() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let b = Arc::new(Backend::default());
        let p = runtime.block_on(open(b.clone()));
        b.expired.store(true, SeqCst);
        assert!(tokio::runtime::Handle::try_current().is_err());
        let read = block_on_plain_thread(p.read(0, 1));
        assert_eq!(read, Ok(vec![42]));
        assert_eq!(p.snapshot().handle, PlaybackHandle::from("2"));
        drop(p);
        drop(runtime);
    }

    /// The player's seek holds the position at its target until it lands.
    #[tokio::test]
    async fn the_position_goes_through_the_seek_gate() {
        let p = open(Arc::new(Backend::default())).await;
        p.seek_started(Duration::from_secs(300));
        assert_eq!(
            p.position(Duration::from_secs(65)),
            Duration::from_secs(300)
        );
        p.seek_done();
        assert_eq!(p.position(Duration::from_secs(65)), Duration::from_secs(65));
    }

    #[test]
    fn a_link_under_what_the_segments_need_is_too_slow() {
        // Four 6 s segments of 6 MB: 8 Mbit/s.
        let segments = [(6_000_000, Duration::from_secs(6)); 4];
        assert!(too_slow(7_000_000.0, &segments));
        assert!(!too_slow(20_000_000.0, &segments));
        // Nothing timed says nothing.
        assert!(!too_slow(1.0, &[(1_000, Duration::ZERO)]));
    }

    #[tokio::test]
    async fn cancelled_start_stops_its_admitted_handle() {
        let b = Arc::new(Backend::default());
        b.hold_start.store(true, SeqCst);
        let task = tokio::spawn(open(b.clone()));
        b.entered.notified().await;
        task.abort();
        let _ = task.await;
        b.release.notify_one();
        until(|| b.events.lock().contains(&"stop:1".into())).await;
    }
    #[tokio::test]
    async fn concurrent_expiry_replaces_one_handle_for_reads_and_progress() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        let mut changes = p.changes();
        b.expired.store(true, SeqCst);
        let (a, c) = tokio::join!(p.read(0, 1), p.read(1, 1));
        assert_eq!(a.unwrap(), vec![42]);
        assert_eq!(c.unwrap(), vec![42]);
        assert_eq!(b.starts.load(SeqCst), 2);
        changes.changed().await.unwrap();
        assert_eq!(changes.borrow().handle.as_str(), "2");
        // A replacement handle can reuse epoch zero. Its bytes do not belong
        // in a reader of the previous handle, even though the epochs match:
        // that reader is told where the playback was resumed.
        assert_eq!(
            p.read_chunk(&playback(1), 0, 1).await,
            Err(SdkError::PlaybackResumed { at: Duration::ZERO })
        );
        p.finish(Duration::from_secs(90)).await.unwrap();
        assert_eq!(*b.events.lock(), vec!["progress:2:90", "stop:2"]);
    }
    /// A direct read streamed by a backend that reads whole says the
    /// file's size, as a streaming one does: a caller ending at `size`
    /// stopped after its first range when it said 0.
    #[tokio::test]
    async fn a_direct_stream_read_whole_says_the_files_size() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        let stream = p.read_stream(0, 1).await.unwrap();
        let size = stream.size;
        assert_eq!(
            (size, stream.into_chunk().await.unwrap().bytes),
            (100, vec![42])
        );
    }
    /// An admin's Stop (P3-15) is the end: the playback is not started
    /// again behind the viewer's back, as an expired one is.
    #[tokio::test]
    async fn a_playback_stopped_on_the_server_is_not_started_again() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        b.stopped.store(true, SeqCst);
        assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackStopped));
        assert_eq!(b.starts.load(SeqCst), 1);
        assert_eq!(p.snapshot().handle.as_str(), "1");
    }
    #[tokio::test]
    async fn final_position_supersedes_pending_and_precedes_stop() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(10)).unwrap();
        p.report_position(Duration::from_secs(20)).unwrap();
        p.finish(Duration::from_secs(30)).await.unwrap();
        assert_eq!(*b.events.lock(), vec!["progress:1:30", "stop:1"]);
        assert_eq!(
            p.report_position(Duration::ZERO),
            Err(SdkError::PlaybackClosed)
        );
        p.close().await.unwrap();
        assert_eq!(b.events.lock().len(), 2);
    }
    #[tokio::test]
    async fn cancelling_seek_still_installs_the_new_epoch() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        b.hold_seek.store(true, SeqCst);
        let q = p.clone();
        let task = tokio::spawn(async move { q.seek(Duration::from_secs(10)).await });
        b.entered.notified().await;
        task.abort();
        let _ = task.await;
        b.release.notify_one();
        until(|| p.snapshot().epoch == 1).await;
        assert_eq!(
            p.read_chunk(&playback(1), 0, 1).await,
            Err(SdkError::PlaybackRestarted { epoch: 1 })
        );
        p.close().await.unwrap();
    }
    #[tokio::test]
    async fn only_the_last_owner_drop_stops_playback() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        let q = p.clone();
        drop(p);
        assert!(b.events.lock().is_empty());
        drop(q);
        until(|| b.events.lock().contains(&"stop:1".into())).await;
    }
    #[tokio::test]
    async fn pending_progress_does_not_block_recovery_on_seek() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(10)).unwrap();
        b.expired.store(true, SeqCst);
        let next = p.seek(Duration::from_secs(60)).await.unwrap();
        assert_eq!(next.handle.as_str(), "2");
        assert_eq!(*b.events.lock(), vec!["progress:2:10"]);
        p.close().await.unwrap();
    }

    /// An app reports on every tick, as often as it likes: the server
    /// hears the first at once, then one in each PROGRESS_EVERY, the
    /// newest. Each report holds an operation on the server, and a user
    /// may hold few of them.
    #[tokio::test(start_paused = true)]
    async fn ticks_however_fast_are_sent_once_per_progress_every() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        for tick in 0..42 {
            p.report_position(Duration::from_millis(tick * 500))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert_eq!(
            progress(&b),
            ["progress:1:0", "progress:1:10", "progress:1:20"]
        );
        assert_eq!(p.last_position(), Some(Duration::from_millis(20_500)));
    }

    /// A move back is the viewer's: it does not wait its turn.
    #[tokio::test(start_paused = true)]
    async fn a_move_back_is_sent_at_once() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(100)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.report_position(Duration::from_secs(50)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(progress(&b), ["progress:1:100", "progress:1:50"]);
    }

    /// A player's jitter backwards is no seek, and waits its turn.
    #[tokio::test(start_paused = true)]
    async fn a_little_move_back_waits_its_turn() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(100)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.report_position(Duration::from_millis(99_500)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(progress(&b), ["progress:1:100"]);
    }

    /// A seek is sent at its target at once, and once: the ticks while it
    /// lands say the same place.
    #[tokio::test(start_paused = true)]
    async fn a_seek_is_sent_at_once_and_its_ticks_wait() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(100)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.seek_started(Duration::from_secs(300));
        for _ in 0..3 {
            p.report_position(Duration::from_secs(100)).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert_eq!(progress(&b), ["progress:1:100", "progress:1:300"]);
    }

    /// An app that stops ticking (a pause) loses nothing: what it said
    /// last goes out when its turn comes.
    #[tokio::test(start_paused = true)]
    async fn the_last_tick_goes_out_after_the_ticks_stop() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(1)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.report_position(Duration::from_secs(2)).unwrap();
        p.report_position(Duration::from_secs(3)).unwrap();
        tokio::time::sleep(ManagedPlayback::PROGRESS_EVERY).await;
        assert_eq!(progress(&b), ["progress:1:1", "progress:1:3"]);
    }

    /// `flush` does not wait its turn.
    #[tokio::test(start_paused = true)]
    async fn a_flush_sends_a_report_waiting_its_turn() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.report_position(Duration::from_secs(1)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        p.report_position(Duration::from_secs(5)).unwrap();
        p.flush().await.unwrap();
        assert_eq!(progress(&b), ["progress:1:1", "progress:1:5"]);
    }

    /// Nor does closing it, or dropping it: nothing reported is lost.
    #[tokio::test(start_paused = true)]
    async fn closing_or_dropping_sends_a_report_waiting_its_turn() {
        let closed = Arc::new(Backend::default());
        let dropped = Arc::new(Backend::default());
        for (b, close) in [(&closed, true), (&dropped, false)] {
            let p = open(b.clone()).await;
            p.report_position(Duration::from_secs(1)).unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            p.report_position(Duration::from_secs(5)).unwrap();
            if close {
                p.close().await.unwrap();
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(progress(&closed), ["progress:1:1", "progress:1:5"]);
        assert_eq!(progress(&dropped), ["progress:1:1", "progress:1:5"]);
    }

    fn progress(b: &Backend) -> Vec<String> {
        b.events
            .lock()
            .iter()
            .filter(|e| e.starts_with("progress:"))
            .cloned()
            .collect()
    }

    fn playing(secs: u64) -> PlayerState {
        PlayerState::Playing {
            pos: Duration::from_secs(secs),
        }
    }

    fn paused(secs: u64) -> PlayerState {
        PlayerState::Paused {
            pos: Duration::from_secs(secs),
        }
    }

    /// A place at `secs` still to send, taken while the player played.
    fn pending(secs: u64) -> Pending {
        Pending {
            place: Place::now(Duration::from_secs(secs)),
            paused: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_playing_playback_reports_every_ten_seconds() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(3)).unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(progress(&b).is_empty(), "{:?}", progress(&b));
        p.set_state(playing(8)).unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(progress(&b), ["progress:1:8"]);
        p.set_state(playing(18)).unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(progress(&b), ["progress:1:8", "progress:1:18"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_move_backwards_is_reported_at_once() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(300)).unwrap();
        p.set_state(playing(300) /* jitter */).unwrap();
        p.set_state(PlayerState::Playing {
            pos: Duration::from_millis(299_500),
        })
        .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(progress(&b).is_empty());
        p.set_state(playing(40)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(progress(&b), ["progress:1:40"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_is_reported_at_once_and_kept_alive_every_minute() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(30)).unwrap();
        p.set_state(paused(31)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(progress(&b), ["progress:1:31"]);
        // Paused again: nothing new to say.
        p.set_state(paused(31)).unwrap();
        tokio::time::sleep(Duration::from_secs(55)).await;
        assert_eq!(progress(&b).len(), 1);
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(progress(&b), ["progress:1:31", "progress:1:31"]);
    }

    /// A paired server's item reports home: the server that plays it is
    /// kept by a read, and home still hears where it is.
    #[tokio::test(start_paused = true)]
    async fn a_paused_paired_servers_item_is_kept_alive_by_a_read() {
        let b = Arc::new(Backend::default());
        b.routed.store(true, SeqCst);
        let p = open(b.clone()).await;
        p.set_state(paused(31)).unwrap();
        tokio::time::sleep(Duration::from_secs(55)).await;
        assert_eq!(b.reads.load(SeqCst), 0);
        // The tick at 70 s, a minute after the pause's report.
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(b.reads.load(SeqCst), 1);
        assert_eq!(progress(&b), ["progress:1:31", "progress:1:31"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_keeps_paused_playbacks_gets_no_keep_alive() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_keepalive_needed(false);
        p.set_state(paused(31)).unwrap();
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(progress(&b), ["progress:1:31"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_conversion_that_reads_nothing_reads_a_byte_every_minute() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        let p = open(b.clone()).await;
        p.set_state(playing(0)).unwrap();
        tokio::time::sleep(Duration::from_secs(55)).await;
        assert_eq!(b.chunks.load(SeqCst), 0);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(b.chunks.load(SeqCst), 1);
        // Reads of its own count as use.
        p.read_chunk(&p.snapshot(), 0, 1).await.unwrap();
        tokio::time::sleep(Duration::from_secs(55)).await;
        assert_eq!(b.chunks.load(SeqCst), 2);
        p.set_keepalive_needed(false);
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(b.chunks.load(SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn flush_and_close_reports_the_last_position_then_stops() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(70)).unwrap();
        p.flush_and_close().await.unwrap();
        assert_eq!(*b.events.lock(), ["progress:1:70", "stop:1"]);
        assert_eq!(p.set_state(playing(71)), Err(SdkError::PlaybackClosed));
        assert_eq!(p.stopped(), Some(PlaybackStopped::Closed));
    }

    /// A backend on a connected link, and the link.
    fn on_a_link() -> (Arc<Backend>, Arc<crate::link::Link>) {
        let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
        link.connected_anew();
        let b = Arc::new(Backend::default());
        *b.link.lock() = Some(link.clone());
        (b, link)
    }

    /// The progress reports sent so far.
    fn reports(b: &Backend) -> usize {
        b.in_call
            .lock()
            .iter()
            .filter(|(r, _)| *r == "progress")
            .count()
    }

    /// The connection is lost and a new one comes, the server holding
    /// the playback still (a blip, a Wi-Fi roam): the playback asks, by
    /// reporting where the viewer is, and goes on as it was. Nothing is
    /// started or stopped, and no restart is spent.
    #[tokio::test]
    async fn a_new_connection_leaves_a_playback_the_server_holds_as_it_is() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        link.show(crate::ConnectionState::Reconnecting { attempt: 1 });
        link.connected_anew();
        until(|| b.events.lock().contains(&"progress:1:42".into())).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*b.events.lock(), ["progress:1:42"]);
        assert_eq!(
            (b.starts.load(SeqCst), p.0.state.lock().resumes.len()),
            (1, 0)
        );
    }

    /// The server restarted and ended the playback: the new connection's
    /// report finds it ended, and it is resumed where the viewer was, once.
    #[tokio::test]
    async fn a_new_connection_resumes_a_playback_the_server_ended() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        b.expired.store(true, SeqCst);
        link.show(crate::ConnectionState::ServerRestarting { attempt: 1 });
        link.connected_anew();
        until(|| b.events.lock().contains(&"progress:2:42".into())).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            (
                b.starts.load(SeqCst),
                p.snapshot().handle.as_str().to_owned()
            ),
            (2, "2".into())
        );
        // The server let the old one go itself.
        assert!(!b.events.lock().contains(&"stop:1".into()));
    }

    /// An admin stopped the playback while the device was away: the new
    /// connection's report says so, and it is over, not started again.
    #[tokio::test]
    async fn a_new_connection_leaves_a_playback_an_admin_stopped_over() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        b.stopped.store(true, SeqCst);
        link.connected_anew();
        until(|| p.stopped().is_some()).await;
        assert_eq!(p.stopped(), Some(PlaybackStopped::ByAdmin));
        assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackStopped));
        assert_eq!(b.starts.load(SeqCst), 1);
    }

    /// Codex #4: an admin's stop ends a playback for good: the read back of
    /// done downloads no longer waits on it while the app holds it.
    #[tokio::test]
    async fn an_admin_stopped_playback_held_by_the_app_lets_downloads_be_read_back() {
        let downloads = crate::downloads::Shared::new(None);
        let (b, _link) = on_a_link();
        let p = open(b.clone()).await;
        // As adopt takes it for a session's playback.
        *p.0.playing.lock() = Some(downloads.playing());
        let while_playing = downloads.is_quiet();
        b.stopped.store(true, SeqCst);
        assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackStopped));
        // Still held, to show how it ended.
        assert_eq!(p.stopped(), Some(PlaybackStopped::ByAdmin));
        assert_eq!((while_playing, downloads.is_quiet()), (false, true));
    }

    /// A read the admin's stop refused ends the playback for good: a
    /// later use, or a new connection, does not start it again.
    #[tokio::test]
    async fn a_read_an_admin_stopped_ends_the_playback() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        b.stopped.store(true, SeqCst);
        assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackStopped));
        assert_eq!(p.stopped(), Some(PlaybackStopped::ByAdmin));
        b.stopped.store(false, SeqCst);
        b.expired.store(true, SeqCst);
        link.connected_anew();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackStopped));
        assert_eq!((b.starts.load(SeqCst), reports(&b)), (1, 0));
    }

    /// A paused playback is left as it is: its next use resumes it if the
    /// server ended it, as before.
    #[tokio::test]
    async fn a_new_connection_leaves_a_paused_playback_alone() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(PlayerState::Paused {
            pos: Duration::from_secs(42),
        })
        .unwrap();
        until(|| reports(&b) == 1).await;
        link.show(crate::ConnectionState::Reconnecting { attempt: 1 });
        link.connected_anew();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!((b.starts.load(SeqCst), reports(&b)), (1, 1));
    }

    /// A paired server's paused item is kept alive by a read: an admin's
    /// stop it meets ends the playback for good, as any use's does.
    #[tokio::test(start_paused = true)]
    async fn a_paused_paired_keep_alive_that_meets_an_admins_stop_ends_it() {
        let b = Arc::new(Backend::default());
        b.routed.store(true, SeqCst);
        let p = open(b.clone()).await;
        p.set_state(PlayerState::Paused {
            pos: Duration::from_secs(42),
        })
        .unwrap();
        b.stopped.store(true, SeqCst);
        tokio::time::sleep(ManagedPlayback::KEEP_ALIVE * 2).await;
        assert_eq!(p.stopped(), Some(PlaybackStopped::ByAdmin));
    }

    /// Paused while the check waited for the control lock (a seek held
    /// it): checked again under the lock, it is left alone.
    #[tokio::test]
    async fn a_playback_paused_while_the_check_waited_is_left_alone() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        b.hold_seek.store(true, SeqCst);
        let q = p.clone();
        let seek = tokio::spawn(async move { q.seek(Duration::from_secs(42)).await });
        b.entered.notified().await;
        link.connected_anew();
        tokio::time::sleep(Duration::from_millis(50)).await;
        p.set_state(PlayerState::Paused {
            pos: Duration::from_secs(43),
        })
        .unwrap();
        b.release.notify_one();
        seek.await.unwrap().unwrap();
        until(|| reports(&b) >= 1).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        // The pause's own report alone.
        assert_eq!(reports(&b), 1, "{:?}", b.events.lock());
    }

    /// A closed playback asks nothing on a new connection.
    #[tokio::test]
    async fn a_closed_playback_asks_nothing() {
        let (b, link) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        p.close().await.unwrap();
        let before = reports(&b);
        link.connected_anew();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!((reports(&b), b.starts.load(SeqCst)), (before, 1));
    }

    /// The client replaced the server's link (new addresses or relays):
    /// the playback follows the new one, whose first connection is new.
    #[tokio::test]
    async fn a_replaced_link_is_followed() {
        let (b, old) = on_a_link();
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        let new = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
        *b.link.lock() = Some(new.clone());
        old.close();
        drop(old);
        tokio::time::sleep(Duration::from_millis(50)).await;
        new.connected_anew();
        until(|| reports(&b) == 1).await;
        // And its next one.
        new.connected_anew();
        until(|| reports(&b) == 2).await;
    }

    #[tokio::test]
    async fn a_lost_transport_starts_a_new_playback_where_the_viewer_was() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        let next = p.restart(RestartCause::TransportLost).await.unwrap();
        assert_eq!(next.handle.as_str(), "2");
        until(|| b.events.lock().contains(&"stop:1".into())).await;
        assert!(b.events.lock().contains(&"progress:2:42".into()));
    }

    /// A restart the app asks for is the app's call: its start and its
    /// position report are made in it, in the tasks the SDK spawns and
    /// waits on. The old playback's stop, left to run on its own, is not.
    #[tokio::test]
    async fn a_restart_is_in_the_apps_call_and_its_stop_left_running_is_not() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        p.set_state(playing(42)).unwrap();
        b.in_call.lock().clear();
        crate::CallScope::new(())
            .run(p.restart(RestartCause::TransportLost))
            .await
            .unwrap();
        until(|| b.events.lock().contains(&"stop:1".into())).await;
        // The stop runs beside the rest: in any order.
        let mut sent = b.in_call.lock().clone();
        sent.sort();
        assert_eq!(sent, [("progress", true), ("start", true), ("stop", false)]);
    }

    /// Other audio is a new playback, started in a task the SDK waits on:
    /// that start is the app's call too.
    #[tokio::test]
    async fn other_audio_starts_in_the_apps_call() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        b.in_call.lock().clear();
        let pick = Selection {
            audio: Some(1),
            subtitle: None,
        };
        crate::CallScope::new(())
            .run(p.change_tracks(pick, false))
            .await
            .unwrap();
        assert!(b.in_call.lock().contains(&("start", true)));
    }

    fn srt(text: &str) -> Result<Subtitle, SdkError> {
        Ok(Subtitle {
            format: spoolframe_types::SubtitleFormat::Srt,
            bytes: text.into(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_subtitle_still_being_read_is_asked_for_every_five_seconds() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        *b.subtitles.lock() = VecDeque::from([
            Err(SdkError::SubtitleNotReady { done_percent: 10 }),
            Err(SdkError::SubtitleNotReady { done_percent: 60 }),
            srt("1\n00:00:01,000 --> 00:00:02,000\nHi\n"),
        ]);
        let p = open(b.clone()).await;
        let asked = Instant::now();
        let file = p.subtitle_file().await.unwrap();
        assert_eq!(asked.elapsed(), 2 * ManagedPlayback::SUBTITLE_RETRY);
        assert_eq!(file.format, spoolframe_types::SubtitleFormat::Srt);
        assert_eq!(
            b.events.lock().iter().filter(|e| *e == "subtitle").count(),
            3
        );
    }

    #[tokio::test]
    async fn an_empty_subtitle_file_is_refused() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        *b.subtitles.lock() = VecDeque::from([srt("  \n")]);
        let p = open(b.clone()).await;
        assert!(matches!(
            p.subtitle_file().await,
            Err(SdkError::Protocol(why)) if why.contains("empty")
        ));
    }

    #[tokio::test]
    async fn a_plan_with_no_subtitle_file_has_none_to_fetch() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        assert!(matches!(
            p.subtitle_file().await,
            Err(SdkError::InvalidInput(_))
        ));
        assert!(b.events.lock().is_empty());
    }

    fn timing(offset_ms: i64, sync: spoolframe_types::SubtitleSync) -> crate::SubtitleTimingEvent {
        crate::SubtitleTimingEvent {
            server: spoolframe_protocol::EndpointKey::from_bytes([1; 32]),
            id: item(),
            track: 0,
            timing: spoolframe_types::SubtitleTiming {
                sync,
                offset_ms,
                offset_by: None,
                offset_at: None,
            },
        }
    }

    /// A playback showing subtitle 0, whose server sends timing changes.
    async fn showing_subtitle(
        b: &Arc<Backend>,
    ) -> (
        ManagedPlayback,
        broadcast::Sender<crate::SubtitleTimingEvent>,
    ) {
        let (timings, _) = broadcast::channel(4);
        *b.timings.lock() = Some(timings.clone());
        let selection = Selection {
            audio: None,
            subtitle: Some(0),
        };
        let p = ManagedPlayback::open(
            b.clone(),
            item(),
            Some(selection),
            PlaybackOptions::default(),
        )
        .await
        .unwrap();
        p.report_position(Duration::from_secs(42)).unwrap();
        (p, timings)
    }

    /// A subtitle in a converted output carries its timing in the
    /// encode: a change on another device plans the playback again.
    #[tokio::test]
    async fn a_retimed_subtitle_in_the_output_plans_the_playback_again() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        b.copy_subtitle.store(true, SeqCst);
        let (_p, timings) = showing_subtitle(&b).await;
        timings
            .send(timing(500, spoolframe_types::SubtitleSync::Original))
            .unwrap();
        until(|| {
            b.events
                .lock()
                .contains(&"subtitle-change:Some(0):42".into())
        })
        .await;
    }

    /// One read as text comes as a file: the app is told to read it
    /// again. A sync that has only begun, or another server's track,
    /// changes nothing.
    #[tokio::test]
    async fn a_retimed_subtitle_file_is_read_again() {
        let b = Arc::new(Backend::default());
        b.converted.store(true, SeqCst);
        *b.subtitles.lock() = VecDeque::from([srt("1")]);
        let (p, timings) = showing_subtitle(&b).await;
        let mut events = p.events();
        let mut elsewhere = timing(100, spoolframe_types::SubtitleSync::Original);
        elsewhere.server = spoolframe_protocol::EndpointKey::from_bytes([2; 32]);
        timings.send(elsewhere).unwrap();
        timings
            .send(timing(0, spoolframe_types::SubtitleSync::Original))
            .unwrap();
        assert_eq!(
            events.recv().await,
            Ok(PlaybackEvent::SubtitleRetimed { track: 0 })
        );
        timings
            .send(timing(0, spoolframe_types::SubtitleSync::Syncing))
            .unwrap();
        timings
            .send(timing(300, spoolframe_types::SubtitleSync::Syncing))
            .unwrap();
        assert_eq!(
            events.recv().await,
            Ok(PlaybackEvent::SubtitleRetimed { track: 0 })
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(events.try_recv().is_err());
        assert!(
            !b.events
                .lock()
                .iter()
                .any(|e| e.starts_with("subtitle-change"))
        );
    }

    /// An AirPlay or Chromecast receiver holds a URL bound to the
    /// handle: a new handle is an event.
    #[tokio::test]
    async fn a_new_handle_is_an_event() {
        let b = Arc::new(Backend::default());
        let p = open(b.clone()).await;
        let mut events = p.events();
        b.expired.store(true, SeqCst);
        p.read(0, 1).await.unwrap();
        assert_eq!(
            events.recv().await,
            Ok(PlaybackEvent::HandleChanged {
                handle: PlaybackHandle::from("2")
            })
        );
        // A seek keeps the handle.
        p.seek(Duration::from_secs(5)).await.unwrap();
        assert!(events.try_recv().is_err());
    }

    async fn next_after(
        b: &Arc<Backend>,
        after: &ManagedPlayback,
    ) -> Result<ManagedPlayback, SdkError> {
        ManagedPlayback::open_after(b.clone(), item(), after, None, PlaybackOptions::default())
            .await
    }

    /// The playback opens the next item through its own backend, waiting
    /// as `open_after` does.
    #[tokio::test(start_paused = true)]
    async fn a_playback_opens_the_next_through_its_own_backend() {
        let b = Arc::new(Backend::default());
        let playing = open(b.clone()).await;
        let asked = Instant::now();
        let next = playing
            .open_next(item(), None, PlaybackOptions::default())
            .await
            .unwrap();
        assert_eq!(asked.elapsed(), Duration::from_secs(10));
        assert_ne!(next.snapshot().handle, playing.snapshot().handle);
    }

    /// Opened at once, the next could end the one playing before its
    /// player read a byte: it waits for that read, 10 s at most.
    #[tokio::test(start_paused = true)]
    async fn the_next_item_waits_for_the_one_playing_to_be_read() {
        let b = Arc::new(Backend::default());
        let playing = open(b.clone()).await;
        let asked = Instant::now();
        next_after(&b, &playing).await.unwrap();
        assert_eq!(asked.elapsed(), Duration::from_secs(10));
        playing.read(0, 1).await.unwrap();
        let asked = Instant::now();
        next_after(&b, &playing).await.unwrap();
        assert_eq!(asked.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_next_item_is_tried_again_four_times_in_all() {
        let b = Arc::new(Backend::default());
        let playing = open(b.clone()).await;
        playing.read(0, 1).await.unwrap();
        b.busy.store(3, SeqCst);
        let asked = Instant::now();
        assert!(next_after(&b, &playing).await.is_ok());
        // 500 ms, then 1 s, then 1.5 s.
        assert_eq!(asked.elapsed(), Duration::from_millis(3_000));
        b.busy.store(4, SeqCst);
        assert_eq!(next_after(&b, &playing).await.err(), Some(SdkError::Busy));
        assert_eq!(b.busy.load(SeqCst), 0);
    }

    /// The viewer picked one item, then another while the first was
    /// still being started: the first's late answer is ended, not played.
    #[tokio::test]
    async fn a_start_overtaken_by_another_is_ended_as_it_answers() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        b.hold_start.store(true, SeqCst);
        let first = {
            let session = session.clone();
            tokio::spawn(async move {
                session
                    .start(item(), None, PlaybackOptions::default())
                    .await
            })
        };
        b.entered.notified().await;
        b.hold_start.store(false, SeqCst);
        let second = {
            let session = session.clone();
            tokio::spawn(async move {
                session
                    .start(item(), None, PlaybackOptions::default())
                    .await
            })
        };
        tokio::task::yield_now().await;
        b.release.notify_one();
        assert_eq!(first.await.unwrap().err(), Some(SdkError::PlaybackClosed));
        let second = second.await.unwrap().unwrap();
        assert_eq!(second.snapshot().handle.as_str(), "2");
        assert_eq!(
            session
                .current()
                .map(|p| p.snapshot().handle.as_str().to_owned()),
            Some("2".into())
        );
        assert!(b.events.lock().contains(&"stop:1".into()));
    }

    fn start_of(
        session: &PlayerSession,
    ) -> impl Future<Output = Result<ManagedPlayback, SdkError>> {
        session.start(item(), None, PlaybackOptions::default())
    }

    /// Two starts asked in turn and polled the other way round, as a
    /// multi-worker runtime can: the second was asked last, so it plays and
    /// the first is overtaken, not the other way, and the first's turn
    /// does not end what the second opened.
    #[tokio::test]
    async fn the_newer_start_plays_though_it_is_polled_first() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        let first = start_of(&session);
        let second = start_of(&session);
        let (second, first) = futures_util::future::join(second, first).await;
        assert_eq!(first.err(), Some(SdkError::PlaybackClosed));
        let second = second.unwrap().snapshot().handle.as_str().to_owned();
        assert_eq!(
            session
                .current()
                .map(|p| p.snapshot().handle.as_str().to_owned()),
            Some(second.clone())
        );
        assert!(!b.events.lock().contains(&format!("stop:{second}")));
    }

    /// A start, then an end polled first: it was asked last, so nothing
    /// plays.
    #[tokio::test]
    async fn an_end_polled_before_the_start_it_followed_still_ends_it() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        let start = start_of(&session);
        let end = session.end();
        let ((), start) = futures_util::future::join(end, start).await;
        assert_eq!(start.err(), Some(SdkError::PlaybackClosed));
        assert!(session.current().is_none());
    }

    /// An end, then a start polled first: the end comes to what the start
    /// was asked after, not to the start.
    #[tokio::test]
    async fn a_start_polled_before_the_end_it_followed_still_plays() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        let end = session.end();
        let start = start_of(&session);
        let (start, ()) = futures_util::future::join(start, end).await;
        let handle = start.unwrap().snapshot().handle.as_str().to_owned();
        assert_eq!(
            session
                .current()
                .map(|p| p.snapshot().handle.as_str().to_owned()),
            Some(handle)
        );
    }

    /// A request counts from when it is asked, polled or not: one dropped
    /// unpolled overtakes the start before it, as it would have played, and
    /// holds up nothing after it.
    #[tokio::test]
    async fn a_start_dropped_unpolled_overtakes_but_holds_up_nothing() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        let first = start_of(&session);
        drop(start_of(&session));
        assert_eq!(first.await.err(), Some(SdkError::PlaybackClosed));
        assert!(session.current().is_none());
        let third = start_of(&session)
            .await
            .unwrap()
            .snapshot()
            .handle
            .as_str()
            .to_owned();
        assert_eq!(
            session
                .current()
                .map(|p| p.snapshot().handle.as_str().to_owned()),
            Some(third)
        );
    }

    /// An end still ends what plays, though the start asked after it was
    /// dropped and will never do it.
    #[tokio::test]
    async fn an_end_followed_by_a_dropped_start_still_ends() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        start_of(&session).await.unwrap();
        let end = session.end();
        drop(start_of(&session));
        end.await;
        assert!(session.current().is_none());
    }

    /// Each can be spawned as it is, so it is numbered before it is.
    #[test]
    fn a_start_and_an_end_need_no_session_to_outlive_them() {
        fn spawnable(_: impl Future + Send + 'static) {}
        let session = PlayerSession::new(Arc::new(Backend::default()));
        spawnable(session.start(item(), None, PlaybackOptions::default()));
        spawnable(session.end());
    }

    /// A new start stops what played, after its last report, before it
    /// is asked; an end stops it too.
    #[tokio::test]
    async fn a_start_ends_what_played_first_and_an_end_ends_it() {
        let b = Arc::new(Backend::default());
        let session = PlayerSession::new(b.clone());
        let one = session
            .start(item(), None, PlaybackOptions::default())
            .await
            .unwrap();
        one.report_position(Duration::from_secs(30)).unwrap();
        session
            .start(item(), None, PlaybackOptions::default())
            .await
            .unwrap();
        session.end().await;
        assert_eq!(*b.events.lock(), ["progress:1:30", "stop:1", "stop:2"]);
        assert!(session.current().is_none());
        assert_eq!(
            session.restart(RestartCause::Expired).await.err(),
            Some(SdkError::PlaybackClosed)
        );
    }

    #[test]
    fn an_error_says_whether_the_playback_is_over_for_good() {
        assert_eq!(
            PlaybackStopped::of(&SdkError::PlaybackStopped),
            Some(PlaybackStopped::ByAdmin)
        );
        assert_eq!(
            PlaybackStopped::of(&SdkError::PlaybackExpired),
            Some(PlaybackStopped::TooManyRestarts)
        );
        assert_eq!(PlaybackStopped::of(&SdkError::Busy), None);
    }

    /// A server that ends every live playback on `expire`, as idling out,
    /// a restart or a device gone do; it records each start.
    mod resume {
        use super::*;
        use spoolframe_types::{Container, Delivery};
        use std::collections::HashSet;

        #[derive(Default)]
        struct Server {
            live: Mutex<HashSet<String>>,
            starts: Mutex<Vec<(Option<Selection>, PlaybackOptions)>>,
            refuse: Mutex<Option<SdkError>>,
            /// Every start asked for, refused or not.
            asked: std::sync::atomic::AtomicUsize,
            delivery: Mutex<Option<Delivery>>,
            reports: Mutex<Vec<(String, u64)>>,
            /// Hold the next segment read, once the handle was found live,
            /// until `release`: an answer still on the link.
            hold_read: std::sync::atomic::AtomicBool,
            entered: Notify,
            release: Notify,
            /// Each segment's size; 1 byte if unset.
            segment_len: Mutex<Option<u64>>,
            /// The link the server is on, once a test measures one.
            meter: Mutex<Option<Arc<crate::LinkMeter>>>,
            /// Each link bitrate it was asked to plan for.
            limits: Mutex<Vec<u64>>,
            /// When set, a limit replaces the encode under the same handle
            /// with this epoch, as the server's re-plan for a slow link
            /// does; else it is refused.
            replan_epoch: Mutex<Option<u32>>,
            /// The plan of the last start.
            plan: Mutex<Option<PlaybackPlan>>,
            /// Each track choice kept.
            overrides: Mutex<Vec<Selection>>,
            /// The next progress report fails with this, once.
            fail_progress: Mutex<Option<SdkError>>,
            /// Has `spoolframe:save-position`: a position is saved with no
            /// playback.
            saves: std::sync::atomic::AtomicBool,
            /// Each position saved with no playback, in seconds.
            saved: Mutex<Vec<u64>>,
            /// Not reached: every request times out on the link.
            down: std::sync::atomic::AtomicBool,
            /// The server's link, once a test gives one.
            link: Mutex<Option<Arc<crate::link::Link>>>,
            /// The next position saved with no playback fails with this.
            fail_save: Mutex<Option<SdkError>>,
            /// The next stop fails with this, once.
            fail_stop: Mutex<Option<SdkError>>,
            /// Every stop fails with this.
            refuse_stops: Mutex<Option<SdkError>>,
            /// Stops asked for, answered or not.
            stops: std::sync::atomic::AtomicUsize,
            /// Each end ([`PlaybackBackend::end`]): its handle, and the
            /// position it was given to save, in seconds.
            ends: Mutex<Vec<(String, Option<u64>)>>,
            /// How old each place was as it came to be saved, at an end or
            /// with no playback ([`Place::ago`]), in order.
            ages: Mutex<Vec<Duration>>,
            /// A paired server's item, played from that server
            /// ([`PlaybackBackend::route`]).
            direct: std::sync::atomic::AtomicBool,
            /// Its end saves the last place itself
            /// ([`PlaybackBackend::end_saves`]).
            end_saves: std::sync::atomic::AtomicBool,
            /// Hold the next direct read, before the handle is looked at,
            /// until `release`: a read on the link as something else runs.
            hold_direct: std::sync::atomic::AtomicBool,
            /// Itself, held weakly: what a stop sent later reaches it by,
            /// as a session reaches its client.
            this: Mutex<Option<std::sync::Weak<Server>>>,
            /// The item's watch row, as home keeps it: the position in
            /// seconds and as of when. A report writes it as now; a save
            /// by item only over a row no newer than its place (FD-107),
            /// by the row's whole seconds, as home's store judges it.
            row: Mutex<Option<(u64, Instant)>>,
            /// What the rows' whole seconds count from: the playback's
            /// opening (`opened`).
            epoch: std::sync::OnceLock<Instant>,
            /// Home is away: every save by item times out while set.
            home_away: std::sync::atomic::AtomicBool,
            /// When home took each report or save by item, and whether it
            /// wrote it: a paired item's play there opens at a written one
            /// and stays open while any come.
            heard: Mutex<Vec<(Instant, bool)>>,
        }
        impl Server {
            /// The plays home keeps of the item, as a paired item's are
            /// (`Plays::remote_progressed`, `Plays::remote_kept`): one
            /// opens at a report or a save written, any save keeps it
            /// open, and the idle sweep closes it after 30 minutes with
            /// none, so the next written one opens another.
            fn plays(&self) -> usize {
                let (mut plays, mut open) = (0, None::<Instant>);
                for &(at, written) in self.heard.lock().iter() {
                    if open.is_some_and(|last| at - last >= Duration::from_secs(30 * 60)) {
                        open = None;
                    }
                    if open.is_some() || written {
                        plays += usize::from(open.is_none());
                        open = Some(at);
                    }
                }
                plays
            }
            /// `at` in the whole seconds home's rows are kept in.
            fn secs(&self, at: Instant) -> u64 {
                at.saturating_duration_since(*self.epoch.get_or_init(Instant::now))
                    .as_secs()
            }
            fn expire(&self) {
                self.live.lock().clear();
            }
            fn reached(&self) -> Result<(), SdkError> {
                if self.down.load(SeqCst) {
                    Err(SdkError::TimedOut("the server".into()))
                } else {
                    Ok(())
                }
            }
            fn alive(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
                self.reached()?;
                if self.live.lock().contains(h.as_str()) {
                    Ok(())
                } else {
                    Err(SdkError::PlaybackExpired)
                }
            }
            fn started(&self) -> usize {
                self.starts.lock().len()
            }
            fn last_start(&self) -> Option<Duration> {
                self.starts.lock().last().unwrap().1.start
            }
        }
        /// Five 6 s segments.
        const PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:6.000,\nseg1.m4s\n#EXTINF:6.000,\nseg2.m4s\n#EXTINF:6.000,\nseg3.m4s\n\
            #EXTINF:6.000,\nseg4.m4s\n#EXTINF:6.000,\nseg5.m4s\n#EXT-X-ENDLIST\n";
        #[async_trait]
        impl PlaybackBackend for Server {
            async fn start(
                &self,
                _: &MediaId,
                selection: Option<Selection>,
                options: PlaybackOptions,
            ) -> Result<Playback, SdkError> {
                self.asked.fetch_add(1, SeqCst);
                self.reached()?;
                if let Some(e) = self.refuse.lock().clone() {
                    return Err(e);
                }
                let mut starts = self.starts.lock();
                starts.push((selection, options));
                let handle = starts.len().to_string();
                self.live.lock().insert(handle.clone());
                let mut p = playback(0);
                p.handle = PlaybackHandle::from(handle);
                if let Some(delivery) = *self.delivery.lock() {
                    p.size = 0;
                    p.plan = PlaybackPlan::Converted {
                        delivery,
                        container: Container::Mp4,
                        video: None,
                        audio: None,
                        subtitle: None,
                        ladder: Vec::new(),
                        reasons: vec![],
                        source_codec: None,
                    };
                }
                *self.plan.lock() = Some(p.plan.clone());
                Ok(p)
            }
            async fn read(&self, h: &PlaybackHandle, _: u64, _: u64) -> Result<Vec<u8>, SdkError> {
                if self.hold_direct.swap(false, SeqCst) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                self.alive(h)?;
                Ok(vec![42])
            }
            async fn read_chunk(
                &self,
                h: &PlaybackHandle,
                e: u32,
                _: u64,
                _: u64,
            ) -> Result<Chunk, SdkError> {
                self.alive(h)?;
                Ok(Chunk {
                    bytes: vec![42],
                    size: 1,
                    complete: true,
                    epoch: e,
                })
            }
            async fn seek(&self, h: &PlaybackHandle, _: Duration) -> Result<u32, SdkError> {
                self.alive(h)?;
                Ok(1)
            }
            async fn subtitle(
                &self,
                h: &PlaybackHandle,
                _: Option<u32>,
                _: &Replan,
            ) -> Result<PlaybackChange, SdkError> {
                self.alive(h)?;
                Err(SdkError::Busy)
            }
            async fn progress(&self, h: &PlaybackHandle, p: Duration) -> Result<(), SdkError> {
                self.alive(h)?;
                if let Some(e) = self.fail_progress.lock().take() {
                    return Err(e);
                }
                self.reports
                    .lock()
                    .push((h.as_str().to_owned(), p.as_secs()));
                *self.row.lock() = Some((p.as_secs(), Instant::now()));
                self.heard.lock().push((Instant::now(), true));
                Ok(())
            }
            async fn stop(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
                self.stops.fetch_add(1, SeqCst);
                if let Some(e) = self.refuse_stops.lock().clone() {
                    return Err(e);
                }
                self.alive(h)?;
                if let Some(e) = self.fail_stop.lock().take() {
                    return Err(e);
                }
                self.live.lock().remove(h.as_str());
                Ok(())
            }
            async fn end(&self, h: &PlaybackHandle, last: Option<Place>) -> Ended {
                self.ends
                    .lock()
                    .push((h.as_str().to_owned(), last.map(|l| l.position().as_secs())));
                self.ages.lock().extend(last.map(|l| l.ago()));
                Ended {
                    stopped: self.stop(h).await,
                    saved: false,
                }
            }
            fn reacquire(&self) -> Option<Reacquire> {
                let this = self.this.lock().clone()?;
                Some(Box::new(move || {
                    this.upgrade()
                        .map(|server| server as Arc<dyn PlaybackBackend>)
                }))
            }
            fn route(&self) -> Option<crate::RemoteMode> {
                self.direct
                    .load(SeqCst)
                    .then_some(crate::RemoteMode::Direct)
            }
            fn end_saves(&self, _: &PlaybackHandle) -> bool {
                self.end_saves.load(SeqCst)
            }
            async fn save_position(&self, _: &MediaId, place: Place) -> Result<(), SdkError> {
                let p = place.position();
                if !self.saves.load(SeqCst) {
                    return Err(SdkError::FeatureOff {
                        feature: spoolframe_protocol::Feature::SavePosition,
                    });
                }
                self.reached()?;
                if self.home_away.load(SeqCst) {
                    return Err(SdkError::TimedOut("home".into()));
                }
                if let Some(e) = self.fail_save.lock().take() {
                    return Err(e);
                }
                self.saved.lock().push(p.as_secs());
                self.ages.lock().push(place.ago());
                let as_of = Instant::now() - place.ago();
                let mut row = self.row.lock();
                let written = row.is_none_or(|(_, at)| self.secs(at) <= self.secs(as_of));
                if written {
                    *row = Some((p.as_secs(), as_of));
                }
                self.heard.lock().push((Instant::now(), written));
                Ok(())
            }
            fn connection(&self) -> Option<crate::StateWatch> {
                self.link.lock().as_ref().map(|link| link.watch())
            }
            fn link_meter(&self) -> Option<Arc<crate::LinkMeter>> {
                self.meter.lock().clone()
            }
            async fn set_track_override(
                &self,
                _: &MediaId,
                selection: Selection,
            ) -> Result<(), SdkError> {
                self.overrides.lock().push(selection);
                Ok(())
            }
            async fn limit(
                &self,
                h: &PlaybackHandle,
                link_bitrate: u64,
                _: &Replan,
            ) -> Result<PlaybackChange, SdkError> {
                self.alive(h)?;
                self.limits.lock().push(link_bitrate);
                match *self.replan_epoch.lock() {
                    Some(epoch) => Ok(PlaybackChange {
                        plan: self.plan.lock().clone().expect("started"),
                        size: 0,
                        epoch,
                        wan: None,
                        seen_path: None,
                    }),
                    // What the plan becomes is not what these tests look at.
                    None => Err(SdkError::Busy),
                }
            }
            async fn manifest(
                &self,
                h: &PlaybackHandle,
                _: ManifestKind,
                _: u32,
            ) -> Result<String, SdkError> {
                self.alive(h)?;
                Ok(PLAYLIST.into())
            }
            async fn read_segment(
                &self,
                h: &PlaybackHandle,
                e: u32,
                _: u32,
                n: u32,
                offset: u64,
                length: u64,
            ) -> Result<Chunk, SdkError> {
                self.alive(h)?;
                if self.hold_read.swap(false, SeqCst) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                let size = self.segment_len.lock().unwrap_or(1);
                let end = offset.saturating_add(length).min(size);
                Ok(Chunk {
                    bytes: vec![n as u8; end.saturating_sub(offset) as usize],
                    size,
                    complete: true,
                    epoch: e,
                })
            }
            fn shares(
                &self,
            ) -> Option<tokio::sync::broadcast::Receiver<crate::managed::PlaybackShare>>
            {
                None
            }
            async fn read_subtitle(
                &self,
                _: &spoolframe_protocol::PlaybackHandle,
            ) -> Result<crate::Subtitle, crate::SdkError> {
                Err(crate::SdkError::InvalidInput(
                    "no subtitle files here".into(),
                ))
            }
            fn subtitle_timings(
                &self,
            ) -> Option<(
                spoolframe_protocol::EndpointKey,
                tokio::sync::broadcast::Receiver<crate::SubtitleTimingEvent>,
            )> {
                None
            }
        }
        /// A screen in an SDR mode, 8 bits.
        fn sdr_display() -> spoolframe_types::DisplayCapabilities {
            spoolframe_types::DisplayCapabilities {
                bit_depth: Some(8),
                hdr: Some(std::collections::BTreeSet::new()),
                video_codecs: None,
                height: None,
                frame_rate: None,
            }
        }

        async fn opened(server: &Arc<Server>) -> ManagedPlayback {
            // Home's rows count whole seconds from here.
            server.epoch.get_or_init(Instant::now);
            let selection = Selection {
                audio: Some(1),
                subtitle: Some(2),
            };
            let options = PlaybackOptions {
                start: Some(Duration::from_secs(5)),
                bitmap: BitmapSubtitles::Text,
                display: Some(sdr_display()),
                delivery: Some(crate::ConversionDelivery::Progressive),
                audio: Some(crate::PlaybackAudio {
                    codecs: [spoolframe_types::AudioCodec::Aac].into(),
                    max_channels: Some(6),
                }),
                ..PlaybackOptions::default()
            };
            ManagedPlayback::open(server.clone(), item(), Some(selection), options)
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_resume_starts_the_same_tracks_at_the_reported_position() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(600)).unwrap();
            p.flush().await.unwrap();
            s.expire();
            assert_eq!(p.read(0, 1).await, Ok(vec![42]));
            let (selection, options) = s.starts.lock()[1].clone();
            assert_eq!(selection, s.starts.lock()[0].0);
            assert_eq!(options.bitmap, BitmapSubtitles::Text);
            assert_eq!(options.start, Some(Duration::from_secs(600)));
            // And for the screen it started for (PGPU-06).
            assert_eq!(options.display, Some(sdr_display()));
            // And the way it was to be converted.
            assert_eq!(
                options.delivery,
                Some(crate::ConversionDelivery::Progressive)
            );
            // And the sound it may carry.
            assert_eq!(s.starts.lock()[0].1.audio, options.audio);
            assert!(options.audio.is_some());
        }

        /// The new playback knows where the viewer is, for Continue
        /// watching, before the player reports again.
        #[tokio::test]
        async fn a_resume_reports_the_last_position_on_the_new_handle() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(600)).unwrap();
            p.flush().await.unwrap();
            s.expire();
            p.read(0, 1).await.unwrap();
            p.flush().await.unwrap();
            assert_eq!(s.reports.lock().last(), Some(&("2".to_owned(), 600)));
        }

        /// A report of a playing player on a playback the server ended
        /// resumes it there.
        #[tokio::test]
        async fn a_progress_report_on_an_expired_playback_resumes_it() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            p.set_state(playing(70)).unwrap();
            p.report_position(Duration::from_secs(70)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(p.snapshot().handle.as_str(), "2");
            assert_eq!(s.last_start(), Some(Duration::from_secs(70)));
            assert_eq!(*s.reports.lock(), vec![("2".to_owned(), 70)]);
        }

        /// Positions alone do not say the player plays: a report with no
        /// state said starts nothing on a playback the server ended.
        #[tokio::test]
        async fn a_report_alone_on_an_expired_playback_starts_nothing() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            p.report_position(Duration::from_secs(70)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(
                (
                    s.asked.load(SeqCst),
                    p.snapshot().handle.as_str().to_owned()
                ),
                (1, "1".into())
            );
        }

        /// The Apple TV asked the dead handle 9 times and froze. A
        /// session that ended is not resumed, and not asked again.
        #[tokio::test]
        async fn a_signed_out_session_is_not_resumed_or_retried() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            *s.refuse.lock() = Some(SdkError::SignInRequired);
            assert_eq!(p.read(0, 1).await, Err(SdkError::SignInRequired));
            assert_eq!(p.read(0, 1).await, Err(SdkError::SignInRequired));
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        /// The item's library was taken away (B-10): the start is
        /// `NotFound`, and that is the end of it.
        #[tokio::test]
        async fn an_item_no_longer_served_is_not_resumed_or_retried() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            *s.refuse.lock() = Some(SdkError::NotFound("item".into()));
            assert_eq!(p.read(0, 1).await, Err(SdkError::NotFound("item".into())));
            assert_eq!(p.read(0, 1).await, Err(SdkError::NotFound("item".into())));
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        #[tokio::test]
        async fn a_playback_the_client_closed_is_not_resumed() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.close().await.unwrap();
            assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackClosed));
            assert_eq!(s.started(), 1);
        }

        /// FD-107: a `finish` whose last report found the playback ended
        /// saves the position by item; the backend's end is not given it
        /// again to save.
        #[tokio::test]
        async fn a_position_the_last_report_saved_by_item_is_not_given_to_the_end() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.expire();
            p.finish(Duration::from_secs(70)).await.unwrap();
            assert_eq!(*s.saved.lock(), [70]);
            let given: Vec<_> = s.ends.lock().iter().map(|(_, last)| *last).collect();
            assert_eq!(given, [None]);
        }

        /// FD-107: a restart stops the handle it replaced with a stop, not
        /// an end: nothing of it is saved, as the playback goes on. Its
        /// close is its one end.
        #[tokio::test]
        async fn the_handle_a_restart_replaced_is_stopped_not_ended() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(60)).unwrap();
            p.flush().await.unwrap();
            p.restart(RestartCause::TransportLost).await.unwrap();
            // The replaced handle's stop runs on a task of its own.
            for _ in 0..1000 {
                if s.stops.load(SeqCst) == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(s.stops.load(SeqCst), 1, "the replaced handle stopped");
            assert_eq!(*s.ends.lock(), [], "not as an end");
            p.close().await.unwrap();
            let ended: Vec<_> = s.ends.lock().iter().map(|(_, last)| *last).collect();
            assert_eq!(ended, [Some(60)]);
        }

        /// FD-107: the end is given the place with how long the player
        /// has been there, from when it got there: a player that says the
        /// same place again (it is paused) has not just arrived.
        #[tokio::test(start_paused = true)]
        async fn the_end_s_place_is_as_old_as_the_player_s_arrival_there() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(60)).unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(40)).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(60),
            })
            .unwrap();
            tokio::time::advance(Duration::from_secs(5)).await;
            p.close().await.unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(45)]);
        }

        /// A place the player moved to since is new.
        #[tokio::test(start_paused = true)]
        async fn the_end_s_place_is_new_once_the_player_moved() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(60)).unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(40)).await;
            p.report_position(Duration::from_secs(100)).unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(5)).await;
            p.close().await.unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(5)]);
        }

        /// A paused player that says where it is again, a few frames off,
        /// has not moved: it has been there since it paused.
        #[tokio::test(start_paused = true)]
        async fn a_paused_player_s_jitter_keeps_when_it_got_there() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            let paused = |ms| PlayerState::Paused {
                pos: Duration::from_millis(ms),
            };
            p.set_state(paused(60_000)).unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(40)).await;
            p.set_state(paused(60_040)).unwrap();
            tokio::time::advance(Duration::from_secs(5)).await;
            p.close().await.unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(45)]);
        }

        /// FD-110: a paused player's `finish`, a few frames off where it
        /// paused, has not moved either: its end is as old as the pause.
        #[tokio::test(start_paused = true)]
        async fn a_paused_finish_s_jitter_keeps_when_the_player_got_there() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_millis(60_000),
            })
            .unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(40)).await;
            p.finish(Duration::from_millis(60_040)).await.unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(40)]);
        }

        /// A direct paired play on a home that saves by item: the end
        /// saves, and so does a pause.
        fn saving_by_item() -> Arc<Server> {
            let s = Arc::new(Server::default());
            s.direct.store(true, SeqCst);
            s.end_saves.store(true, SeqCst);
            s.saves.store(true, SeqCst);
            s
        }

        /// FD-110: where a playback whose end saves by item pauses is
        /// saved by item, not reported: home's throttle held the report
        /// until a stop it never sees of a direct play, and an app that
        /// read home as it finished the playback (the Android TV) resumed
        /// at the report before.
        #[tokio::test(start_paused = true)]
        async fn a_pause_of_a_playback_whose_end_saves_is_saved_by_item() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(playing(50)).unwrap();
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(*s.saved.lock(), [60]);
            assert!(s.reports.lock().is_empty(), "{:?}", s.reports.lock());
        }

        /// FD-110: once the pause is saved, its keep-alive sends nothing
        /// home: a plain report there would be written as now, over what
        /// was watched on another device meanwhile. Its end saves nothing
        /// more.
        #[tokio::test(start_paused = true)]
        async fn a_saved_pause_s_keep_alive_reports_nothing_home() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            p.keep_alive_now().await;
            assert_eq!(*s.saved.lock(), [60]);
            assert!(s.reports.lock().is_empty(), "{:?}", s.reports.lock());
            p.finish(Duration::from_secs(60)).await.unwrap();
            assert_eq!(*s.ends.lock(), [("1".to_owned(), None)]);
        }

        /// FD-110: a place saved by item is that visit: the player back
        /// at the same position after it played on is somewhere new, and
        /// its end saves it again.
        #[tokio::test(start_paused = true)]
        async fn a_position_saved_before_is_saved_again_on_a_later_visit() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            p.set_state(playing(60)).unwrap();
            tokio::time::advance(Duration::from_secs(10)).await;
            p.set_state(playing(70)).unwrap();
            // Back where it paused, to the frame.
            p.set_state(playing(60)).unwrap();
            p.finish(Duration::from_secs(60)).await.unwrap();
            assert_eq!(*s.ends.lock(), [("1".to_owned(), Some(60))]);
        }

        /// The player paused at `secs` on `s`'s playback while home was
        /// away (its save by item failed), and stays paused 2 s, short of
        /// the cadence's next tick (a playing one would send where the
        /// player is then): the place is still to send. Home is back.
        async fn paused_unsaved(s: &Arc<Server>, secs: u64) -> ManagedPlayback {
            let p = opened(s).await;
            s.home_away.store(true, SeqCst);
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(secs),
            })
            .unwrap();
            assert!(p.flush().await.is_err());
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(s.saved.lock().is_empty());
            s.home_away.store(false, SeqCst);
            p
        }

        /// Another device saved `secs` at home just now.
        fn watched_elsewhere(s: &Server, secs: u64) {
            *s.row.lock() = Some((secs, Instant::now()));
        }

        /// FD-110: a paused place still to send goes by item, with its
        /// age, whatever sends it; a control's flush here (a subtitle
        /// change's). As a report it would be written as now, over what
        /// another device saved since.
        #[tokio::test(start_paused = true)]
        async fn a_pending_pause_drained_by_a_control_is_no_report_over_another_device() {
            let s = saving_by_item();
            let p = paused_unsaved(&s, 60).await;
            watched_elsewhere(&s, 600);
            // Its re-plan is refused (Busy): the flush before it is what
            // this looks at.
            let _ = p
                .change_subtitle(None, BitmapSubtitles::Text, Duration::from_secs(60))
                .await;
            assert!(s.reports.lock().is_empty(), "{:?}", s.reports.lock());
            assert_eq!(*s.saved.lock(), [60], "aged, by item");
            assert_eq!(s.row.lock().map(|(at, _)| at), Some(600));
        }

        /// The same once the player plays again, before it reports from
        /// there: the place was taken while paused, and goes as a pause's
        /// does. (Its reports as it plays on are where it is now.)
        #[tokio::test(start_paused = true)]
        async fn a_pending_pause_sent_after_playing_again_is_no_report_over_another_device() {
            let s = saving_by_item();
            let p = paused_unsaved(&s, 60).await;
            watched_elsewhere(&s, 600);
            p.set_state(playing(60)).unwrap();
            p.flush().await.unwrap();
            assert!(s.reports.lock().is_empty(), "{:?}", s.reports.lock());
            assert_eq!(s.row.lock().map(|(at, _)| at), Some(600));
        }

        /// FD-110: a pause's save refused for good (home's copy of the
        /// item is gone for now, the home session ended) is the save's
        /// refusal: the paired server still plays it, and it goes on.
        #[tokio::test(start_paused = true)]
        async fn a_pause_s_save_refused_for_good_does_not_end_the_playback() {
            let s = saving_by_item();
            let p = opened(&s).await;
            *s.fail_save.lock() = Some(SdkError::NotFound("fed:movie".into()));
            p.set_state(paused(60)).unwrap();
            assert!(p.flush().await.is_err());
            assert_eq!(p.set_state(playing(60)), Ok(()));
            assert!(!p.is_closed());
        }

        /// FD-110: a pause whose save failed is tried again each
        /// KEEP_ALIVE, also on a server that needs no keep-alive, with the
        /// pause's age.
        #[tokio::test(start_paused = true)]
        async fn a_failed_pause_save_is_tried_again_at_the_next_keep_alive() {
            let s = saving_by_item();
            let p = paused_unsaved(&s, 60).await;
            p.set_keepalive_needed(false);
            // Away again for the reporter's own try, a cadence after the
            // pause's.
            s.home_away.store(true, SeqCst);
            tokio::time::advance(Duration::from_secs(15)).await;
            assert!(s.saved.lock().is_empty());
            s.home_away.store(false, SeqCst);
            tokio::time::advance(ManagedPlayback::KEEP_ALIVE).await;
            p.keep_alive_now().await;
            assert_eq!(*s.saved.lock(), [60]);
            assert!(s.ages.lock()[0] >= ManagedPlayback::KEEP_ALIVE);
        }

        /// FD-110: a paused player's jitter in a report (`report_position`,
        /// as apps send each tick) is where it paused, and as old.
        #[tokio::test(start_paused = true)]
        async fn a_paused_report_s_jitter_keeps_when_the_player_got_there() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_millis(60_000),
            })
            .unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(40)).await;
            p.report_position(Duration::from_millis(60_040)).unwrap();
            p.close().await.unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(40)]);
        }

        /// FD-110: the saved pause said a few frames off is the same
        /// visit: not saved again.
        #[tokio::test(start_paused = true)]
        async fn a_saved_pause_s_jitter_is_not_saved_again() {
            let s = saving_by_item();
            let p = opened(&s).await;
            let paused = |ms| PlayerState::Paused {
                pos: Duration::from_millis(ms),
            };
            p.set_state(paused(60_000)).unwrap();
            p.flush().await.unwrap();
            p.set_state(paused(60_040)).unwrap();
            p.report_position(Duration::from_millis(60_080)).unwrap();
            p.flush().await.unwrap();
            p.keep_alive_now().await;
            assert_eq!(*s.saved.lock(), [60]);
        }

        /// FD-110: a seek while paused (the player says it is paused
        /// elsewhere) is a new place, saved at once as a pause is.
        #[tokio::test(start_paused = true)]
        async fn a_seek_while_paused_is_saved_at_once() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            p.set_state(paused(90)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(*s.saved.lock(), [60, 90]);
        }

        /// The same through the playback's own seek.
        #[tokio::test(start_paused = true)]
        async fn a_control_seek_while_paused_is_saved_at_once() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            p.seek(Duration::from_secs(90)).await.unwrap();
            p.flush().await.unwrap();
            assert_eq!(*s.saved.lock(), [60, 90]);
        }

        /// FD-110: a pause's save takes its turn as a report does: the
        /// first report after the player plays again waits its turn.
        #[tokio::test(start_paused = true)]
        async fn a_pause_s_save_takes_the_report_s_turn() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            p.set_state(playing(60)).unwrap();
            p.report_position(Duration::from_secs(61)).unwrap();
            assert!(!p.0.state.lock().report_wait().is_zero());
        }

        /// `by` passes in the cadence's steps, each tick of the playback
        /// let run.
        async fn pass(by: Duration) {
            let step = ManagedPlayback::PROGRESS_EVERY;
            let mut left = by;
            while !left.is_zero() {
                let now = left.min(step);
                tokio::time::advance(now).await;
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                left -= now;
            }
        }

        /// FD-110: a paired film played from there and paused 31 minutes,
        /// then played on and finished, is one play at home, at the end's
        /// place: the pause keeps it open with a save a minute, past home's
        /// 30-minute sweep.
        #[tokio::test(start_paused = true)]
        async fn a_long_pause_is_one_play_at_home() {
            let s = saving_by_item();
            let p = opened(&s).await;
            let at = |secs| Duration::from_secs(secs);
            p.set_state(PlayerState::Playing { pos: at(60) }).unwrap();
            p.report_position(at(60)).unwrap();
            p.flush().await.unwrap();
            p.set_state(PlayerState::Paused { pos: at(90) }).unwrap();
            p.flush().await.unwrap();
            pass(at(31 * 60)).await;
            p.set_state(PlayerState::Playing { pos: at(90) }).unwrap();
            p.report_position(at(95)).unwrap();
            p.flush().await.unwrap();
            p.finish(at(95)).await.unwrap();
            assert_eq!(s.plays(), 1);
            assert_eq!(s.row.lock().map(|(at, _)| at), Some(95));
        }

        /// The cost: one save home a minute while paused, none while the
        /// player plays (its reports keep the play open), none once
        /// finished.
        #[tokio::test(start_paused = true)]
        async fn a_paused_playback_saves_home_once_a_minute_and_only_paused() {
            let s = saving_by_item();
            let p = opened(&s).await;
            let at = |secs| Duration::from_secs(secs);
            p.set_state(PlayerState::Playing { pos: at(60) }).unwrap();
            pass(at(5 * 60)).await;
            assert!(s.saved.lock().is_empty(), "none while playing");
            p.set_state(PlayerState::Paused { pos: at(90) }).unwrap();
            p.flush().await.unwrap();
            pass(at(10 * 60)).await;
            let paused = s.saved.lock().len();
            // The pause's own save, then one a minute.
            assert!((10..=11).contains(&paused), "{paused} in 10 minutes");
            p.finish(at(90)).await.unwrap();
            pass(at(5 * 60)).await;
            assert_eq!(s.saved.lock().len(), paused, "none once finished");
        }

        /// FD-110: the minute saves of a long pause refused as older (the
        /// person watched on elsewhere, newer, meanwhile) still keep the one
        /// play open at home: home keeps a play open by any save
        /// (`Plays::remote_kept`), and writes none of them.
        #[tokio::test(start_paused = true)]
        async fn a_long_pause_whose_minute_saves_are_refused_is_one_play() {
            let s = saving_by_item();
            let p = opened(&s).await;
            let at = |secs| Duration::from_secs(secs);
            p.set_state(PlayerState::Paused { pos: at(90) }).unwrap();
            p.flush().await.unwrap();
            pass(at(2)).await;
            watched_elsewhere(&s, 600);
            pass(at(31 * 60)).await;
            let heard = s.heard.lock().clone();
            assert!(heard.len() > 30, "{} saves", heard.len());
            assert!(
                heard[1..].iter().all(|&(_, written)| !written),
                "all refused"
            );
            assert_eq!(s.row.lock().map(|(at, _)| at), Some(600));
            p.set_state(PlayerState::Playing { pos: at(90) }).unwrap();
            p.report_position(at(95)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(s.plays(), 1);
        }

        /// FD-110: home away under a long pause is told to the app once,
        /// not each minute; once a save goes through again, the next
        /// failure is told again.
        #[tokio::test(start_paused = true)]
        async fn a_long_pause_tells_the_app_of_home_away_once() {
            let s = saving_by_item();
            let p = opened(&s).await;
            let mut errors = p.errors();
            let told = |errors: &mut broadcast::Receiver<SdkError>| {
                std::iter::from_fn(|| errors.try_recv().ok()).count()
            };
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(90),
            })
            .unwrap();
            p.flush().await.unwrap();
            s.home_away.store(true, SeqCst);
            pass(Duration::from_secs(5 * 60)).await;
            assert_eq!(told(&mut errors), 1, "the first failure");
            s.home_away.store(false, SeqCst);
            pass(Duration::from_secs(2 * 60)).await;
            assert_eq!(told(&mut errors), 0, "back");
            s.home_away.store(true, SeqCst);
            pass(Duration::from_secs(2 * 60)).await;
            assert_eq!(told(&mut errors), 1, "away again");
        }

        /// The minute's save checks, once its turn comes, that the player
        /// is still paused there: one that played on meanwhile has its own
        /// reports, and its old place is not sent.
        #[tokio::test(start_paused = true)]
        async fn a_minute_save_after_the_player_played_on_is_not_sent() {
            let s = saving_by_item();
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(60),
            })
            .unwrap();
            p.flush().await.unwrap();
            let busy = p.0.control.lock().await;
            // The minute's tick, waiting for its turn.
            pass(ManagedPlayback::KEEP_ALIVE + ManagedPlayback::PROGRESS_EVERY).await;
            p.set_state(PlayerState::Playing {
                pos: Duration::from_secs(60),
            })
            .unwrap();
            drop(busy);
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            assert_eq!(*s.saved.lock(), [60]);
        }

        /// FD-110: a backend whose end saves, but that cannot save by item
        /// without one (`save_position` left as its default), is sent the
        /// pause as a report, as before.
        #[tokio::test(start_paused = true)]
        async fn a_pause_on_a_backend_that_cannot_save_by_item_is_reported() {
            let s = Arc::new(Server::default());
            s.direct.store(true, SeqCst);
            s.end_saves.store(true, SeqCst);
            let p = opened(&s).await;
            p.set_state(paused(60)).unwrap();
            p.flush().await.unwrap();
            assert_eq!(*s.reports.lock(), [("1".to_owned(), 60)]);
        }

        /// A `finish` says where the player is as it is called: the wait
        /// for the playback's other work to let it have its turn is time
        /// the player was already there.
        #[tokio::test(start_paused = true)]
        async fn a_finish_s_place_is_as_old_as_its_call() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            let busy = p.0.control.lock().await;
            let finish = {
                let p = p.clone();
                tokio::spawn(async move { p.finish(Duration::from_secs(70)).await })
            };
            // Until it waits for its turn.
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(20)).await;
            drop(busy);
            finish.await.unwrap().unwrap();
            assert_eq!(*s.ages.lock(), [Duration::from_secs(20)]);
        }

        /// A report still to send keeps when the player got there, through
        /// a send that failed and though the player has moved on since: the
        /// save by item that takes it in the end is as old as it is.
        #[tokio::test(start_paused = true)]
        async fn a_pending_report_keeps_when_the_player_got_there() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.down.store(true, SeqCst);
            p.report_position(Duration::from_secs(60)).unwrap();
            assert!(p.flush().await.is_err());
            tokio::time::advance(Duration::from_secs(40)).await;
            // The player moved on, with no report of it asked for (as a
            // seek leaves it).
            p.0.state.lock().set_position(Duration::from_secs(90));
            s.down.store(false, SeqCst);
            s.expire();
            p.close().await.unwrap();
            assert_eq!(*s.saved.lock(), [60]);
            assert!(s.ages.lock()[0] >= Duration::from_secs(40));
        }

        /// FD-107: a backend whose end saves the last place (a direct
        /// paired play, on a home that saves by item) is sent no last
        /// report: by item it would be written whatever was watched
        /// since, where the save, with its age, is refused. The end is
        /// given the place.
        #[tokio::test(start_paused = true)]
        async fn an_end_that_saves_is_given_the_last_place_and_no_report_goes() {
            let s = Arc::new(Server::default());
            s.end_saves.store(true, SeqCst);
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(50)).unwrap();
            p.flush().await.unwrap();
            tokio::time::advance(Duration::from_secs(20)).await;
            p.finish(Duration::from_secs(60)).await.unwrap();
            assert_eq!(*s.reports.lock(), [("1".to_owned(), 50)]);
            assert_eq!(*s.ends.lock(), [("1".to_owned(), Some(60))]);
        }

        /// Nothing of that save fails the end or keeps a `finish` open:
        /// the stop's answer is the end's, and the playback is closed.
        #[tokio::test(start_paused = true)]
        async fn an_end_that_saves_closes_a_finish_whatever_becomes_of_the_place() {
            let s = Arc::new(Server::default());
            s.end_saves.store(true, SeqCst);
            let p = opened(&s).await;
            // The link fails under any report.
            *s.fail_progress.lock() = Some(SdkError::TimedOut("progress".into()));
            assert_eq!(p.finish(Duration::from_secs(60)).await, Ok(()));
            assert!(p.is_closed());
        }

        /// Dropped, it reports nothing either: its end has the place.
        #[tokio::test(start_paused = true)]
        async fn a_dropped_playback_whose_end_saves_reports_nothing() {
            let s = Arc::new(Server::default());
            s.end_saves.store(true, SeqCst);
            let p = opened(&s).await;
            p.0.state.lock().set_position(Duration::from_secs(60));
            p.0.state.lock().pending = Some(pending(60));
            drop(p);
            for _ in 0..1000 {
                if !s.ends.lock().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(*s.ends.lock(), [("1".to_owned(), Some(60))]);
            assert!(s.reports.lock().is_empty());
        }

        /// One whose end saves nothing (a direct paired play of a track,
        /// which has only its plays) still sends its last report when
        /// dropped, however old: it is what counts the play.
        #[tokio::test(start_paused = true)]
        async fn a_dropped_direct_playback_whose_end_saves_nothing_still_reports() {
            let s = Arc::new(Server::default());
            s.direct.store(true, SeqCst);
            let p = opened(&s).await;
            p.0.state.lock().set_position(Duration::from_secs(60));
            p.0.state.lock().pending = Some(pending(60));
            tokio::time::advance(Duration::from_secs(120)).await;
            drop(p);
            for _ in 0..1000 {
                if !s.ends.lock().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(*s.reports.lock(), [("1".to_owned(), 60)]);
        }

        /// The age counts the time a device slept, which its monotonic
        /// clock does not: the wall clock's count is taken when longer.
        #[tokio::test(start_paused = true)]
        async fn a_place_s_age_counts_the_time_the_device_slept() {
            let hour = Duration::from_secs(3600);
            let now = Place::now(Duration::from_secs(60));
            let slept = Place {
                wall: now.wall - hour,
                ..now
            };
            assert!(slept.ago() >= hour, "{:?}", slept.ago());
        }

        /// A wall clock set back says nothing: the monotonic count stands.
        #[tokio::test(start_paused = true)]
        async fn a_place_s_age_is_the_monotonic_one_when_the_wall_clock_went_back() {
            let hour = Duration::from_secs(3600);
            let now = Place::now(Duration::from_secs(60));
            let set_back = Place {
                wall: now.wall + hour,
                ..now
            };
            tokio::time::advance(Duration::from_secs(7)).await;
            assert_eq!(set_back.ago(), Duration::from_secs(7));
        }

        #[tokio::test(start_paused = true)]
        async fn resumes_are_bounded_per_window() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            for _ in 0..ManagedPlayback::MAX_RESUMES {
                s.expire();
                assert_eq!(p.read(0, 1).await, Ok(vec![42]));
            }
            s.expire();
            assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackExpired));
            assert_eq!(s.started(), 1 + ManagedPlayback::MAX_RESUMES);
            tokio::time::advance(ManagedPlayback::RESUME_WINDOW).await;
            assert_eq!(p.read(0, 1).await, Ok(vec![42]));
        }

        /// One budget: the app's restarts and the SDK's resumes count
        /// together, and two minutes of play make it whole again.
        #[tokio::test(start_paused = true)]
        async fn the_restart_budget_is_shared_and_refilled_by_play() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.restart(RestartCause::TransportLost).await.unwrap();
            for _ in 1..ManagedPlayback::MAX_RESUMES {
                s.expire();
                assert_eq!(p.read(0, 1).await, Ok(vec![42]));
            }
            assert_eq!(
                p.restart(RestartCause::Expired).await,
                Err(SdkError::PlaybackExpired)
            );
            p.set_state(PlayerState::Playing {
                pos: Duration::from_secs(10),
            })
            .unwrap();
            tokio::time::sleep(ManagedPlayback::REFILL_AFTER + Duration::from_secs(10)).await;
            assert!(p.restart(RestartCause::Expired).await.is_ok());
        }

        /// The item's library was taken away under a restart: the playback
        /// says why it is over.
        #[tokio::test]
        async fn a_restart_refused_for_good_says_why() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            *s.refuse.lock() = Some(SdkError::NotFound("item".into()));
            assert!(p.restart(RestartCause::Expired).await.is_err());
            assert_eq!(p.stopped(), Some(PlaybackStopped::Gone));
        }

        /// The progressive output of a new encode begins where it was
        /// started: its bytes do not follow the old reader's.
        #[tokio::test]
        async fn a_progressive_reader_is_told_where_its_playback_resumed() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Progressive);
            let p = opened(&s).await;
            let source = p.snapshot();
            p.report_position(Duration::from_secs(300)).unwrap();
            p.flush().await.unwrap();
            s.expire();
            let resumed = SdkError::PlaybackResumed {
                at: Duration::from_secs(300),
            };
            assert_eq!(p.read_chunk(&source, 4096, 1).await, Err(resumed.clone()));
            assert_eq!(s.last_start(), Some(Duration::from_secs(300)));
            // Another reader of the old handle is told the same.
            assert_eq!(p.read_chunk(&source, 0, 1).await, Err(resumed));
            assert!(p.read_chunk(&p.snapshot(), 0, 1).await.is_ok());
        }

        /// HLS segments are numbered on the item's own time, whatever the
        /// encode started from: the next segment is read from the new
        /// playback with no seam, which begins at that segment.
        #[tokio::test]
        async fn an_hls_segment_read_goes_on_from_the_new_playback() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            p.read_segment(0, 1, 0, 1).await.unwrap();
            s.expire();
            assert_eq!(p.read_segment(0, 4, 0, 1).await.unwrap().bytes, vec![4]);
            assert_eq!(p.snapshot().handle.as_str(), "2");
            // Segment 4 starts at 18 s.
            assert_eq!(s.last_start(), Some(Duration::from_secs(18)));
            s.expire();
            assert_eq!(p.manifest(ManifestKind::Media, 0).await.unwrap(), PLAYLIST);
        }

        /// A new encode's segment need not be the same bytes as the old
        /// one's: the rest of a segment is not spliced on.
        #[tokio::test]
        async fn an_hls_segment_read_part_way_is_read_again_from_its_start() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            s.expire();
            assert_eq!(
                p.read_segment(0, 2, 100, 1).await,
                Err(SdkError::PlaybackResumed {
                    at: Duration::from_secs(6)
                })
            );
            assert_eq!(p.read_segment(0, 2, 0, 1).await.unwrap().bytes, vec![2]);
        }

        /// A segment streamed as it arrives (PX-46) ends when the playback
        /// is resumed under it: the rest would come from another encode.
        /// Opened again from 0, it comes from the new one, whole.
        #[tokio::test]
        async fn a_streamed_hls_segment_ends_when_the_playback_resumes_under_it() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            let mut stream = p.segment_stream(0, 2, 0, 1).await.unwrap();
            assert_eq!((stream.sent(), stream.size()), (1, 1));
            assert!(stream.complete());
            // Another read finds the playback over, and resumes it.
            s.expire();
            assert_eq!(p.read_segment(0, 3, 0, 1).await.unwrap().bytes, vec![3]);
            assert_eq!(
                stream.next().await,
                Err(SdkError::PlaybackResumed {
                    at: Duration::from_secs(6)
                })
            );
            let mut again = p.segment_stream(0, 2, 0, 1).await.unwrap();
            assert_eq!(again.next().await, Ok(Some(vec![2])));
            assert_eq!(again.next().await, Ok(None));
            assert_eq!(again.received(), 1);
            // The rest of a segment begun in the old encode is refused, as
            // a read of it is.
            s.expire();
            p.read_segment(0, 4, 0, 1).await.unwrap();
            assert_eq!(
                p.segment_stream(0, 2, 1, 1).await.err(),
                Some(SdkError::PlaybackResumed {
                    at: Duration::from_secs(6)
                })
            );
        }

        /// The iOS build 42 review, (a): a segment's answer still on the
        /// link when another read resumed the playback is the old encode's,
        /// though it arrives after the resume. It ends as the resume ends a
        /// stream, and its rest is not read from the new encode.
        #[tokio::test]
        async fn a_segment_opened_across_a_resume_belongs_to_the_old_encode() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            s.hold_read.store(true, SeqCst);
            let q = p.clone();
            let open = tokio::spawn(async move { q.segment_stream(0, 2, 0, 1).await });
            s.entered.notified().await;
            s.expire();
            p.read_segment(0, 3, 0, 1).await.unwrap();
            assert_eq!(p.snapshot().handle.as_str(), "2");
            s.release.notify_one();
            let mut stream = open.await.unwrap().unwrap();
            let resumed = SdkError::PlaybackResumed {
                at: Duration::from_secs(6),
            };
            assert_eq!(stream.next().await, Err(resumed.clone()));
            assert_eq!(p.segment_stream(0, 2, 1, 1).await.err(), Some(resumed));
        }

        /// The iOS build 42 review, (b): two readers of one segment, one
        /// opened before a resume and one after. The older one reading on
        /// is refused, though the newer one's open came last; the newer one
        /// reads on.
        #[tokio::test]
        async fn an_older_reader_of_a_segment_does_not_read_on_from_a_newer_encode() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            *s.segment_len.lock() = Some(8);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            let mut old = p.segment_stream(0, 2, 0, 4).await.unwrap();
            assert_eq!(old.next().await, Ok(Some(vec![2; 4])));
            s.expire();
            p.read_segment(0, 3, 0, 8).await.unwrap();
            let mut new = p.segment_stream(0, 2, 0, 4).await.unwrap();
            assert_eq!(new.next().await, Ok(Some(vec![2; 4])));
            assert_eq!(
                old.reopen(4).await.err(),
                Some(SdkError::PlaybackResumed {
                    at: Duration::from_secs(6)
                })
            );
            let mut rest = new.reopen(4).await.unwrap();
            assert_eq!(rest.next().await, Ok(Some(vec![2; 4])));
        }

        /// B1: a re-plan for a slow link replaces the encode under the same
        /// handle, and the server serves segments by number from the new
        /// one. A reader of a segment begun before it does not read its
        /// rest from the new encode: it is told the playback restarted.
        #[tokio::test]
        async fn an_older_reader_of_a_segment_does_not_read_on_after_a_replan() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            *s.segment_len.lock() = Some(8);
            *s.replan_epoch.lock() = Some(7);
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            let mut old = p.segment_stream(0, 2, 0, 4).await.unwrap();
            assert_eq!(old.next().await, Ok(Some(vec![2; 4])));
            // Half of segment 3 read in the old encode, as a range read.
            p.read_segment(0, 3, 0, 4).await.unwrap();

            let replanned = p.limit(1_000).await.unwrap();
            assert_eq!(replanned.handle, p.snapshot().handle);
            assert_eq!(replanned.epoch, 7);
            let restarted = SdkError::PlaybackRestarted { epoch: 7 };

            let mut new = p.segment_stream(0, 2, 0, 4).await.unwrap();
            assert_eq!(new.next().await, Ok(Some(vec![2; 4])));
            assert_eq!(old.reopen(4).await.err(), Some(restarted.clone()));
            assert_eq!(old.next().await, Err(restarted.clone()));
            let mut rest = new.reopen(4).await.unwrap();
            assert_eq!(rest.next().await, Ok(Some(vec![2; 4])));

            // The rest of segment 3 by offset is refused too; read from 0
            // in the new encode, it reads on.
            assert_eq!(p.read_segment(0, 3, 4, 4).await, Err(restarted));
            p.read_segment(0, 3, 0, 4).await.unwrap();
            assert_eq!(p.read_segment(0, 3, 4, 4).await.unwrap().bytes, vec![3; 4]);
        }

        /// A link measured at 1000 bytes/s, far under what 100 kB per
        /// 6 s segment needs.
        fn slow_link() -> Arc<crate::LinkMeter> {
            let meter = Arc::new(crate::LinkMeter::default());
            let now = std::time::Instant::now();
            meter.begin(now - Duration::from_secs(3));
            meter.received(now, 3_000);
            meter.end(now);
            meter
        }

        /// The iOS build 42 review, P1: the bridge (hyper) stops reading a
        /// segment's body once it has the length it promised the player,
        /// and never reads the end of it. A segment read to its last byte
        /// counts as whole for the step-down then, and only once.
        #[tokio::test]
        async fn a_streamed_segment_read_to_its_length_counts_once_for_the_step_down() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Hls);
            *s.segment_len.lock() = Some(100_000);
            *s.meter.lock() = Some(slow_link());
            let p = opened(&s).await;
            p.manifest(ManifestKind::Media, 0).await.unwrap();
            // Read to its end, and the end read too: one segment, not two.
            let mut one = p.segment_stream(0, 1, 0, 100_000).await.unwrap();
            while one.next().await.unwrap().is_some() {}
            drop(one);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(*s.limits.lock(), Vec::<u64>::new());
            // Read to its length and dropped, as the bridge does.
            let mut two = p.segment_stream(0, 2, 0, 100_000).await.unwrap();
            let piece = two.next().await.unwrap().unwrap();
            assert_eq!(piece.len() as u64, two.size());
            drop(two);
            until(|| !s.limits.lock().is_empty()).await;
        }

        /// A link measured at 1000 bytes/s cannot carry 100 bytes in
        /// 10 ms: a stall over 3 s asks once to be planned for it.
        #[tokio::test]
        async fn a_long_stall_on_a_slow_link_plans_once_for_the_link() {
            let s = Arc::new(Server::default());
            *s.meter.lock() = Some(slow_link());
            *s.replan_epoch.lock() = Some(1);
            let p = opened(&s).await;
            let length = Duration::from_millis(10);
            assert_eq!(p.stalled(Duration::from_secs(2), length).await, Ok(None));
            assert!(s.limits.lock().is_empty());
            p.stalled(Duration::from_secs(4), length).await.unwrap();
            p.stalled(Duration::from_secs(9), length).await.unwrap();
            assert_eq!(*s.limits.lock(), [8_000]);
        }

        /// A link that carries the file leaves a stall to the player.
        #[tokio::test]
        async fn a_stall_on_a_link_fast_enough_changes_nothing() {
            let s = Arc::new(Server::default());
            *s.meter.lock() = Some(slow_link());
            let p = opened(&s).await;
            let stalled = p
                .stalled(Duration::from_secs(4), Duration::from_secs(60))
                .await;
            assert_eq!(stalled, Ok(None));
            assert!(s.limits.lock().is_empty());
        }

        /// Other audio comes only with a new playback: started where the
        /// viewer is with the new tracks, the old one stopped, and no
        /// restart budget spent.
        #[tokio::test]
        async fn other_audio_starts_a_new_playback_with_it() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            p.report_position(Duration::from_secs(300)).unwrap();
            let picked = Selection {
                audio: Some(0),
                subtitle: None,
            };
            // Back and forth, past the restart budget.
            for n in 0..=ManagedPlayback::MAX_RESUMES {
                let audio = Some(n as u32 % 2);
                let pick = Selection { audio, ..picked };
                let next = p.change_tracks(pick, true).await.unwrap();
                assert_eq!(next.handle, PlaybackHandle::from(s.started().to_string()));
            }
            let (selection, options) = s.starts.lock()[1].clone();
            assert_eq!(selection, Some(picked));
            assert_eq!(options.start, Some(Duration::from_secs(300)));
            until(|| !s.live.lock().contains("1")).await;
            assert_eq!(s.overrides.lock().len(), 1 + ManagedPlayback::MAX_RESUMES);
        }

        /// The same audio with another subtitle is a change on the
        /// playback, not a new one.
        #[tokio::test]
        async fn a_new_subtitle_with_the_same_audio_changes_the_playback() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            let picked = Selection {
                audio: Some(1),
                subtitle: Some(0),
            };
            // The test server refuses subtitle changes as busy.
            assert_eq!(p.change_tracks(picked, false).await, Err(SdkError::Busy));
            assert_eq!(s.started(), 1);
            assert!(s.overrides.lock().is_empty());
        }

        /// A different plan on the new start is not swapped in.
        #[tokio::test]
        async fn a_resume_that_plans_differently_is_refused_and_stopped() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            *s.delivery.lock() = Some(Delivery::Hls);
            assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackChanged));
            until(|| s.live.lock().is_empty()).await;
            assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackChanged));
            assert_eq!(s.started(), 2);
        }

        /// The final position's report failed (the link dropped) while
        /// the stop went through: the caller's retry of `finish` still
        /// saves it, on the playback resumed for it, and stops that.
        #[tokio::test]
        async fn a_final_position_that_failed_is_saved_by_a_retry() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            *s.fail_progress.lock() = Some(SdkError::TimedOut("progress".into()));
            let first = p.finish(Duration::from_secs(900)).await;
            let again = p.finish(Duration::from_secs(900)).await;
            assert_eq!(
                (first, again, s.reports.lock().clone()),
                (
                    Err(SdkError::TimedOut("progress".into())),
                    Ok(()),
                    vec![("2".to_owned(), 900)]
                )
            );
            assert!(s.live.lock().is_empty());
        }

        /// After a `finish` whose position failed to save, a flush (the
        /// background reporter's, woken by a report before) sends nothing
        /// and starts nothing: the playback stays stopped, its position
        /// the retry's to save.
        #[tokio::test]
        async fn no_flush_after_a_failed_finish() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            *s.fail_progress.lock() = Some(SdkError::TimedOut("progress".into()));
            assert!(p.finish(Duration::from_secs(900)).await.is_err());
            let started = s.started();
            p.flush().await.unwrap();
            assert_eq!(
                (
                    s.started(),
                    s.reports.lock().len(),
                    s.live.lock().is_empty()
                ),
                (started, 0, true)
            );
        }

        /// The server ended the playback (it restarted, or the playback
        /// idled out) before the app finished it: the final position is
        /// saved by item, with no playback, and nothing is started.
        #[tokio::test]
        async fn finishing_an_ended_playback_saves_its_position_and_starts_nothing() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.expire();
            p.finish(Duration::from_secs(149)).await.unwrap();
            assert_eq!(
                (
                    s.asked.load(SeqCst),
                    s.saved.lock().clone(),
                    s.reports.lock().len()
                ),
                (1, vec![149], 0)
            );
            assert!(p.is_closed());
        }

        /// `close` on a playback the server ended, with a position still
        /// pending (the player kept saying where it was while the server
        /// was away): the position is saved with no playback, and nothing
        /// is started.
        #[tokio::test]
        async fn closing_an_ended_playback_saves_what_is_pending_and_starts_nothing() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.expire();
            p.0.state.lock().pending = Some(pending(300));
            p.close().await.unwrap();
            assert_eq!(
                (
                    s.asked.load(SeqCst),
                    s.saved.lock().clone(),
                    s.reports.lock().len()
                ),
                (1, vec![300], 0)
            );
            assert!(p.is_closed());
        }

        /// The same on a server that cannot save a position with no
        /// playback: a close is giving up, so the position is dropped and
        /// still nothing is started.
        #[tokio::test]
        async fn closing_an_ended_playback_on_an_older_server_starts_nothing() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            p.0.state.lock().pending = Some(pending(300));
            p.close().await.unwrap();
            assert_eq!((s.asked.load(SeqCst), s.reports.lock().len()), (1, 0));
            assert!(p.is_closed());
        }

        /// A pause's report finds the playback ended: the position is
        /// saved with no playback, and nothing is started for it. Its next
        /// use resumes it.
        #[tokio::test]
        async fn a_paused_report_on_an_ended_playback_starts_nothing() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.expire();
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(300),
            })
            .unwrap();
            until(|| !s.saved.lock().is_empty()).await;
            assert_eq!(
                (s.asked.load(SeqCst), s.saved.lock().clone()),
                (1, vec![300])
            );
            assert_eq!(p.read(0, 1).await, Ok(vec![42]));
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        /// A player's next item, its last one ended by the server: the
        /// last one's position is saved with no playback, and the server
        /// sees only the new item's own start.
        #[tokio::test]
        async fn the_next_item_after_one_the_server_ended_is_the_only_start() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let player = PlayerSession::new(s.clone());
            let first = player
                .start(item(), None, PlaybackOptions::default())
                .await
                .unwrap();
            first
                .set_state(PlayerState::Paused {
                    pos: Duration::from_secs(300),
                })
                .unwrap();
            until(|| s.reports.lock().len() == 1).await;
            s.expire();
            player
                .start(item(), None, PlaybackOptions::default())
                .await
                .unwrap();
            player.end().await;
            assert_eq!(
                (s.asked.load(SeqCst), s.saved.lock().clone()),
                (2, vec![300])
            );
            assert!(first.is_closed());
        }

        /// `close` with the server out of reach: the playback is closed at
        /// once, and a new connection does not ask after it or start it.
        /// Its stop, which could not be sent, is sent on that connection,
        /// though the app dropped the playback.
        #[tokio::test]
        async fn a_close_with_the_server_away_is_closed_and_stops_once_it_is_back() {
            let s = Arc::new(Server::default());
            let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            link.connected_anew();
            *s.link.lock() = Some(link.clone());
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(42),
            })
            .unwrap();
            until(|| s.reports.lock().len() == 1).await;
            // The player plays on while the server is away.
            p.set_state(playing(43)).unwrap();
            s.down.store(true, SeqCst);
            p.0.state.lock().pending = Some(pending(77));
            link.show(crate::ConnectionState::Reconnecting { attempt: 1 });
            assert_eq!(
                p.close().await,
                Err(SdkError::TimedOut("the server".into()))
            );
            assert!(p.is_closed());
            assert_eq!(p.read(0, 1).await, Err(SdkError::PlaybackClosed));
            drop(p);
            s.down.store(false, SeqCst);
            link.connected_anew();
            until(|| s.live.lock().is_empty()).await;
            // The position the link could not carry went first, as the
            // playback's own report on its handle.
            assert_eq!(
                (s.asked.load(SeqCst), s.reports.lock().clone()),
                (1, vec![("1".to_owned(), 42), ("1".to_owned(), 77)])
            );
        }

        /// A stop that timed out on a link that stays up is sent again on
        /// it, a little later: no new connection is waited for.
        #[tokio::test]
        async fn a_stop_that_timed_out_is_sent_again_on_the_same_connection() {
            let s = Arc::new(Server::default());
            let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            link.connected_anew();
            *s.link.lock() = Some(link.clone());
            let p = opened(&s).await;
            *s.fail_stop.lock() = Some(SdkError::TimedOut("stop".into()));
            assert!(p.close().await.is_err());
            until(|| s.live.lock().is_empty()).await;
        }

        /// The client replaced the server's link (new addresses) while a
        /// stop was owed: it is sent on the new link's connection.
        #[tokio::test]
        async fn a_stop_owed_follows_a_replaced_link() {
            let s = Arc::new(Server::default());
            let old = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            old.connected_anew();
            *s.link.lock() = Some(old.clone());
            let p = opened(&s).await;
            s.down.store(true, SeqCst);
            old.show(crate::ConnectionState::Reconnecting { attempt: 1 });
            assert!(p.close().await.is_err());
            let new = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            *s.link.lock() = Some(new.clone());
            old.close();
            drop(old);
            s.down.store(false, SeqCst);
            new.connected_anew();
            until(|| s.live.lock().is_empty()).await;
        }

        /// A stop refused for now each time is sent three times more, and
        /// no more.
        #[tokio::test(start_paused = true)]
        async fn a_stop_refused_for_now_is_sent_three_times_more() {
            let s = Arc::new(Server::default());
            let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            link.connected_anew();
            *s.link.lock() = Some(link.clone());
            let p = opened(&s).await;
            *s.refuse_stops.lock() = Some(SdkError::RateLimited {
                retry_after: Duration::from_secs(1),
            });
            assert!(p.close().await.is_err());
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
            assert_eq!(s.stops.load(SeqCst), 1 + owed::TRIES as usize);
        }

        /// A read on the link as a `finish` fails (its position not saved,
        /// left for a retry) finds the playback ended: it starts nothing,
        /// the app ending it.
        #[tokio::test]
        async fn a_read_in_flight_as_a_finish_fails_starts_nothing() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.hold_direct.store(true, SeqCst);
            let q = p.clone();
            let read = tokio::spawn(async move { q.read(0, 1).await });
            s.entered.notified().await;
            s.expire();
            *s.fail_save.lock() = Some(SdkError::TimedOut("save".into()));
            assert!(p.finish(Duration::from_secs(149)).await.is_err());
            assert!(!p.is_closed());
            s.release.notify_one();
            assert!(read.await.unwrap().is_err());
            assert_eq!(s.asked.load(SeqCst), 1);
        }

        /// A track has no watch state: a pause's report on one the server
        /// ended saves nothing and does not end it, and its play resumes
        /// it.
        #[tokio::test]
        async fn a_paused_track_the_server_ended_plays_again() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let track =
                MediaId::new(spoolframe_types::Namespace::Plex, MediaKind::Track, "7").unwrap();
            let p = ManagedPlayback::open(s.clone(), track, None, PlaybackOptions::default())
                .await
                .unwrap();
            s.expire();
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(30),
            })
            .unwrap();
            p.flush().await.unwrap();
            assert!(s.saved.lock().is_empty());
            assert_eq!(p.stopped(), None);
            p.set_state(playing(30)).unwrap();
            assert_eq!(p.read(0, 1).await, Ok(vec![42]));
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        /// A finish on a track the server ended saves nothing, starts
        /// nothing, and closes it.
        #[tokio::test]
        async fn finishing_a_track_the_server_ended_closes_it() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let track =
                MediaId::new(spoolframe_types::Namespace::Plex, MediaKind::Track, "7").unwrap();
            let p = ManagedPlayback::open(s.clone(), track, None, PlaybackOptions::default())
                .await
                .unwrap();
            s.expire();
            assert_eq!(p.finish(Duration::from_secs(30)).await, Ok(()));
            assert!(p.is_closed());
            assert_eq!((s.asked.load(SeqCst), s.saved.lock().len()), (1, 0));
        }

        /// A paused report's save refused for now is tried again, while the
        /// keep-alive stays off, and nothing starts.
        #[tokio::test(start_paused = true)]
        async fn a_paused_save_refused_for_now_is_tried_again() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            let p = opened(&s).await;
            s.expire();
            *s.fail_save.lock() = Some(SdkError::RateLimited {
                retry_after: Duration::from_secs(1),
            });
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(300),
            })
            .unwrap();
            tokio::time::sleep(Duration::from_secs(5 * 60)).await;
            assert_eq!(
                (s.asked.load(SeqCst), s.saved.lock().clone()),
                (1, vec![300])
            );
        }

        /// A server converting for a paused player ended the playback:
        /// its keep-alive saves the position once, by item, and starts
        /// nothing however long the pause; the player's play resumes it.
        #[tokio::test(start_paused = true)]
        async fn a_paused_converted_playback_the_server_ended_starts_only_on_play() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            *s.delivery.lock() = Some(Delivery::Progressive);
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(300),
            })
            .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(s.reports.lock().len(), 1);
            s.expire();
            tokio::time::sleep(Duration::from_secs(30 * 60)).await;
            assert_eq!(
                (s.asked.load(SeqCst), s.saved.lock().clone()),
                (1, vec![300])
            );
            p.set_state(playing(300)).unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        /// The same on a server that cannot save a position with no
        /// playback: nothing is started while paused either.
        #[tokio::test(start_paused = true)]
        async fn a_paused_playback_the_server_ended_on_an_older_server_starts_only_on_play() {
            let s = Arc::new(Server::default());
            *s.delivery.lock() = Some(Delivery::Progressive);
            let p = opened(&s).await;
            p.set_state(PlayerState::Paused {
                pos: Duration::from_secs(300),
            })
            .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            s.expire();
            tokio::time::sleep(Duration::from_secs(30 * 60)).await;
            assert_eq!(s.asked.load(SeqCst), 1);
            p.set_state(playing(300)).unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(s.asked.load(SeqCst), 2);
        }

        /// A position refused for good (the item is no longer the user's
        /// to see): the playback is over, and `finish` closes it.
        #[tokio::test]
        async fn a_position_refused_for_good_ends_the_playback() {
            let s = Arc::new(Server::default());
            s.saves.store(true, SeqCst);
            *s.fail_save.lock() = Some(SdkError::NotFound("the item".into()));
            let p = opened(&s).await;
            s.expire();
            assert_eq!(
                p.finish(Duration::from_secs(149)).await,
                Err(SdkError::NotFound("the item".into()))
            );
            assert!(p.is_closed());
            assert_eq!(s.asked.load(SeqCst), 1);
        }

        /// A stop refused for now (rate-limited) is sent again later; the
        /// playback is closed meanwhile.
        #[tokio::test]
        async fn a_stop_refused_for_now_is_sent_again() {
            let s = Arc::new(Server::default());
            let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            link.connected_anew();
            *s.link.lock() = Some(link.clone());
            let p = opened(&s).await;
            let limited = SdkError::RateLimited {
                retry_after: Duration::from_millis(50),
            };
            *s.fail_stop.lock() = Some(limited.clone());
            assert_eq!(p.close().await, Err(limited));
            assert!(p.is_closed());
            drop(p);
            until(|| s.live.lock().is_empty()).await;
        }

        /// A stop owed to a server out of reach does not keep the backend
        /// (a session's client) open: once the app drops it, and its link
        /// goes with the client, the task ends.
        #[tokio::test(start_paused = true)]
        async fn a_stop_owed_does_not_keep_the_client_open() {
            let tasks = || {
                tokio::runtime::Handle::current()
                    .metrics()
                    .num_alive_tasks()
            };
            let before = tasks();
            let s = Arc::new(Server::default());
            *s.this.lock() = Some(Arc::downgrade(&s));
            let link = crate::link::Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public());
            link.connected_anew();
            *s.link.lock() = Some(link.clone());
            let p = opened(&s).await;
            s.down.store(true, SeqCst);
            assert!(p.close().await.is_err());
            drop(p);
            let held = Arc::downgrade(&s);
            s.link.lock().take();
            drop(s);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(held.upgrade().is_none(), "the owed stop holds the backend");
            drop(link);
            // Past the playback's own tasks' next ticks, which see it gone.
            tokio::time::sleep(Duration::from_secs(20)).await;
            assert_eq!(tasks(), before);
        }

        /// On a server without `spoolframe:save-position` (older), a
        /// finish still saves the final position: on the playback resumed
        /// for it, then stopped.
        #[tokio::test]
        async fn finishing_an_expired_playback_still_saves_the_final_position() {
            let s = Arc::new(Server::default());
            let p = opened(&s).await;
            s.expire();
            p.finish(Duration::from_secs(900)).await.unwrap();
            assert_eq!(*s.reports.lock(), vec![("2".to_owned(), 900)]);
            assert!(s.live.lock().is_empty());
        }
    }
}
