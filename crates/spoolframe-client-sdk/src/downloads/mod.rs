//! Downloads for offline viewing: films and episodes kept on this device
//! to play with no server.
//!
//! [`Downloads::start`] asks the server to prepare the file
//! (`PrepareDownload`) and keeps the item's details, markers, tracks and
//! artwork beside it. A manager task the [`Client`] owns then follows the
//! server's preparation (`DownloadChanged` events, and `DownloadStatus`
//! every few seconds), and once the file is ready reads it in 8 MiB
//! pieces into `media.part`, from where it stopped, hashing each piece
//! as it is written. The whole file's SHA-256 is checked against the
//! server's at its last byte, before it becomes `media.mp4` or
//! `media.mkv`; then the server is told it is finished
//! (`CancelDownload`). One download moves at a time, the oldest first.
//! Once done, the file is read back from the disk and checked again, in
//! the background, one at a time, while nothing is being transferred:
//! one found damaged is downloaded again ([`DownloadEvent::Damaged`]).
//!
//! The manager runs while the client is open, and stops at
//! [`Client::close`]: a transfer cut off, by that or by a crash, goes on
//! from the last saved byte the next time. [`Downloads::run_until_done`]
//! is for a background task's time (iOS): it returns once nothing is left
//! to move.
//!
//! Everything about a download is on disk
//! ([`crate::ClientOptions::downloads_dir`]), so [`Downloads::list`] needs
//! no server. On iOS the app gives a directory in Application Support and
//! marks it excluded from backup; on Linux,
//! `$XDG_DATA_HOME/spoolframe/downloads`.
//!
//! Watching offline: [`Downloads::record_position`] and
//! [`Downloads::set_watched`] keep where the user got to, and
//! [`Downloads::sync_watch`] sends it (`SyncOfflineWatch`); the manager
//! sends it by itself when a session of that user on that server is made
//! or found, and when it starts. The server decides what counts as
//! watched; what is kept here is for showing.
//!
//! Music rides the same entries and manager: see the `music` module for downloads of albums, artists,
//! playlists and Liked, and `listening` for tracks kept as they play.
//! On a mobile network ([`Downloads::set_network`]) nothing moves unless
//! [`DownloadSettings::allow_cellular`].
//!
//! A file is the device's: two profiles that download the same item share
//! it, each holding it. [`Downloads::set_profile`] says whose downloads
//! the views show, and locks a profile whose PIN is asked for here until
//! [`Downloads::unlock_offline`].

pub(crate) mod addons;
mod background;
mod batch;
mod library;
mod listening;
mod local_db;
mod lock;
mod manager;
#[cfg(test)]
pub(crate) use manager::READ;
mod music;
mod offline_search;
pub mod playlist_cache;
mod reread;
mod space;
mod store;
mod view;
mod writer;

pub use addons::{AddonFormat, AddonKind, AddonState, DownloadAddon};
pub use background::{
    REFRESH_EVERY, RefreshMissed, RefreshReport, RunProgress, RunTally, UNITS_PER_DOWNLOAD,
};
pub use batch::{BatchStart, ChildPlan, FailedChild, SkipReason, SkippedChild};
pub use library::{DownloadLibrary, DownloadedShow, DownloadsHere, ProfileHere};
pub(crate) use listening::{Keeper, SegmentFeed, SegmentRead};
pub(crate) use lock::Locks;
pub use music::{
    AlbumTrack, CacheSpace, DEFAULT_CACHE_MAX_BYTES, DownloadSettings, MusicDownload, MusicPhase,
    MusicQuality, MusicSynced, MusicTarget, NetworkKind, OfflineAlbum, OfflineArtist, OfflineMark,
    OfflineMusic, OfflinePlaylist, OfflinePlaylistEntry, OfflineTrack, SyncedPlay, TrackOnDevice,
};
pub use view::{Applied, DownloadAction, DownloadList, DownloadTrack, DownloadTrackSource};

use parking_lot::Mutex;
use spoolframe_protocol::UserId;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use spoolframe_protocol::downloads::{
    DownloadFailure, DownloadFile, DownloadOptionsInfo, DownloadSource, DownloadState,
    DownloadTracks, OfflineWatch, OfflineWatchOutcome,
};
use spoolframe_protocol::{Reply, Request};
use spoolframe_types::{ArtworkKind, Item, Marker, MediaId, MediaTracks, serde_time};
use tokio::sync::{Notify, broadcast, watch};

use crate::client::{Client, Inner};
use crate::portable::unix_now as now;
use crate::session::SessionParts;
use crate::{SdkError, Session};
use store::{EntryKind, Hold, Manifest, Store};

/// Where a download is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadPhase {
    /// The server is making the file: `server` is where it says it is
    /// (waiting, converting, writing).
    Preparing { server: DownloadState },
    /// The file is coming to this device: [`LocalDownload::received`] of
    /// [`LocalDownload::size`] bytes.
    Transferring,
    /// Stopped by the user ([`Downloads::pause`]) until
    /// [`Downloads::resume`].
    Paused,
    /// On this device, whole and checked: play
    /// [`LocalDownload::file_path`].
    Done,
    /// It could not be made or kept, for `reason`, said to the user as it
    /// is. [`Downloads::retry`] tries again.
    Failed {
        reason: String,
        /// Why, for choosing what to show: the server's cause, or this
        /// device's (`no_space` with the bytes to free, `network`). A
        /// download that failed before it was kept is `other`.
        #[serde(default)]
        cause: DownloadFailure,
    },
}

impl DownloadPhase {
    /// The manager moves it on.
    pub(super) fn is_active(&self) -> bool {
        matches!(self, Self::Preparing { .. } | Self::Transferring)
    }
}

/// Where the user got to in a download while watching it here. Sent to
/// the server by [`Downloads::sync_watch`] while `pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct LocalWatch {
    /// Where it stopped; `None` when only `watched` was set, which
    /// starts it over. Kept as `position_ms`.
    #[serde(
        default,
        rename = "position_ms",
        with = "spoolframe_types::serde_time::millis::option"
    )]
    pub position: Option<Duration>,
    /// What the user marked it on this device, or the server's watched as
    /// of the download or the last sync. A position recorded later keeps
    /// it, and one inside the credits or the last 30 s marks it watched
    /// ([`Downloads::record_position`]).
    pub watched: Option<bool>,
    /// When, by this device's clock (kept as Unix seconds).
    #[serde(with = "spoolframe_types::serde_time::unix_seconds")]
    pub at: SystemTime,
    /// Not sent to the server yet.
    pub pending: bool,
}

/// Nothing done here, at the epoch: older than any change.
impl Default for LocalWatch {
    fn default() -> Self {
        Self {
            position: None,
            watched: None,
            at: std::time::UNIX_EPOCH,
            pending: false,
        }
    }
}

impl LocalWatch {
    /// The server's state of `item`, as of now.
    fn of(item: &Item) -> Self {
        let playback = match item {
            Item::Movie(m) => Some(&m.playback),
            Item::Episode(e) => Some(&e.playback),
            _ => None,
        };
        Self {
            position: playback
                .and_then(|p| p.position)
                .map(serde_time::millis::whole),
            watched: playback.map(|p| p.watched),
            at: serde_time::unix_seconds::now(),
            pending: false,
        }
    }

    /// `change` made here now, merged with what was there: a position
    /// keeps what was marked (and marks it watched at `item`'s end), and
    /// unwatched starts it over. Pending until the server hears it.
    fn record(&mut self, change: WatchChange, item: &Item, markers: &[Marker]) {
        match change {
            WatchChange::Position(position) => {
                let position = serde_time::millis::whole(position);
                self.position = Some(position);
                if at_end(item, markers, position) {
                    self.watched = Some(true);
                }
            }
            WatchChange::Watched(true) => self.watched = Some(true),
            WatchChange::Watched(false) => {
                self.watched = Some(false);
                self.position = None;
            }
        }
        // Kept and sent as whole seconds, each change a second later than
        // the one before at least: the server keeps a change only when it
        // is newer than what it has, so a second change in the same second
        // as the first (a position, then marked unwatched, the first sent
        // meanwhile) would be refused as older than itself.
        let after = serde_time::unix_seconds::from_wire(
            serde_time::unix_seconds::to_wire(self.at).saturating_add(1),
        );
        self.at = serde_time::unix_seconds::now().max(after);
        self.pending = true;
    }

    /// The entry `SyncOfflineWatch` sends for `item`; `None` with nothing
    /// to send.
    pub(crate) fn entry(&self, item: &Item) -> Option<OfflineWatch> {
        (self.position.is_some() || self.watched.is_some()).then(|| OfflineWatch {
            id: item.id().clone(),
            position_ms: self.position.map(serde_time::millis::to_wire),
            watched: self.watched,
            at: serde_time::unix_seconds::to_wire(self.at),
        })
    }
}

/// What the user did to a download's watch here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchChange {
    /// Got this far.
    Position(Duration),
    /// Marked it watched, or not.
    Watched(bool),
}

