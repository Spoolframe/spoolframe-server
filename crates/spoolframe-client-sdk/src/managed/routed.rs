//! A paired server's item played through the SDK
//! ([`Session::open_any_playback`]).
//!
//! The playback carries its route: reads, seeks, changes and the stop go
//! to the session that plays it (the paired server's, direct; the
//! user's own, proxied), and its progress to the user's own server, by
//! the `fed:` id, however it plays ([`Session::update_watch_progress`]).
//! A playback started again (a resume, a restart, other audio) picks its
//! route anew, and its progress still goes home.
//!
//! A direct playback's stop reaches only the paired server, which keeps
//! nothing for a caller from elsewhere, while the user's own server keeps
//! a report the throttle held unwritten until a stop it never sees: where
//! the player was is saved at home with no playback at the app's end of
//! the playback, once the stop has gone (FD-107). The save says how long
//! ago the player got there ([`super::Place`]): it can come late, after
//! the item played again on this device or another, and the user's own
//! server writes it only over older state. On a home that saves by item
//! no last report goes before it ([`PlaybackBackend::end_saves`]): a
//! report by item is written whatever was watched since.

use super::{ManagedPlayback, PlaybackBackend, PlaybackShare};
use crate::{
    Chunk, ChunkStream, Playback, PlaybackChange, PlaybackOptions, PlaybackQuality, RemoteMode,
    RemotePlayback, SdkError, Session, Subtitle,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use spoolframe_protocol::{ManifestKind, PlaybackHandle, Selection};
use spoolframe_types::{MediaId, MediaKind, Namespace};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

#[cfg(test)]
#[path = "routed_tests.rs"]
mod tests;

/// The backend of a paired server's item: the user's own session, and
/// the routes its playback took last.
struct Routed {
    home: Session,
    /// The item's `fed:` id, which its progress is reported by.
    item: MediaId,
    /// The route of each handle that may still be in use, newest last: the
    /// latest start's, and the one before, which a replacement refused
    /// (a resume that plays differently) leaves playing. Each handle is
    /// read, controlled and ended through its own route. A handle's route
    /// goes, relays and all, when the handle is stopped, unless it is the
    /// only one; at most [`ROUTES`] are kept.
    routes: Mutex<VecDeque<RemotePlayback>>,
    /// The last position the user's own server took as a report: what a
    /// home without `SavePosition` has already.
    reported: Mutex<Option<Duration>>,
}

/// How many routes a playback keeps: its handle's, and the one before.
const ROUTES: usize = 2;

impl Routed {
    /// Whether the playback plays from the paired server now.
    fn direct(&self) -> bool {
        self.route().is_some_and(|mode| mode == RemoteMode::Direct)
    }
    /// Whether `handle` played from the paired server: by its own route,
    /// not the latest start's.
    fn direct_on(&self, handle: &PlaybackHandle) -> bool {
        self.routes
            .lock()
            .iter()
            .find(|r| r.playback.handle == *handle)
            .is_some_and(|r| r.mode == RemoteMode::Direct)
    }
    /// `handle`'s stop was answered `stopped`: its route goes, unless it
    /// is the only one, or the stop is sent again later
    /// ([`super::owed`]), which reaches the handle through this same
    /// route: without it the stop would go to another route's server, and
    /// leave the playback running on its own.
    fn stopped(&self, handle: &PlaybackHandle, stopped: &Result<(), SdkError>) {
        if stopped.as_ref().is_err_and(super::owed::owed_after) {
            return;
        }
        let mut routes = self.routes.lock();
        if routes.len() > 1 {
            routes.retain(|r| r.playback.handle != *handle);
        }
    }
    /// Whether the user's own server saves a position by item
    /// (`spoolframe:save-position`).
    fn home_saves(&self) -> bool {
        self.home.feature::<crate::gate::SavePosition>().is_ok()
    }
    /// `position`, reported home by the `fed:` id; kept once taken.
    async fn report(&self, position: Duration) -> Result<(), SdkError> {
        self.home
            .update_watch_progress(&self.item, position)
            .await?;
        *self.reported.lock() = Some(position);
        Ok(())
    }
    /// Whether the item has watch state: a movie or an episode.
    fn tracked(&self) -> bool {
        matches!(self.item.kind(), MediaKind::Movie | MediaKind::Episode)
    }
    /// Save `place` at home at the end of a direct playback, with its age
    /// (the user's own server writes it only over older state): `true`
    /// once sent as a save by item. A home without `SavePosition` is sent it as a
    /// report instead, unless the last report took it already (a player
    /// that said where it was moved on since): throttled there, but not
    /// lost.
    async fn save_at_end(&self, place: super::Place) -> bool {
        let position = place.position();
        match PlaybackBackend::save_position(&self.home, &self.item, place).await {
            Ok(()) => true,
            Err(SdkError::FeatureOff { .. }) => {
                if *self.reported.lock() != Some(position)
                    && let Err(error) = self.report(position).await
                {
                    tracing::info!(%error, "a direct playback's end position was not reported home");
                }
                false
            }
            Err(error) => {
                tracing::info!(%error, "a direct playback's end position was not saved home");
                false
            }
        }
    }
    /// The session `handle` is read and controlled through: its own
    /// route's, else the latest start's.
    fn on(&self, handle: &PlaybackHandle) -> Session {
        let routes = self.routes.lock();
        routes
            .iter()
            .find(|r| r.playback.handle == *handle)
            .or_else(|| routes.back())
            .map_or_else(|| self.home.clone(), |r| r.session.clone())
    }
    /// The session the latest start plays through.
    fn latest(&self) -> Session {
        self.routes
            .lock()
            .back()
            .map_or_else(|| self.home.clone(), |r| r.session.clone())
    }
}

#[async_trait]
impl PlaybackBackend for Routed {
    async fn start(
        &self,
        item: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<Playback, SdkError> {
        let remote = self
            .home
            .start_remote_playback(item, selection, options)
            .await?;
        let playback = remote.playback.clone();
        // Older routes' relays go with them.
        let mut routes = self.routes.lock();
        routes.push_back(remote);
        while routes.len() > ROUTES {
            routes.pop_front();
        }
        Ok(playback)
    }
    async fn read(&self, h: &PlaybackHandle, o: u64, n: u64) -> Result<Vec<u8>, SdkError> {
        PlaybackBackend::read(&self.on(h), h, o, n).await
    }
    async fn read_chunk(
        &self,
        h: &PlaybackHandle,
        e: u32,
        o: u64,
        n: u64,
    ) -> Result<Chunk, SdkError> {
        PlaybackBackend::read_chunk(&self.on(h), h, e, o, n).await
    }
    async fn seek(&self, h: &PlaybackHandle, p: Duration) -> Result<u32, SdkError> {
        PlaybackBackend::seek(&self.on(h), h, p).await
    }
    async fn subtitle(
        &self,
        h: &PlaybackHandle,
        s: Option<u32>,
        replan: &super::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        PlaybackBackend::subtitle(&self.on(h), h, s, replan).await
    }
    /// Home, by the `fed:` id: the paired server keeps nothing of it.
    async fn progress(&self, _: &PlaybackHandle, position: Duration) -> Result<(), SdkError> {
        self.report(position).await
    }
    async fn stop(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
        let stopped = PlaybackBackend::stop(&self.on(h), h).await;
        self.stopped(h, &stopped);
        stopped
    }
    /// A direct playback of a film or an episode, on a home that saves by
    /// item: its end saves the last place there, with its age, and no
    /// last report goes first. A track's last report is its play's, a
    /// proxied playback's stop writes its place at home, and a home
    /// without the feature takes a report.
    fn end_saves(&self, h: &PlaybackHandle) -> bool {
        self.direct_on(h) && self.tracked() && self.home_saves()
    }
    /// The stop, to the session that plays it. A direct playback's end
    /// then saves `last` home ([`crate::On::save_position`] is not
    /// throttled), whatever the paired server answered: the user's own
    /// server sees no stop to write the report it may hold. A proxied
    /// playback's stop does that at home already, and a track has no watch
    /// state to save.
    ///
    /// The save says how long ago the player was there, counted from when
    /// it got there to when the save is sent, the stop's wait included: a
    /// late one (the app dropped the playback, and the stop stalled) is
    /// not written over what the person watched since, on this device or
    /// another.
    ///
    /// Best effort, and once: a save that fails is logged, and the stop's
    /// answer is the end's. Nothing sends it again later.
    async fn end(&self, h: &PlaybackHandle, last: Option<super::Place>) -> super::Ended {
        let direct = self.direct_on(h);
        let stopped = PlaybackBackend::stop(&self.on(h), h).await;
        self.stopped(h, &stopped);
        let saved = match last.filter(|_| direct && self.tracked()) {
            Some(place) => self.save_at_end(place).await,
            None => false,
        };
        super::Ended { stopped, saved }
    }
    /// Home, by the `fed:` id. A direct playback the server ended saves it
    /// as its end does, with `SavePosition` (not throttled): the user's
    /// own server would otherwise hold it unwritten, with no stop to come
    /// that it sees. A proxied one, and a home without the feature, report
    /// it as progress: the user's own server keeps a paired server's
    /// item's progress with no playback anyway.
    async fn save_position(&self, _: &MediaId, place: super::Place) -> Result<(), SdkError> {
        if self.direct() && self.tracked() {
            match PlaybackBackend::save_position(&self.home, &self.item, place).await {
                Err(SdkError::FeatureOff { .. }) => {}
                answer => return answer,
            }
        }
        self.report(place.position()).await
    }
    async fn change_quality(
        &self,
        h: &PlaybackHandle,
        q: PlaybackQuality,
        replan: &super::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        PlaybackBackend::change_quality(&self.on(h), h, q, replan).await
    }
    async fn audio(
        &self,
        h: &PlaybackHandle,
        a: u32,
        replan: &super::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        PlaybackBackend::audio(&self.on(h), h, a, replan).await
    }
    async fn limit(
        &self,
        h: &PlaybackHandle,
        l: u64,
        replan: &super::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        PlaybackBackend::limit(&self.on(h), h, l, replan).await
    }
    async fn http_playback_url(&self, h: &PlaybackHandle) -> Result<crate::HttpPlayback, SdkError> {
        PlaybackBackend::http_playback_url(&self.on(h), h).await
    }
    async fn manifest(
        &self,
        h: &PlaybackHandle,
        k: ManifestKind,
        v: u32,
    ) -> Result<String, SdkError> {
        PlaybackBackend::manifest(&self.on(h), h, k, v).await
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
        PlaybackBackend::read_segment(&self.on(h), h, e, v, n, o, l).await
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
        PlaybackBackend::open_segment(&self.on(h), h, e, v, n, o, l).await
    }
    async fn open_read(&self, h: &PlaybackHandle, o: u64, l: u64) -> Result<ChunkStream, SdkError> {
        PlaybackBackend::open_read(&self.on(h), h, o, l).await
    }
    async fn open_chunk(
        &self,
        h: &PlaybackHandle,
        e: u32,
        o: u64,
        l: u64,
    ) -> Result<ChunkStream, SdkError> {
        PlaybackBackend::open_chunk(&self.on(h), h, e, o, l).await
    }
    async fn subtitle_segment(&self, h: &PlaybackHandle, n: u32) -> Result<Subtitle, SdkError> {
        PlaybackBackend::subtitle_segment(&self.on(h), h, n).await
    }
    async fn read_subtitle(&self, h: &PlaybackHandle) -> Result<Subtitle, SdkError> {
        PlaybackBackend::read_subtitle(&self.on(h), h).await
    }
    /// Kept home: the pick is the user's.
    async fn set_track_override(&self, item: &MediaId, s: Selection) -> Result<(), SdkError> {
        PlaybackBackend::set_track_override(&self.home, item, s).await
    }
    fn link_meter(&self) -> Option<Arc<crate::LinkMeter>> {
        PlaybackBackend::link_meter(&self.latest())
    }
    fn shares(&self) -> Option<broadcast::Receiver<PlaybackShare>> {
        PlaybackBackend::shares(&self.home)
    }
    fn route(&self) -> Option<RemoteMode> {
        self.routes.lock().back().map(|r| r.mode)
    }
    /// Home: the next item picks a route of its own.
    fn next_session(&self) -> Option<Session> {
        Some(self.home.clone())
    }
    /// None followed: the playback picks its server once, at start, and a
    /// paired server's events name its own item, not the `fed:` id.
    fn subtitle_timings(
        &self,
    ) -> Option<(
        spoolframe_protocol::EndpointKey,
        broadcast::Receiver<crate::SubtitleTimingEvent>,
    )> {
        None
    }
}

impl ManagedPlayback {
    /// How a paired server's item plays now: from that server (direct)
    /// or through the user's own (proxied); `None` for the user's own
    /// server's item.
    pub fn route(&self) -> Option<RemoteMode> {
        self.0.backend.route()
    }

    /// Whether a paired server's item plays through the user's own
    /// server. An HTTP URL for it is the user's server's.
    pub fn proxied(&self) -> bool {
        self.route() == Some(RemoteMode::Proxied)
    }
}

impl Session {
    /// Play any item: a paired server's (`fed:`), with federation on,
    /// from that server or through this one
    /// ([`Session::start_remote_playback`]), its route carried by the
    /// playback ([`ManagedPlayback::route`]); anything else as
    /// [`Session::open_playback`].
    pub async fn open_any_playback(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<ManagedPlayback, SdkError> {
        if id.namespace() != Namespace::Federated || !self.experimental().federation {
            return self.open_playback(id, selection, options).await;
        }
        let routed = Arc::new(Routed {
            home: self.clone(),
            item: id.clone(),
            routes: Mutex::new(VecDeque::new()),
            reported: Mutex::new(None),
        });
        ManagedPlayback::open(routed, id.clone(), selection, options).await
    }
}