/// How near its end a position counts as watched when the item has no
/// credits marker; with one, anywhere in the credits does.
pub const WATCHED_NEAR_END: Duration = Duration::from_secs(30);

/// Whether `position` is at `item`'s end: inside its credits, or in
/// its last [`WATCHED_NEAR_END`].
fn at_end(item: &Item, markers: &[Marker], position: Duration) -> bool {
    let in_credits = markers.iter().any(|marker| {
        marker.kind == spoolframe_types::MarkerKind::Credits && position >= marker.start
    });
    let duration = match item {
        Item::Movie(m) => m.duration,
        Item::Episode(e) => e.duration,
        _ => None,
    };
    let near_end = duration.is_some_and(|length| position + WATCHED_NEAR_END >= length);
    in_credits || near_end
}

/// A picture kept with a download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct LocalArtwork {
    /// What it is of: the download's item, or an episode's show or
    /// season.
    pub item: MediaId,
    pub kind: ArtworkKind,
    pub path: PathBuf,
}

/// A download on this device, as [`Downloads::list`] gives it: all an app
/// needs to show and play it with no server. Serde, so an app can keep
/// or pass it on as it is (snake_case fields, paths as strings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct LocalDownload {
    /// Its key here: what the other calls take.
    pub key: String,
    /// The server's key.
    pub server: spoolframe_protocol::EndpointKey,
    /// The user whose session fetches it. A file is shared by the
    /// profiles that downloaded it: [`Downloads::set_profile`] shows each
    /// only theirs.
    pub user_id: UserId,
    pub username: String,
    /// The film or episode, as the server had it when it was downloaded.
    pub item: Item,
    /// An episode's show and season.
    pub show: Option<Item>,
    pub season: Option<Item>,
    /// Its intro and credits.
    pub markers: Vec<Marker>,
    pub artwork: Vec<LocalArtwork>,
    /// The item's tracks: the file's are [`DownloadFile::tracks`], by
    /// their places in these.
    pub tracks: MediaTracks,
    pub source: DownloadSource,
    /// The tracks asked for.
    pub chosen: DownloadTracks,
    /// What the file is, once the server said.
    pub file: Option<DownloadFile>,
    pub phase: DownloadPhase,
    /// How many bytes of the file are here.
    pub received: u64,
    /// The file's size, once the server has it ready.
    pub size: Option<u64>,
    /// About how large the file will be, as the server said when it was
    /// prepared or asked about: to show before `size` is known ("Waiting for Wi-Fi ·
    /// 2.8 GB"). `None` from a server that does not say, or cannot tell.
    pub expected_size: Option<u64>,
    /// The file, once [`DownloadPhase::Done`].
    pub file_path: Option<PathBuf>,
    /// `file_path` as a `file://` URL, for GStreamer's `uri` and
    /// AVPlayer.
    pub file_url: Option<String>,
    pub watch: LocalWatch,
    /// Why it is not moving, while the manager waits to try again (the
    /// server cannot be reached, the user must sign in again).
    pub note: Option<String>,
    /// When it was started, by this device's clock.
    #[serde(with = "spoolframe_types::serde_time::unix_seconds")]
    pub created_at: SystemTime,
    /// Subtitles and audio tracks added to it since
    /// ([`Downloads::add_tracks`]), each with its file once here.
    #[serde(default)]
    pub addons: Vec<DownloadAddon>,
}

/// A download changed: what [`Client::download_events`] gives.
// Owned values, no boxes: what a UniFFI layer passes on as it is. An
// event is sent at most once per piece read.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum DownloadEvent {
    /// Its phase, progress, watch or note: show it again.
    Changed(LocalDownload),
    /// It was cancelled or deleted.
    Removed { key: String },
    /// A music download's tracks moved on: show it again. Sent with each
    /// change of a track it holds.
    MusicChanged(MusicDownload),
    /// What `user` watched, played or liked here with no server reached
    /// `server`: these items. Show their state from the server again.
    WatchSynced {
        server: spoolframe_protocol::EndpointKey,
        user: UserId,
        items: Vec<MediaId>,
    },
    /// Download `key`'s file was found damaged on this device after it
    /// was done: read back from the disk, it was not the server's file.
    /// The file is gone and the download is being downloaded again; the
    /// [`DownloadEvent::Changed`] before this shows it so. Say so to the
    /// user, if anything: it needs nothing of them.
    Damaged { key: String },
}

/// The room downloads have ([`Downloads::space`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DownloadSpace {
    /// Free bytes where the downloads are: the app's own figure
    /// ([`Downloads::set_free_space`]) if it gave one, else the file
    /// system's.
    pub available: u64,
    /// Bytes the downloads take.
    pub used: u64,
}

/// Stops a [`Downloads::run_until_cancelled`]. Cheap to clone; once
/// cancelled, cancelled for good: a new run takes a new one.
#[derive(Debug, Clone)]
pub struct RunCancel(Arc<watch::Sender<bool>>);

impl RunCancel {
    pub fn new() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }

    /// Stop the run: it returns [`RunEnd::Cancelled`] at once, or as soon
    /// as it starts.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
}

impl Default for RunCancel {
    fn default() -> Self {
        Self::new()
    }
}

/// How a [`Downloads::run_until_cancelled`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum RunEnd {
    /// Nothing is preparing or transferring.
    Done,
    /// Its [`RunCancel`] stopped it.
    Cancelled,
    /// Downloads are under way, and every one waits for a network
    /// downloads may use ([`Downloads::set_network`]): a run would wait
    /// for nothing until the network changes.
    Held,
}

/// What became of one item's offline watch ([`Downloads::sync_watch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct SyncedWatch {
    pub item: MediaId,
    /// `Older`: the server has something newer, which is now the
    /// download's [`LocalWatch`].
    pub outcome: OfflineWatchOutcome,
}

/// This device's downloads ([`Client::downloads`]). Cheap to clone.
#[derive(Clone)]
pub struct Downloads {
    client: Client,
}

impl std::fmt::Debug for Downloads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Downloads").finish_non_exhaustive()
    }
}

impl Client {
    /// This device's downloads, in
    /// [`crate::ClientOptions::downloads_dir`]. Without one, every call
    /// but [`Downloads::list`] (empty) is [`SdkError::Downloads`].
    pub fn downloads(&self) -> Downloads {
        Downloads {
            client: self.clone(),
        }
    }

    /// Each change of a download: its phase, its progress (after each
    /// piece read), its watch, or its removal. Each is filtered for the
    /// active profile when it is sent; one still waiting here when the
    /// app switches profile is given as it is. For the shown profile's
    /// only, use [`Client::shown_download_events`].
    pub fn download_events(&self) -> broadcast::Receiver<DownloadEvent> {
        self.inner.downloads.events.subscribe()
    }

    /// [`Client::download_events`], each checked again as it is given:
    /// one made for a profile before the app chose another (or cleared
    /// it), or while the profile shown now is locked here, is dropped.
    /// What a UI that shows one profile at a time reads.
    pub fn shown_download_events(&self) -> ShownDownloadEvents {
        ShownDownloadEvents {
            events: self.inner.downloads.shown_events.subscribe(),
            locks: self.inner.downloads.locks.clone(),
        }
    }
}

/// [`Client::shown_download_events`]: the download events the profile
/// shown may see now.
pub struct ShownDownloadEvents {
    events: broadcast::Receiver<(u64, DownloadEvent)>,
    /// The locks alone, not the downloads that send: once the client is
    /// gone and the queue read, `recv` ends (`Closed`).
    locks: Arc<lock::Locks>,
}

impl std::fmt::Debug for ShownDownloadEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShownDownloadEvents")
            .finish_non_exhaustive()
    }
}

impl ShownDownloadEvents {
    /// The next event the profile shown may see; as
    /// [`broadcast::Receiver::recv`] otherwise (`Lagged`, `Closed`).
    pub async fn recv(&mut self) -> Result<DownloadEvent, broadcast::error::RecvError> {
        loop {
            let (generation, event) = self.events.recv().await?;
            if still_shown(&self.locks, generation, &event) {
                return Ok(event);
            }
        }
    }
}

impl Session {
    /// What this device may download of `id`, a film or an episode: its
    /// tracks, the choice to tick first, the profiles, what original
    /// quality would be, and the subtitles a download would leave out.
    pub async fn download_options(&self, id: &MediaId) -> Result<DownloadOptionsInfo, SdkError> {
        match self
            .call(Request::DownloadOptions {
                id: id.clone(),
                device: None,
            })
            .await?
        {
            Reply::DownloadOptions(info) => Ok(info),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

impl Downloads {
    fn shared(&self) -> &Arc<Shared> {
        &self.client.inner.downloads
    }

    /// Download `id` with `tracks` from `source`, as `session`'s user: it
    /// is prepared on the server now (so a refusal is this call's error),
    /// its details and artwork are kept, and the manager moves it on.
    /// Started again, the same download as before.
    pub async fn start(
        &self,
        session: &Session,
        id: &MediaId,
        source: DownloadSource,
        tracks: DownloadTracks,
    ) -> Result<LocalDownload, SdkError> {
        let shared = self.shared();
        let store = shared.store()?;
        let kind = EntryKind::of(id)
            .filter(|kind| *kind != EntryKind::Track)
            .ok_or_else(|| {
                SdkError::InvalidInput(format!(
                    "{id}: only films and episodes download here; music with start_music"
                ))
            })?;
        let tracks = tracks.normalized();
        let server = session.server();
        let user = session.user().clone();
        let key = store::key_of(&server.to_string(), kind, id, &source, &tracks);
        shared.session_made(session);
        let found = find_blocking(store, &key).await?;
        if let Some(found) = found {
            // What comes back names the file: not for a profile locked
            // here, as for every other way to read a download.
            if shared.locked_here(&server, &user.user_id) {
                return Err(SdkError::ProfileLocked);
            }
            // Held by something else so far (another profile's download),
            // it is the user's download now too, watched as they watched
            // it. Only once the server says the user may download it: the
            // file here is no reason they may. Their own again needs no
            // server, but one the server says is locked is: asked of the
            // server itself, as what the catalog cache kept may be from
            // before it locked the profile.
            let hold = Hold::download(&user.user_id);
            let mut own = found.holds.contains(&hold);
            loop {
                let watch = if own {
                    match session.item_fresh(id).await {
                        Ok(detail) => Some(detail),
                        Err(SdkError::ProfileLocked) => return Err(SdkError::ProfileLocked),
                        Err(_) => None,
                    }
                } else {
                    session.download_options(id).await?;
                    Some(session.item(id).await?)
                }
                .map(|d| LocalWatch::of(&d.item));
                let mut lost = false;
                let updated = shared
                    .update(&key, |m| {
                        // Locked here (relocked, or another profile chosen)
                        // while the server was asked: still no file, and no
                        // hold taken for it.
                        if shared.locked_here(&server, &user.user_id) {
                            return Err(SdkError::ProfileLocked);
                        }
                        // Let go of meanwhile, and kept by another holder:
                        // no longer theirs, so taken on only as another's
                        // is, once the server says they may.
                        if own && !m.holds.contains(&hold) {
                            lost = true;
                            return Err(SdkError::NotFound(format!("download {}", m.key)));
                        }
                        m.add_hold(&hold);
                        if let Some(watch) = watch {
                            m.watches.entry(user.user_id.clone()).or_insert(watch);
                        }
                        Ok(())
                    })
                    .await;
                if lost {
                    own = false;
                    continue;
                }
                return Ok(shared.view(&updated?));
            }
        }
        let detail = session.item(id).await?;
        // A paired server's item has no file on this server: its
        // tracks are what that server's options for the download say.
        let media_tracks = if id.namespace() == spoolframe_types::Namespace::Federated {
            session.download_options(id).await?.tracks
        } else {
            session.tracks(id).await?
        };
        let info = manager::prepare(session, id, &source, &tracks).await?;
        let mut m = Store::manifest(
            kind,
            key,
            server,
            user.user_id,
            user.username,
            detail.item.clone(),
            media_tracks,
            source,
            tracks,
            LocalWatch::of(&detail.item),
            now(),
        );
        m.markers = detail.markers.into();
        (m.show, m.season) = manager::parents(session, &detail.item).await;
        manager::take(&mut m, info);
        m.artwork = manager::fetch_artwork(session, store, &m, &mut HashMap::new()).await;
        let m = shared.commit_new(m, session).await?;
        Ok(shared.view(&m))
    }

    /// Stop moving download `key`, and its audio add-ons under way,
    /// until [`Downloads::resume`]. What arrived is kept. A finished
    /// download with add-ons under way pauses them alone.
    pub async fn pause(&self, key: &str) -> Result<LocalDownload, SdkError> {
        self.find_now(key).await?;
        let shared = self.shared();
        let m = shared
            .update(key, |m| {
                if !m.under_way() {
                    return Err(SdkError::InvalidInput(format!(
                        "download {key} is not under way"
                    )));
                }
                if m.phase.is_active() {
                    m.phase = DownloadPhase::Paused;
                }
                addons::set_moving(m, &AddonState::Paused);
                Ok(())
            })
            .await?;
        shared.stop(key);
        Ok(shared.view(&m))
    }

    /// Go on with paused download `key`, and its paused add-ons, from
    /// what arrived. One the server failed while it was paused (its file
    /// removed a day after its last read) is prepared anew, as on
    /// [`Downloads::retry`].
    pub async fn resume(&self, key: &str) -> Result<LocalDownload, SdkError> {
        self.find_now(key).await?;
        let shared = self.shared();
        let m = shared
            .update(key, |m| {
                let paused = |a: &addons::StoredAddon| a.addon.state == AddonState::Paused;
                if m.phase != DownloadPhase::Paused && !m.addons.iter().any(paused) {
                    return Err(SdkError::InvalidInput(format!(
                        "download {key} is not paused"
                    )));
                }
                if m.phase == DownloadPhase::Paused {
                    m.phase = DownloadPhase::Preparing {
                        server: DownloadState::Waiting,
                    };
                }
                for a in m.addons.iter_mut().filter(|a| paused(a)) {
                    a.addon.state = AddonState::Preparing {
                        server: DownloadState::Waiting,
                    };
                }
                m.note = None;
                m.asked = true;
                Ok(())
            })
            .await?;
        shared.rouse(key);
        Ok(shared.view(&m))
    }

    /// Try failed download `key` again: it is prepared again on the
    /// server, and goes on from what arrived if the file is the same. One
    /// the server failed (its file removed a day after its last read, its
    /// conversion stopped) is prepared anew; one failed on this device
    /// (cut off, no room) goes on with the same server download. One
    /// under way waiting to try again tries now.
    pub async fn retry(&self, key: &str) -> Result<LocalDownload, SdkError> {
        self.find_now(key).await?;
        let shared = self.shared();
        let m = shared
            .update(key, |m| {
                if !matches!(m.phase, DownloadPhase::Failed { .. }) && !m.phase.is_active() {
                    return Err(SdkError::InvalidInput(format!(
                        "download {key} is not failed"
                    )));
                }
                // Failed by the server: prepared anew once the server says
                // so again ([`manager::prepare_anew`]).
                m.asked = true;
                if !m.phase.is_active() {
                    m.phase = DownloadPhase::Preparing {
                        server: DownloadState::Waiting,
                    };
                }
                m.note = None;
                Ok(())
            })
            .await?;
        shared.rouse(key);
        Ok(shared.view(&m))
    }

    /// Stop download `key`, not finished, and take it off this device;
    /// the server is told, if it can be reached now. A finished one is
    /// [`Downloads::delete`]d.
    pub async fn cancel(&self, key: &str) -> Result<(), SdkError> {
        self.find_and_release(key, true).await
    }

    /// Take download `key` off this device, in any phase. One not
    /// finished is cancelled on the server, if it can be reached now. Its
    /// offline watch not sent yet is kept for the next sync. A file that
    /// something else still holds (a track in an album downloaded, or
    /// kept from listening, or another profile's download) stays, for it.
    /// It is the active profile's download that goes
    /// ([`Downloads::set_profile`]).
    pub async fn delete(&self, key: &str) -> Result<(), SdkError> {
        self.find_and_release(key, false).await
    }

    /// Let go of the active profile's hold on download `key`
    /// ([`Downloads::release`]); `cancelling`, only one not finished.
    /// Found in the same task the release runs in, awaited: a caller that
    /// stops waiting while the manifests are read (on the blocking pool)
    /// does not stop it before it begins.
    async fn find_and_release(&self, key: &str, cancelling: bool) -> Result<(), SdkError> {
        // The profile active when it was asked for, not one chosen while
        // the manifests are read.
        let active = self.shared().locks.active();
        let (downloads, key) = (self.clone(), key.to_owned());
        let releasing = tokio::spawn(async move {
            let m = downloads.find_now(&key).await?;
            if cancelling && m.phase == DownloadPhase::Done {
                return Err(SdkError::InvalidInput(format!(
                    "download {key} is finished: delete it"
                )));
            }
            let hold = Hold::download(&acting_as(active, &m));
            downloads.release(m, &hold).await
        });
        joined(releasing).await
    }

    /// [`Downloads::find`], the manifests read on the blocking pool.
    async fn find_now(&self, key: &str) -> Result<Manifest, SdkError> {
        let shared = self.shared();
        let m = find_blocking(shared.store()?, key)
            .await?
            .ok_or_else(|| SdkError::NotFound(format!("download {key}")))?;
        shared.shown(&m)?;
        Ok(m)
    }

    /// Download `key`, if the active profile may see it.
    fn find(&self, key: &str) -> Result<Manifest, SdkError> {
        let shared = self.shared();
        let m = shared
            .store()?
            .find(key)
            .ok_or_else(|| SdkError::NotFound(format!("download {key}")))?;
        shared.shown(&m)?;
        Ok(m)
    }

    /// Let go of `hold` on `m`: with nothing left holding it, it is taken
    /// off this device, and one not finished is cancelled on the server
    /// if it can be reached now.
    async fn release(&self, m: Manifest, hold: &Hold) -> Result<(), SdkError> {
        // A task of its own, awaited: a caller that stops waiting (an app
        // dropping the FFI call) does not let go of the claim or the
        // manifests' lock while the file is being removed. The release
        // finishes, in order, either way.
        let (client, shared, hold) = (self.client.clone(), self.shared().clone(), hold.clone());
        let releasing = tokio::spawn(async move {
            if shared.let_go_alone(&m.key, &hold).await? {
                return Ok(());
            }
            shared.stop(&m.key);
            release_claimed(&client, &shared, m, &hold).await
        });
        joined(releasing).await
    }

    /// Every film and episode downloaded on this device by the active
    /// profile ([`Downloads::set_profile`]; every profile's without one),
    /// oldest first, from disk alone: no server is asked. None for a
    /// locked profile, and without a downloads directory. Music is
    /// [`Downloads::music_downloads`] and [`Downloads::music_tracks`].
    pub fn list(&self) -> Vec<LocalDownload> {
        let shared = self.shared();
        match &shared.store {
            Some(store) => store
                .scan()
                .iter()
                .filter(|m| m.kind != EntryKind::Track && shared.shown(m).is_ok())
                .map(|m| shared.view(m))
                .collect(),
            None => Vec::new(),
        }
    }

    /// How many transfers are under way (preparing or transferring),
    /// every profile's and music's too, not only the shown profile's:
    /// what closing the client would stop. Each music track is one, so
    /// an album counts as its tracks; any count above 0 is reason to
    /// keep running. Ask before quitting, or to keep a background
    /// task or foreground service going. 0 without a downloads directory.
    pub fn running(&self) -> usize {
        *self.watch_running().borrow()
    }

    /// [`Downloads::running`] now and on each change: a download started,
    /// done, failed, paused, cancelled or deleted, for any profile. It
    /// ends (`changed` is an error) when the client is dropped, and at
    /// once without a downloads directory.
    pub fn watch_running(&self) -> watch::Receiver<usize> {
        match &self.shared().store {
            Some(store) => store.running(),
            None => watch::channel(0).1,
        }
    }

    /// [`Downloads::list`] of item `id` alone (or show `id`'s episodes):
    /// only their manifests are read.
    pub(crate) fn list_of(&self, id: &MediaId) -> Vec<LocalDownload> {
        let shared = self.shared();
        match &shared.store {
            Some(store) => store
                .of_item(id)
                .iter()
                .filter(|m| shared.shown(m).is_ok())
                .map(|m| shared.view(m))
                .collect(),
            None => Vec::new(),
        }
    }

    /// Download `key`, from disk.
    pub fn get(&self, key: &str) -> Result<LocalDownload, SdkError> {
        Ok(self.shared().view(&self.find(key)?))
    }

    /// Move every download on until none is preparing or transferring
    /// (each is done, failed or paused), or every one waits for a network
    /// downloads may use: for a background task's time.
    /// Ones waiting to try again try now. Cancel it (drop the future)
    /// when the time is up; nothing is lost.
    pub async fn run_until_done(&self) -> Result<(), SdkError> {
        self.run_until_cancelled(&RunCancel::new())
            .await
            .map(|_| ())
    }

    /// [`Downloads::run_until_done`], stopped early by `cancel` from any
    /// task or thread: for an app whose own cancellation never reaches
    /// this future (a UniFFI binding, whose Swift task cancellation does
    /// not drop it). Nothing is lost either way.
    pub async fn run_until_cancelled(&self, cancel: &RunCancel) -> Result<RunEnd, SdkError> {
        let shared = self.shared();
        let store = shared.store()?;
        shared.retry_at.lock().clear();
        shared.check_at.lock().clear();
        shared.wake.notify_one();
        let mut closed = shared.closed.subscribe();
        let mut cancelled = cancel.0.subscribe();
        loop {
            let mut events = shared.events.subscribe();
            if *cancelled.borrow_and_update() {
                return Ok(RunEnd::Cancelled);
            }
            if store.active().is_empty() {
                return Ok(RunEnd::Done);
            }
            if shared.network_held() {
                return Ok(RunEnd::Held);
            }
            tokio::select! {
                _ = events.recv() => {}
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = cancelled.changed() => {}
                _ = closed.wait_for(|closed| *closed) => {
                    return Err(SdkError::Downloads("the client was closed".into()));
                }
            }
        }
    }

    /// How much room there is for downloads, and how much they take.
    pub fn space(&self) -> Result<DownloadSpace, SdkError> {
        let shared = self.shared();
        let store = shared.store()?;
        Ok(DownloadSpace {
            available: shared.available(store)?,
            used: store.used(),
        })
    }

    /// Read the downloads directory again, whole, on the next read: for
    /// downloads another process wrote into it (an iOS background
    /// `URLSession` or a share extension, Android's `WorkManager`). Call
    /// it when the app returns to the foreground and when such background
    /// work completes. An item's downloads are found without it (the
    /// index reads the directory again when a download was added or
    /// removed there); the downloads under way are not.
    pub fn rescan(&self) {
        if let Some(store) = &self.shared().store {
            store.rescan();
        }
    }

    /// The free bytes to go by instead of the file system's, or `None` to
    /// go by it again: on iOS, `volumeAvailableCapacityForImportantUsage`,
    /// which counts what the system would purge. A download needs its
    /// size and 1 GiB more free before it is transferred.
    pub fn set_free_space(&self, available: Option<u64>) {
        *self.shared().free_space.lock() = available;
    }

    /// The app went to the background or came back to the foreground.
    /// Call it from the app's lifecycle notifications:
    /// - iOS, iPadOS and tvOS: the app-level
    ///   `UIApplication.didEnterBackgroundNotification` and
    ///   `willEnterForegroundNotification`. On an iPad with several
    ///   scenes, a scene's own `sceneDidEnterBackground` fires while
    ///   another scene is still on screen; use the scene hooks only in a
    ///   single-scene app.
    /// - Android: `ProcessLifecycleOwner`'s `onStop` and `onStart`.
    /// - Linux: when the main window is hidden or minimised to the tray,
    ///   if the app keeps running.
    ///
    /// While in the background, the read back of done downloads, which
    /// checks each file once on the disk, does not start another step;
    /// downloads go on as before. [`AppState::Foreground`] until it is
    /// called.
    pub fn set_app_state(&self, state: AppState) {
        self.shared().set_app_state(state);
    }

    /// Where a test holds the downloads' work mid-way. Never in an app.
    #[cfg(any(test, feature = "test-holds"))]
    #[doc(hidden)]
    pub fn holds(&self) -> &crate::test_holds::DownloadHolds {
        &self.shared().holds
    }

    /// The user got to `position` in download `key`, playing it here.
    /// What they marked stays; inside the credits (by its markers) or in
    /// the last [`WATCHED_NEAR_END`] it is marked watched. Sent to the
    /// server as soon as a session of theirs is here.
    pub async fn record_position(
        &self,
        key: &str,
        position: Duration,
    ) -> Result<LocalDownload, SdkError> {
        self.watched(key, WatchChange::Position(position)).await
    }

    /// The user marked download `key` watched or not, here: where they got
    /// to is kept, but unwatched starts it over. Sent to the server as
    /// soon as a session of theirs is here.
    pub async fn set_watched(&self, key: &str, watched: bool) -> Result<LocalDownload, SdkError> {
        self.watched(key, WatchChange::Watched(watched)).await
    }

    async fn watched(&self, key: &str, change: WatchChange) -> Result<LocalDownload, SdkError> {
        let shared = self.shared();
        let user_id = shared.acting(&self.find_now(key).await?);
        let m = shared.record_watch(key, &user_id, change).await?;
        shared.want_sync(&m.server.to_string(), &user_id);
        Ok(shared.view(&m))
    }

    /// Send what `session`'s user watched offline on its server, for every
    /// download of theirs there (and ones deleted since): what became of
    /// each item. Newest wins on the server; one it has newer (`Older`)
    /// takes the server's state here. Nothing to send asks nothing.
    pub async fn sync_watch(&self, session: &Session) -> Result<Vec<SyncedWatch>, SdkError> {
        manager::sync(self.shared(), session).await
    }

    /// The app shows `server`'s `user_id` (a [`LocalDownload::server`] and
    /// a user id): from now on the views ([`Downloads::list`],
    /// [`Downloads::music_tracks`], [`Downloads::music_downloads`], the
    /// download events) are theirs, the watch state is theirs, and
    /// [`Downloads::delete`] lets go of their download. Tracks kept from
    /// listening are every profile's.
    ///
    /// A profile whose PIN is asked for on this device
    /// ([`crate::Session::set_pin_required`], one setting per profile and
    /// device) starts locked, as online: its views are empty and its
    /// downloads [`SdkError::ProfileLocked`] until it is unlocked, online
    /// ([`crate::Session::unlock`]) or not ([`Downloads::unlock_offline`],
    /// [`Downloads::unlock_offline_by_owner`]). Choosing another profile
    /// locks it again; choosing the same one again does not.
    pub fn set_profile(&self, server: &spoolframe_protocol::EndpointKey, user_id: &UserId) {
        self.shared().locks.set_active(server, user_id);
    }

    /// No profile is shown: the views have every profile's downloads, as
    /// before [`Downloads::set_profile`].
    pub fn clear_profile(&self) {
        self.shared().locks.clear_active();
    }

    /// The active profile is locked on this device: ask for its PIN, or
    /// the owner's Face ID.
    pub fn profile_locked(&self) -> bool {
        self.shared()
            .locks
            .active()
            .is_some_and(|(server, user_id)| self.shared().locks.is_locked(&server, &user_id))
    }

    /// Unlock the active profile with its PIN, with no server: checked
    /// against the PIN that last unlocked it online on this device.
    ///
    /// - A wrong PIN is [`SdkError::InvalidCredentials`]; after 3 in a
    ///   row each next one waits ([`SdkError::RateLimited`]), and after
    ///   10 the profile stays locked offline until it is unlocked online
    ///   ([`SdkError::SignInRequired`]).
    /// - No PIN unlock online has left a hash here to check against:
    ///   [`SdkError::NoOfflinePin`].
    /// - No active profile: [`SdkError::InvalidInput`]. One not locked
    ///   stays open.
    ///
    /// The server still has the profile locked until
    /// [`crate::Session::unlock`]: the app may send the same PIN once it
    /// is reached.
    pub async fn unlock_offline(&self, pin: &str) -> Result<(), SdkError> {
        self.shared().locks.unlock_offline(pin).await
    }

    /// Unlock the active profile with no server because the device's
    /// owner proved it is them: on Apple, LocalAuthentication
    /// (`deviceOwnerAuthentication`: Face ID, Touch ID or the passcode)
    /// passed. The SDK takes the app's word. Refused like
    /// [`Downloads::unlock_offline`] after 10 wrong PINs.
    pub fn unlock_offline_by_owner(&self) -> Result<(), SdkError> {
        self.shared().locks.unlock_by_owner()
    }
}

/// [`Downloads::release`] once the manager was told to let go of `m`:
/// under its claim, the server told and the hold let go of.
async fn release_claimed(
    client: &Client,
    shared: &Shared,
    m: Manifest,
    hold: &Hold,
) -> Result<(), SdkError> {
    let key = m.key.clone();
    let claim = shared.claim(&key);
    let _claimed = claim.lock().await;
    let released = let_go_claimed(client, shared, m, hold).await;
    // Every way out lets go of the stop asked for, a failure too: the
    // download is still here, for the manager to move again.
    shared.forget_timers(&key);
    let (removed, m) = match released {
        Ok(released) => released,
        Err(e) => {
            shared.wake.notify_one();
            return Err(e);
        }
    };
    if removed {
        shared.send_now(DownloadEvent::Removed { key });
    } else {
        shared.emit(&m).await;
        // Handed to another user ([`Store::release`]): the manager
        // prepares it again as them.
        shared.wake.notify_one();
    }
    Ok(())
}

/// [`release_claimed`] under the claim: the server told, and the hold
/// let go of on disk. Whether it was taken off the disk, and what it is
/// now.
async fn let_go_claimed(
    client: &Client,
    shared: &Shared,
    m: Manifest,
    hold: &Hold,
) -> Result<(bool, Manifest), SdkError> {
    let store = shared.store()?;
    let m = find_blocking(store, &m.key).await?.unwrap_or(m);
    // The server's downloads are its fetching user's: they go once that
    // user lets go, whether the file goes too or another user fetches
    // the rest as their own ([`Store::release`]).
    let fetcher_holds = m
        .holds
        .iter()
        .any(|h| h != hold && h.user.as_ref() == Some(&m.user_id));
    if !fetcher_holds {
        if m.phase != DownloadPhase::Done
            && let Some(id) = &m.id
        {
            manager::cancel_if_reachable(client, shared, &m, id.as_str()).await;
        }
        // Its audio add-ons not here yet too: another user's are
        // prepared anew once theirs is not found.
        for id in addons::unfinished_ids(&m) {
            manager::cancel_if_reachable(client, shared, &m, id.as_str()).await;
        }
    }
    // What is on disk now, not what was read before the server was
    // asked: another profile may have taken it on, or a watch been
    // written, meanwhile. One gone already was removed; one that cannot
    // be read is an error, as its file may still be there.
    let names = shared.names_on(&m.server.to_string());
    let (on_disk, read, hold) = (store.clone(), m.clone(), hold.clone());
    let released = shared
        .writing(move || on_disk.release_now(&read, &hold, &names))
        .await?
        .map_err(disk)?;
    Ok(released.unwrap_or((true, m)))
}

/// The user acting on `m` with `active` the active profile
/// ([`Shared::acting`]).
fn acting_as(active: Option<(spoolframe_protocol::EndpointKey, UserId)>, m: &Manifest) -> UserId {
    match active {
        Some((server, user_id)) if server == m.server => user_id,
        _ => m.user_id.clone(),
    }
}

/// A server's `DownloadChanged`, for the manager.
#[derive(Debug, Clone)]
pub(super) struct ServerChange {
    server: EndpointId,
    id: String,
}

/// What the client keeps for its downloads, and the manager shares.
pub(crate) struct Shared {
    store: Option<Store>,
    /// The active profile and the profiles' locks.
    pub(crate) locks: Arc<lock::Locks>,
    /// Held across each read, change and write of a manifest by this
    /// client; other clients on the directory are held off by
    /// [`Store::lock_manifests`], taken with it.
    manifests: Arc<tokio::sync::Mutex<()>>,
    /// Something for the manager to do.
    wake: Notify,
    events: broadcast::Sender<DownloadEvent>,
    /// The same events, each with the active profile's generation when
    /// it was made ([`lock::Locks::profile_generation`]): what
    /// [`ShownDownloadEvents`] filters.
    shown_events: broadcast::Sender<(u64, DownloadEvent)>,
    server_events: broadcast::Sender<ServerChange>,
    /// Each user's session on each server, as last made or found.
    sessions: Mutex<HashMap<(EndpointId, UserId), SessionParts>>,
    /// Downloads the manager is to let go of (paused, being removed).
    stopping: Mutex<HashSet<String>>,
    /// Bumped to cut the manager's waits short.
    interrupt: watch::Sender<u64>,
    /// Held while a download is moved or removed.
    claims: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Downloads waiting to try again: when, and the wait after that.
    retry_at: Mutex<HashMap<String, (tokio::time::Instant, Duration)>>,
    /// When each download the server is still making is asked about
    /// again; a server event asks about them all at once.
    check_at: Mutex<HashMap<String, tokio::time::Instant>>,
    /// Bytes on disk of the download being transferred, ahead of its
    /// manifest: by its key, and an audio add-on's by its place too.
    received: Mutex<HashMap<(String, Option<u32>), u64>>,
    /// What a read back of a done download gives way to: files being
    /// transferred ([`Shared::moving`]), playbacks ([`Shared::playing`]),
    /// and the app in the background ([`Downloads::set_app_state`]).
    activity: Arc<watch::Sender<Activity>>,
    /// Where a test holds the reread mid-way.
    #[cfg(any(test, feature = "test-holds"))]
    holds: crate::test_holds::DownloadHolds,
    /// The hash of each part's bytes synced so far, by download key, with
    /// the SHA-256 the part is of: a transfer that goes on in this
    /// process reads none of them back ([`writer::BlockWriter::open_hashed`]).
    kept_hashes: Mutex<HashMap<String, (String, writer::KeptHash)>>,
    /// Downloads done, checked only as they were written, to read back
    /// ([`Shared::reread_later`]), in order.
    reread_queue: Mutex<std::collections::VecDeque<String>>,
    /// Something queued for the reread.
    reread_wake: Notify,
    /// Servers and users whose offline watch is to be sent.
    sync_wanted: Mutex<HashSet<(EndpointId, UserId)>>,
    /// [`Downloads::set_free_space`].
    free_space: Mutex<Option<u64>>,
    /// [`Downloads::settings`], read as the directory opened.
    settings: Mutex<DownloadSettings>,
    /// Held across each [`Downloads::set_settings`]: one change at a
    /// time, so the file and the settings in force end the same.
    settings_change: tokio::sync::Mutex<()>,
    /// [`Downloads::set_network`].
    network: Mutex<NetworkKind>,
    /// Followed music downloads to ask about again while connected.
    follow_due: Mutex<music::FollowDue>,
    /// Something for the follower to do.
    follow_wake: Notify,
    /// Pictures of tracks kept from listening: the next track of an album
    /// links to its cover here instead of fetching it.
    kept_art: Mutex<manager::KeptArt>,
    /// Held while a user's followed downloads are brought up to date: two
    /// at once would each compare with the same tracks kept.
    following: tokio::sync::Mutex<()>,
    closed: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The follower ([`music::follow_while_connected`]).
    follower: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The reread ([`reread::run`]).
    rereader: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The add-ons being fetched now ([`Downloads::add_tracks`]).
    addons_running: Mutex<addons::Running>,
    /// What is queued for the playlists kept for offline.
    playlists: Arc<playlist_cache::Reader>,
    /// The offline databases ([`local_db`]), with a downloads directory.
    dbs: Option<Arc<local_db::Dbs>>,
    /// Their reader ([`playlist_cache::read_while_connected`]).
    playlist_reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// The downloads directory at `dir` opened: the older layout moved, the
/// downloads under way and the settings read. Blocking: on the blocking
/// pool ([`Shared::open`]), or a test's thread.
fn open_store(dir: PathBuf) -> (Store, DownloadSettings) {
    let store = Store::new(dir);
    store.migrate();
    let settings = store::read_json(&store.settings_path());
    (store, settings)
}

impl Shared {
    /// The downloads of a client opening, with `dir` their directory:
    /// read on the blocking pool, as a large one takes a while.
    pub(crate) async fn open(dir: Option<PathBuf>) -> Arc<Self> {
        let opened = match dir {
            Some(dir) => match tokio::task::spawn_blocking(move || open_store(dir)).await {
                Ok(opened) => Some(opened),
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => panic!("the downloads directory was not opened: {e}"),
            },
            None => None,
        };
        Self::with(opened)
    }

    /// [`Shared::open`], on this thread.
    #[cfg(test)]
    pub(crate) fn new(dir: Option<PathBuf>) -> Arc<Self> {
        Self::with(dir.map(open_store))
    }

    fn with(opened: Option<(Store, DownloadSettings)>) -> Arc<Self> {
        let (store, settings) = match opened {
            Some((store, settings)) => (Some(store), settings),
            None => (None, DownloadSettings::default()),
        };
        let dbs = store.as_ref().map(|store| {
            let dbs = local_db::Dbs::start(store.clone());
            // Weak: the databases' thread holds the store, and so this.
            let weak = Arc::downgrade(&dbs);
            store.observe(move |m: &Manifest| {
                if let Some(dbs) = weak.upgrade() {
                    let (server, id, kind) = (m.server, m.item.id().clone(), m.kind);
                    dbs.post(move |local| local.reindex(&server.to_string(), &id, kind));
                }
            });
            dbs
        });
        Arc::new(Self {
            store,
            locks: Arc::default(),
            manifests: Arc::default(),
            wake: Notify::new(),
            events: broadcast::channel(64).0,
            shown_events: broadcast::channel(64).0,
            server_events: broadcast::channel(64).0,
            sessions: Mutex::default(),
            stopping: Mutex::default(),
            interrupt: watch::Sender::new(0),
            claims: Mutex::default(),
            retry_at: Mutex::default(),
            check_at: Mutex::default(),
            received: Mutex::default(),
            activity: Arc::new(watch::Sender::new(Activity::default())),
            #[cfg(any(test, feature = "test-holds"))]
            holds: crate::test_holds::DownloadHolds::default(),
            kept_hashes: Mutex::default(),
            reread_queue: Mutex::default(),
            reread_wake: Notify::new(),
            sync_wanted: Mutex::default(),
            free_space: Mutex::default(),
            settings: Mutex::new(settings),
            settings_change: tokio::sync::Mutex::default(),
            network: Mutex::default(),
            follow_due: Mutex::default(),
            follow_wake: Notify::new(),
            kept_art: Mutex::default(),
            following: tokio::sync::Mutex::default(),
            closed: watch::Sender::new(false),
            task: Mutex::default(),
            follower: Mutex::default(),
            rereader: Mutex::default(),
            addons_running: Mutex::default(),
            playlists: Arc::default(),
            playlist_reader: Mutex::default(),
            dbs,
        })
    }

    /// Start the manager and the follower, with a downloads directory:
    /// each holds the client only while it moves a download or asks the
    /// server.
    pub(crate) fn start(self: &Arc<Self>, client: std::sync::Weak<Inner>) {
        if let Some(store) = &self.store {
            // What removals cut short left, deleted behind the opening:
            // a large download's files take a while, and nothing lists
            // or reads a tombstone meanwhile.
            let store = store.clone();
            drop(tokio::task::spawn_blocking(move || store.sweep()));
            *self.task.lock() = Some(tokio::spawn(manager::run(client.clone(), self.clone())));
            *self.follower.lock() = Some(tokio::spawn(music::follow_while_connected(
                client.clone(),
                self.clone(),
            )));
            *self.rereader.lock() = Some(tokio::spawn(reread::run(self.clone())));
            *self.playlist_reader.lock() = Some(tokio::spawn(
                playlist_cache::read_while_connected(client, self.clone()),
            ));
        }
    }

    /// Download `key` is to move now: what held it back is forgotten
    /// ([`Shared::forget_timers`]) and the manager woken.
    pub(super) fn rouse(&self, key: &str) {
        self.forget_timers(key);
        self.wake.notify_one();
    }

    /// Forget what holds download `key` back: a stop asked for, a wait to
    /// try again, and a time to ask about it again.
    pub(super) fn forget_timers(&self, key: &str) {
        self.stopping.lock().remove(key);
        self.retry_at.lock().remove(key);
        self.check_at.lock().remove(key);
    }

    /// Stop the manager: it lets go between two steps, saving where the
    /// transfer got to.
    pub(crate) async fn close(&self) {
        self.closed.send_replace(true);
        self.interrupt.send_modify(|n| *n += 1);
        self.wake.notify_one();
        self.follow_wake.notify_one();
        let tasks = [
            self.task.lock().take(),
            self.follower.lock().take(),
            self.playlist_reader.lock().take(),
            self.rereader.lock().take(),
        ];
        for mut task in tasks.into_iter().flatten() {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }

    /// The client was dropped without [`Shared::close`]: its tasks end
    /// as they would at a close (a read back in its step stops at its
    /// next MiB), and none is waited for.
    pub(crate) fn client_gone(&self) {
        self.closed.send_replace(true);
        self.interrupt.send_modify(|n| *n += 1);
        self.wake.notify_one();
        self.follow_wake.notify_one();
        self.reread_wake.notify_one();
    }

    fn store(&self) -> Result<&Store, SdkError> {
        self.store
            .as_ref()
            .ok_or_else(|| SdkError::Downloads("no ClientOptions::downloads_dir".into()))
    }

    /// A session was made or found: the manager may use it, and sends its
    /// user's offline watch.
    pub(crate) fn session_made(&self, session: &Session) {
        if self.store.is_none() {
            return;
        }
        self.locks.session_locked(
            &session.server(),
            &session.user.user_id,
            session.user.locked,
        );
        let key = (session.server, session.user.user_id.clone());
        self.sessions.lock().insert(key.clone(), session.parts());
        self.playlists_due(session.server, &session.user.user_id);
        self.sync_wanted.lock().insert(key);
        self.wake.notify_one();
    }

    /// Record `change` to `user_id`'s watch of download `key`, merged with
    /// what is there.
    async fn record_watch(
        &self,
        key: &str,
        user_id: &UserId,
        change: WatchChange,
    ) -> Result<Manifest, SdkError> {
        self.update(key, |m| {
            let (item, markers) = (m.item.clone(), m.markers.clone());
            m.watch_mut(user_id).record(change, &item, &markers);
            Ok(())
        })
        .await
    }

    /// `user_id` on `server` has something to send: with a session of
    /// theirs here the manager sends it now, else when one is made.
    pub(super) fn want_sync(&self, server: &str, user_id: &UserId) {
        let Ok(server) = crate::client::dial_text(server) else {
            return;
        };
        let key = (server, user_id.to_owned());
        if self.sessions.lock().contains_key(&key) {
            self.sync_wanted.lock().insert(key);
            self.wake.notify_one();
        }
    }

    /// `session`'s server heard what its user did here to `items`: tell
    /// the app, so it shows them from the server again. Nothing for none.
    /// Only while no profile is shown, or this user's is and is not
    /// locked: the items say what they watched.
    fn watch_synced(&self, session: &Session, items: Vec<MediaId>) {
        let (generation, active) = self.locks.shown();
        let (server, user) = (session.server(), session.user().user_id.clone());
        if !items.is_empty() && shown_to(&active, &server, &user) {
            self.send(
                generation,
                DownloadEvent::WatchSynced {
                    server,
                    user,
                    items,
                },
            );
        }
    }

    /// `event`, made while the active profile's generation was
    /// `generation`, to every watcher of the downloads.
    pub(super) fn send(&self, generation: u64, event: DownloadEvent) {
        let _ = self.shown_events.send((generation, event.clone()));
        let _ = self.events.send(event);
    }

    /// [`Shared::send`], as of now.
    pub(super) fn send_now(&self, event: DownloadEvent) {
        self.send(self.locks.profile_generation(), event);
    }

    /// Server `server` told that its download `id` moved.
    pub(crate) fn server_event(&self, server: EndpointId, id: String) {
        let _ = self.server_events.send(ServerChange { server, id });
    }

    /// The manager is to let go of `key`.
    fn stop(&self, key: &str) {
        self.stopping.lock().insert(key.to_owned());
        self.interrupt.send_modify(|n| *n += 1);
    }

    /// Download `key` is done, checked only as it was written: its file
    /// is read back in the background ([`reread`]).
    pub(super) fn reread_later(&self, key: &str) {
        self.reread_queue.lock().push_back(key.to_owned());
        self.reread_wake.notify_one();
    }

    /// A file is being transferred until the guard is dropped: the
    /// reread waits meanwhile.
    pub(super) fn moving(&self) -> Busy {
        Busy::new(&self.activity, BusyWith::Transfer)
    }

    /// [`Downloads::set_app_state`].
    fn set_app_state(&self, state: AppState) {
        let in_background = state == AppState::Background;
        self.activity.send_if_modified(|a| {
            std::mem::replace(&mut a.in_background, in_background) != in_background
        });
    }

    /// Keep `hash`, of download `key`'s part of the file of SHA-256
    /// `sha256` as synced.
    pub(super) fn keep_hash(&self, key: &str, sha256: &str, hash: writer::KeptHash) {
        self.kept_hashes
            .lock()
            .insert(key.to_owned(), (sha256.to_owned(), hash));
    }

    /// The hash kept of download `key`'s part, taken, if it is of the
    /// file of SHA-256 `sha256`. The transfer keeps it again at its next
    /// sync.
    pub(super) fn take_kept_hash(&self, key: &str, sha256: &str) -> Option<writer::KeptHash> {
        let (of, hash) = self.kept_hashes.lock().remove(key)?;
        (of == sha256).then_some(hash)
    }

    /// Download `key`'s part is whole, or gone: its hash goes.
    pub(super) fn forget_hash(&self, key: &str) {
        self.kept_hashes.lock().remove(key);
    }

    /// Nothing a reread gives way to is under way.
    #[cfg(test)]
    pub(crate) fn is_quiet(&self) -> bool {
        self.activity.borrow().quiet()
    }

    /// A playback runs until the guard is dropped: the reread, which
    /// reads a whole file from the disk, waits meanwhile.
    pub(crate) fn playing(&self) -> Busy {
        Busy::new(&self.activity, BusyWith::Playback)
    }

    fn should_stop(&self, key: &str) -> bool {
        *self.closed.borrow() || self.stopping.lock().contains(key) || self.network_held()
    }

    fn claim(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.claims
            .lock()
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    /// Change download `key`'s manifest with `change`, write it and tell
    /// it; `change`'s error writes nothing.
    async fn update(
        &self,
        key: &str,
        change: impl FnOnce(&mut Manifest) -> Result<(), SdkError>,
    ) -> Result<Manifest, SdkError> {
        let store = self.store()?.clone();
        // Read and written on the blocking pool (the write syncs to
        // disk); `change` runs here, between, all under the manifests'
        // lock. The write takes the lock with it: a caller that stops
        // waiting does not let another writer in before it is done.
        let writing = self.manifests.clone().lock_owned().await;
        // Other clients on the directory too, from the read to the write.
        let (locked, found) = {
            let (store, key) = (store.clone(), key.to_owned());
            on_disk(move || -> std::io::Result<_> {
                let locked = store.lock_manifests()?;
                Ok((locked, store.find(&key)))
            })
            .await?
            .map_err(disk)?
        };
        let mut m = found.ok_or_else(|| SdkError::NotFound(format!("download {key}")))?;
        let before = m.clone();
        change(&mut m)?;
        let m = on_disk(move || {
            let _writing = writing;
            let _locked = locked;
            // Indexed again only when something it is found by changed.
            store
                .write_with(&m, store::searchable_changed(&before, &m))
                .map(|()| m)
        })
        .await?
        .map_err(disk)?;
        self.emit(&m).await;
        Ok(m)
    }

    /// New download `m` written, told, and the manager woken for it,
    /// all in one task: a start the app gives up on once `m` may be
    /// written still wakes the manager, which may have used the wake it
    /// had before (a download left queued until something else woke it).
    /// Started meanwhile by another profile too (both found none, then
    /// each prepared it), here or in another process on the same
    /// downloads, the one written first stays, held by this user as well
    /// and with their watch: it is not written over, and the other's hold
    /// is not lost ([`Store::commit_new`]). The server download `session`
    /// prepared for `m` is then no one's: the server is told to let it go.
    async fn commit_new(
        self: &Arc<Self>,
        m: Manifest,
        session: &Session,
    ) -> Result<Manifest, SdkError> {
        let (shared, on_disk, session) = (self.clone(), self.store()?.clone(), session.clone());
        to_the_end(async move {
            let (m, unused) = shared
                .writing(move || on_disk.commit_new(m))
                .await?
                .map_err(disk)?;
            shared.emit(&m).await;
            shared.wake.notify_one();
            if let Some(id) = unused
                && let Err(e) = manager::cancel(&session, id.as_str()).await
            {
                tracing::info!(%id, error = %e, "the server was not told a download prepared twice is not wanted");
            }
            Ok(m)
        })
        .await
    }

    /// `work` on the blocking pool under the manifests' lock, which goes
    /// with it: a caller that stops waiting does not let another writer
    /// in before it is done. Other clients on the same directory are held
    /// off too ([`Store::lock_manifests`]), so what `work` read of a
    /// manifest is what it writes over.
    async fn writing<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, SdkError> {
        let writing = self.manifests.clone().lock_owned().await;
        let store = self.store.clone();
        on_disk(move || {
            let _writing = writing;
            let _locked = store
                .as_ref()
                .map(Store::lock_manifests)
                .transpose()
                .map_err(disk)?;
            Ok(work())
        })
        .await?
    }

    /// Let go of `hold` on download `key` alone, if something else still
    /// holds it and the hold was not its fetcher's: whether it was.
    /// Decided from the manifest as it is under the manifests' lock, where
    /// the hold goes, so two holders letting go at once see each other's
    /// hold gone and the last takes the file off the disk. Not when the
    /// hold was its fetcher's: another user fetches the rest, or a
    /// finished one's add-ons, so the manager lets go of it first, as for
    /// a removal ([`release_claimed`]). Nor with none left, or no
    /// manifest to read.
    async fn let_go_alone(&self, key: &str, hold: &Hold) -> Result<bool, SdkError> {
        let store = self.store()?.clone();
        let m = {
            // Read, decided and written on the blocking pool, under the
            // manifests' lock, which goes with the work.
            let (key, hold) = (key.to_owned(), hold.clone());
            let let_go = self
                .writing(move || {
                    let Some(mut m) = store.find(&key) else {
                        return Ok(None);
                    };
                    let before = m.clone();
                    m.holds.retain(|h| h != &hold);
                    if m.holds.is_empty() || store::next_fetcher(&m).is_some() {
                        return Ok(None);
                    }
                    store.write_with(&m, store::searchable_changed(&before, &m))?;
                    Ok(Some(m))
                })
                .await?
                .map_err(disk)?;
            let Some(m) = let_go else {
                return Ok(false);
            };
            m
        };
        self.emit(&m).await;
        Ok(true)
    }

    /// The usernames of the users with a session here on `server`, by
    /// id: who a download handed on is named for.
    fn names_on(&self, server: &str) -> HashMap<String, String> {
        let Ok(server) = crate::client::dial_text(server) else {
            return HashMap::new();
        };
        self.sessions
            .lock()
            .iter()
            .filter(|((on, _), _)| *on == server)
            .map(|((_, user_id), parts)| (user_id.to_string(), parts.user.username.clone()))
            .collect()
    }

    /// Tell `m` changed, if the active profile may see it; a track, to
    /// each music download that holds it too.
    async fn emit(&self, m: &Manifest) {
        // Taken before the check: a switch after it is newer.
        let generation = self.locks.profile_generation();
        if self.shown(m).is_ok() {
            self.send(generation, DownloadEvent::Changed(self.view(m)));
        }
        if m.kind == EntryKind::Track {
            self.emit_music(m).await;
        }
    }

    /// The user acting on `m`: the active profile, on its server; else
    /// the one whose session fetches it.
    fn acting(&self, m: &Manifest) -> UserId {
        acting_as(self.locks.active(), m)
    }

    /// The active profile may see `m`: one of its own, or kept from
    /// listening, on its server, with the profile not locked. Every one
    /// with no active profile.
    fn shown(&self, m: &Manifest) -> Result<(), SdkError> {
        let Some((server, user_id)) = self.locks.active() else {
            return Ok(());
        };
        if m.server != server || !m.is_for(&user_id) {
            return Err(SdkError::NotFound(format!("download {}", m.key)));
        }
        if self.locks.is_locked(&server, &user_id) {
            return Err(SdkError::ProfileLocked);
        }
        Ok(())
    }

    /// `server`'s `user_id` is locked on this device, as [`Shared::shown`]
    /// sees it: with a profile shown, the PIN asked for here and not
    /// given since it was chosen. Nothing is locked with none shown.
    fn locked_here(&self, server: &spoolframe_protocol::EndpointKey, user_id: &UserId) -> bool {
        self.locks.active().is_some() && self.locks.is_locked(server, user_id)
    }

    /// `m` as an app sees it.
    fn view(&self, m: &Manifest) -> LocalDownload {
        let store = self.store.as_ref().expect("a download is on disk");
        let done = m.phase == DownloadPhase::Done;
        let file_path = done.then(|| store.media(m)).flatten();
        let file_url = file_path
            .as_ref()
            .and_then(|p| url::Url::from_file_path(p).ok())
            .map(String::from);
        let received = self.received_of(m);
        let art = store.art_dir(m);
        LocalDownload {
            key: m.key.clone(),
            server: m.server,
            user_id: m.user_id.clone(),
            username: m.username.clone(),
            item: m.item.clone(),
            show: m.show.clone(),
            season: m.season.clone(),
            markers: m.markers.clone().into_vec(),
            artwork: m
                .artwork
                .iter()
                .map(|a| LocalArtwork {
                    item: a.item.clone(),
                    kind: a.kind,
                    path: art.join(&a.file),
                })
                .collect(),
            tracks: m.tracks.clone(),
            source: m.source.clone(),
            chosen: m.chosen.clone(),
            file: m.file.clone(),
            phase: m.phase.clone(),
            received,
            size: m.size,
            expected_size: m.expected_size,
            file_path,
            file_url,
            watch: m.watch_of(&self.acting(m)),
            note: if m.phase.is_active() && self.network_held() {
                Some(WAITING_FOR_NETWORK.to_owned())
            } else {
                m.note.clone()
            },
            created_at: serde_time::unix_seconds::from_wire(m.created_at),
            addons: {
                let running = self.addons_running.lock();
                let live = self.received.lock();
                let dir = store.dir(m);
                m.addons
                    .iter()
                    .map(|a| {
                        let a = &a.addon;
                        let here = running.contains(&(m.key.clone(), a.kind, a.place));
                        let ahead = (a.kind == AddonKind::Audio)
                            .then(|| live.get(&(m.key.clone(), Some(a.place))).copied())
                            .flatten();
                        a.view(&dir, here, ahead)
                    })
                    .collect()
            },
        }
    }

    /// How many bytes of `m`'s file are here: those being transferred are
    /// ahead of its manifest.
    fn received_of(&self, m: &Manifest) -> u64 {
        if m.phase == DownloadPhase::Done {
            m.size.unwrap_or(m.offset)
        } else {
            let live = self.received.lock().get(&(m.key.clone(), None)).copied();
            live.unwrap_or(0).max(m.offset)
        }
    }

    /// Free bytes in the downloads directory, for [`Downloads::space`].
    fn available(&self, store: &Store) -> Result<u64, SdkError> {
        // Copied out first: the lock is not held while the file system
        // is asked, which a transfer's `available_now` waits on.
        let set = *self.free_space.lock();
        match set {
            Some(available) => Ok(available),
            None => free_at(store.root()),
        }
    }

    /// [`Shared::available`], the file system asked on the blocking pool:
    /// for a transfer about to start.
    async fn available_now(&self, store: &Store) -> Result<u64, SdkError> {
        if let Some(available) = *self.free_space.lock() {
            return Ok(available);
        }
        let root = store.root().to_path_buf();
        on_disk(move || free_at(&root)).await?
    }
}

/// The file system's free bytes where the downloads directory `root` is,
/// made if it is not there.
#[expect(
    clippy::disallowed_methods,
    reason = "on a blocking thread: inside spawn_blocking (Shared::available_now), or Downloads::space on the app's thread"
)]
fn free_at(root: &std::path::Path) -> Result<u64, SdkError> {
    std::fs::create_dir_all(root).map_err(disk)?;
    space::available(root).map_err(disk)
}

/// Where the app is, as its lifecycle says ([`Downloads::set_app_state`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum AppState {
    /// On screen. What the SDK takes until told otherwise.
    #[default]
    Foreground,
    /// Not on screen: work that is not urgent waits.
    Background,
}

/// What the device is doing that a read back of a done download gives
/// way to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Activity {
    /// Files being transferred.
    transferring: usize,
    /// Playbacks running.
    playing: usize,
    /// [`Downloads::set_app_state`].
    in_background: bool,
}

impl Activity {
    /// Nothing that a reread gives way to.
    pub(super) fn quiet(&self) -> bool {
        self.transferring == 0 && self.playing == 0 && !self.in_background
    }

    fn count(&mut self, with: BusyWith) -> &mut usize {
        match with {
            BusyWith::Transfer => &mut self.transferring,
            BusyWith::Playback => &mut self.playing,
        }
    }
}

/// What a [`Busy`] counts.
#[derive(Debug, Clone, Copy)]
enum BusyWith {
    Transfer,
    Playback,
}

/// A transfer ([`Shared::moving`]) or a playback ([`Shared::playing`])
/// under way, until dropped.
#[derive(Debug)]
pub(crate) struct Busy {
    activity: Arc<watch::Sender<Activity>>,
    with: BusyWith,
}

impl Busy {
    fn new(activity: &Arc<watch::Sender<Activity>>, with: BusyWith) -> Self {
        activity.send_modify(|a| *a.count(with) += 1);
        Self {
            activity: activity.clone(),
            with,
        }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let with = self.with;
        self.activity.send_modify(|a| *a.count(with) -= 1);
    }
}

/// The note of a download under way while the device is on a mobile
/// network that downloads may not use.
const WAITING_FOR_NETWORK: &str = "Waiting for Wi-Fi or a wired network";

/// A file system error in the downloads directory.
fn disk(e: std::io::Error) -> SdkError {
    SdkError::Downloads(e.to_string())
}

/// [`Store::find`] of `key`, read on the blocking pool.
async fn find_blocking(store: &Store, key: &str) -> Result<Option<Manifest>, SdkError> {
    let (store, key) = (store.clone(), key.to_owned());
    on_disk(move || store.find(&key)).await
}

/// `work` on the blocking pool, awaited: the downloads directory's reads
/// and writes wait on the disk, which no async thread may (MAINTAINER.md,
/// Blocking I/O). A caller that stops waiting does not stop it. A panic
/// in it goes on here, as if it had been this caller's; an error only
/// when the runtime shuts down, which cancels it.
async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SdkError> {
    joined(tokio::task::spawn_blocking(move || Ok(work()))).await
}

/// What is of `server`'s `user_id` may be shown with `active` shown
/// ([`lock::Locks::shown`]): none, or theirs and not locked here.
fn shown_to(
    active: &Option<(spoolframe_protocol::EndpointKey, UserId, bool)>,
    server: &spoolframe_protocol::EndpointKey,
    user_id: &UserId,
) -> bool {
    match active {
        None => true,
        Some((s, u, locked)) => s == server && u == user_id && !locked,
    }
}

/// `event`, made at `generation`, is still the active profile's to see:
/// no other profile was chosen since, and the one shown is not locked
/// now; all read in one snapshot of the locks, so a switch between does
/// not judge one profile's event by another's lock. A removal names only
/// a key.
fn still_shown(locks: &lock::Locks, generation: u64, event: &DownloadEvent) -> bool {
    let (now, active) = locks.shown();
    if generation != now {
        return false;
    }
    match event {
        DownloadEvent::Removed { .. } => true,
        DownloadEvent::Changed(_)
        | DownloadEvent::MusicChanged(_)
        | DownloadEvent::Damaged { .. } => !active.as_ref().is_some_and(|(_, _, locked)| *locked),
        DownloadEvent::WatchSynced { server, user, .. } => shown_to(&active, server, user),
    }
}

/// `work` run to its end in a task of its own, in the caller's span, and
/// awaited: an app that stops waiting does not cut it off between what
/// it writes and what it tells, or wakes, for it. A panic in it goes on
/// here.
async fn to_the_end<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, SdkError>> + Send + 'static,
) -> Result<T, SdkError> {
    use tracing::Instrument as _;
    joined(tokio::spawn(work.in_current_span())).await
}

/// What `task` returned, awaited: its panic goes on here, as if it had
/// been this caller's.
async fn joined<T>(task: tokio::task::JoinHandle<Result<T, SdkError>>) -> Result<T, SdkError> {
    match task.await {
        Ok(done) => done,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(SdkError::Downloads(e.to_string())),
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod watch_tests;

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
#[path = "release_tests.rs"]
mod release_tests;

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
#[path = "start_tests.rs"]
mod start_tests;
