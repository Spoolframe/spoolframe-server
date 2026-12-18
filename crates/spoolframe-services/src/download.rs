//! Downloads and what is done offline (RFC-016 §3.9): what a device may
//! download of an item and its making (PX-38, PX-51), add-ons, statuses,
//! cancels and reads; and, synced back, what was watched, played and
//! liked offline. The platform gate, the listeners noted and a paired
//! server's session's checks before a read are the handler's.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use spoolframe_catalog::CatalogError;
use spoolframe_media::MediaDescriptor;
use spoolframe_protocol::MAX_READ;
use spoolframe_protocol::downloads::{
    DownloadAddonOptions, DownloadDevice, DownloadInfo, DownloadOptionsInfo, DownloadSource,
    DownloadTracks, FollowedChange, OfflineLike, OfflinePlay, OfflineWatch,
};
use spoolframe_types::{LibraryId, MediaId, MediaKind, Platform, SubtitleFormat};
use tokio::io::AsyncSeekExt;

use crate::body::{Body, Holds};
use crate::context::Caller;
use crate::downloads::DeviceClass;
use crate::federation::{Federation, ProxyError};
use crate::media::{self, MediaError};
use crate::playlists::PlaylistsError;
use crate::principal::{Actor, Principal, Who};
use crate::services::Services;
use crate::store::StoreError;
use crate::watch::WatchError;

/// Why a download, or an offline sync, was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    /// What was asked cannot be: why.
    #[error("{0}")]
    Invalid(String),
    /// The device's platform has no downloads.
    #[error(
        "downloads on {}: only an iPhone, iPad, Mac or Linux client downloads",
        .0.as_str()
    )]
    NotOffered(Platform),
    /// Not one of the caller's downloads, or one they may not reach.
    #[error("no such download")]
    NoSuchDownload,
    /// A file could not be read now: which, as the device is told; the
    /// cause is in the log.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The downloads' own refusal.
    #[error(transparent)]
    Downloads(#[from] crate::downloads::DownloadError),
    /// A paired server's item's, as that server answered (P8-07).
    #[error(transparent)]
    Proxy(#[from] ProxyError),
    #[error(transparent)]
    Playlists(#[from] PlaylistsError),
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A subtitle's text could not be had, as the range reads refuse it.
    #[error(transparent)]
    Read(crate::playback::PlaybackError),
}

impl crate::traced::Outcome for DownloadError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::NotOffered(_) => "not_offered",
            Self::NoSuchDownload => "no_such_download",
            Self::Unavailable(_) => "unavailable",
            Self::Media(_) => "media",
            Self::Catalog(_) => "catalog",
            Self::Downloads(_) => "downloads",
            Self::Proxy(_) => "proxy",
            Self::Playlists(_) => "playlists",
            Self::Watch(_) => "watch",
            Self::Store(_) => "store",
            Self::Read(_) => "read",
        }
    }
}

/// The class a device of `platform` downloads for (PX-38), if its
/// platform has downloads.
pub fn offered(platform: Platform) -> Result<DeviceClass, DownloadError> {
    DeviceClass::of(platform).ok_or(DownloadError::NotOffered(platform))
}

/// The downloads a status asks of were answered: those known, and those
/// not the caller's (or no longer kept).
#[derive(Debug)]
pub struct Statuses {
    pub downloads: Vec<DownloadInfo>,
    pub gone: Vec<spoolframe_protocol::DownloadId>,
}

/// A download's read opened: its file's size, the bytes to send, and
/// them.
pub struct DownloadRead {
    pub size: u64,
    pub length: u64,
    pub body: Body,
}

/// Downloads and the offline syncs, as the use cases serve them.
pub struct Download<'a> {
    services: &'a Services,
}

impl Services {
    /// Downloads and the offline syncs.
    pub fn download(&self) -> Download<'_> {
        Download { services: self }
    }
}

impl Download<'_> {
    /// Federation for `caller`, when its handshake reaches paired servers.
    fn federation(&self, caller: &Caller) -> Option<&std::sync::Arc<Federation>> {
        self.services
            .federation
            .as_ref()
            .filter(|_| caller.negotiated.federated)
    }

    /// What `caller`'s device may download of `id` (PX-38): the device
    /// `device` names for a paired server's user (P8-07), else the
    /// caller's. A paired server's item is planned there, for this device.
    pub async fn options(
        &self,
        caller: &Caller,
        id: &MediaId,
        device: Option<&DownloadDevice>,
    ) -> Result<DownloadOptionsInfo, DownloadError> {
        crate::traced::call("download", "options", async move {
            if let Some(federation) = origin_of(self.federation(caller), id) {
                downloadable(id)?;
                self.services.catalog.item(id).await?;
                return Ok(federation
                    .download_options(&caller.who, id, device_of(caller))
                    .await?);
            }
            self.local_options(caller, id, device).await
        })
        .await
    }

    /// [`Self::options`] of this server's own item.
    async fn local_options(
        &self,
        caller: &Caller,
        id: &MediaId,
        device: Option<&DownloadDevice>,
    ) -> Result<DownloadOptionsInfo, DownloadError> {
        use crate::downloads::plan::{self, Decision, Subtitle, Tracks};
        use spoolframe_protocol::downloads::{LeftOutSubtitle, OriginalDownload};
        let who = &caller.who;
        let principal = who.principal();
        let (class, device_caps) = download_class(caller, device)?;
        let kind = downloadable(id)?;
        let (path, descriptor) = self.services.media().describe(id).await?;
        if kind == Downloadable::Track {
            return music_download_options(&descriptor, class);
        }
        let store = self.services.auth.store();
        let preferences = self.services.media().track_preferences(who).await?;
        let scope = self.services.media().override_scope(id).await?;
        let override_ = store.track_override(principal, &scope).await?;
        let preferred = DownloadTracks::from(plan::preferred(
            &descriptor,
            &preferences,
            override_.as_ref(),
            caller.client.language.as_deref(),
        ));
        let caps = device_caps
            .or_else(|| capabilities(caller))
            .unwrap_or_else(|| class.capabilities());
        let every: Vec<u32> = (0..descriptor.subtitles.len() as u32).collect();
        let ways = plan::subtitles(
            &descriptor,
            class,
            &every,
            self.services
                .subtitles
                .preference(preferences.subtitles.bitmap),
            self.services.subtitles.ocr(),
        );
        let decision = plan::original(&descriptor, class, &caps, &Tracks::All)
            .map_err(|e| DownloadError::Invalid(e.to_string()))?;
        // As the download would be: not as it is with a subtitle left out
        // or read as text.
        let settled = plan::settled(decision, &ways);
        let original = match settled.clone() {
            Decision::AsIs => OriginalDownload::AsIs,
            Decision::Remux => OriginalDownload::Remux,
            Decision::Convert { video, audio, .. } => OriginalDownload::Convert {
                video: !video.copied,
                // Stream indexes, as the copy names them, to places.
                audio: (0..descriptor.audio.len() as u32)
                    .filter(|&at| audio.contains(&descriptor.audio[at as usize].index))
                    .collect(),
            },
        };
        let left_out = ways
            .into_iter()
            .filter_map(|(subtitle, way)| match way {
                Subtitle::LeftOut(reason) => Some(LeftOutSubtitle { subtitle, reason }),
                Subtitle::Written | Subtitle::ReadAsText => None,
            })
            .collect();
        let played: Vec<_> = store
            .optimized_profiles()
            .await?
            .into_iter()
            .filter(|p| plan::plays(&caps, p))
            .collect();
        let estimates = self
            .services
            .downloads
            .estimates(&path, &descriptor, settled, &played, &caps)
            .await?;
        Ok(DownloadOptionsInfo {
            tracks: descriptor.tracks(),
            preferred,
            profiles: played.into_iter().map(|p| p.name).collect(),
            original,
            left_out,
            estimates,
        })
    }

    /// Prepare `caller`'s download of `id` (PX-38), with their PX-13
    /// choice for picture subtitles, for the device `device` names for a
    /// paired server's user (P8-07), else the caller's. A paired server's
    /// item is made there, for this device; this server keeps the record.
    pub async fn prepare(
        &self,
        caller: &Caller,
        id: &MediaId,
        source: DownloadSource,
        tracks: DownloadTracks,
        device: Option<&DownloadDevice>,
    ) -> Result<DownloadInfo, DownloadError> {
        crate::traced::call("download", "prepare", async move {
            if let Some(federation) = origin_of(self.federation(caller), id) {
                downloadable(id)?;
                self.services.catalog.item(id).await?;
                return Ok(federation
                    .prepare_download(&caller.who, id, source, tracks, device_of(caller))
                    .await?);
            }
            self.prepare_local(caller, id, source, tracks, device).await
        })
        .await
    }

    /// [`Self::prepare`] of this server's own item.
    async fn prepare_local(
        &self,
        caller: &Caller,
        id: &MediaId,
        source: DownloadSource,
        tracks: DownloadTracks,
        device: Option<&DownloadDevice>,
    ) -> Result<DownloadInfo, DownloadError> {
        use crate::downloads::plan::{Source, Tracks, UnknownTracks};
        let who = &caller.who;
        let principal = who.principal();
        let (class, device_caps) = download_class(caller, device)?;
        if downloadable(id)? == Downloadable::Track {
            return self
                .prepare_track_download(principal, id, class, source)
                .await;
        }
        let source = match source {
            DownloadSource::Original => Source::Original,
            DownloadSource::Profile { name } => Source::Profile(name),
            DownloadSource::Aac256 => {
                return Err(DownloadError::Invalid(
                    "only a track is downloaded as AAC 256".into(),
                ));
            }
            _ => {
                return Err(DownloadError::Invalid(
                    "a download source this server does not know".into(),
                ));
            }
        };
        let tracks = Tracks::try_from(tracks).map_err(|UnknownTracks| {
            DownloadError::Invalid("a choice of tracks this server does not know".into())
        })?;
        let (path, descriptor) = self.services.media().describe(id).await?;
        let preferences = self.services.media().track_preferences(who).await?;
        let scope = self.services.media().override_scope(id).await?;
        let override_ = self
            .services
            .auth
            .store()
            .track_override(principal, &scope)
            .await?;
        let default_subtitle = crate::tracks::choose(
            &descriptor.tracks(),
            &preferences,
            override_.as_ref(),
            caller.client.language.as_deref(),
        )
        .selection
        .subtitle;
        let caps = device_caps.or_else(|| capabilities(caller));
        let media_id = id.clone();
        let prepared = self
            .services
            .downloads
            .prepare(crate::downloads::PrepareRequest {
                principal,
                media_id: &media_id,
                media: &path,
                descriptor: &descriptor,
                class,
                capabilities: caps.as_ref(),
                source,
                tracks,
                bitmap: self
                    .services
                    .subtitles
                    .preference(preferences.subtitles.bitmap),
                default_subtitle,
            })
            .await;
        self.record_download_source(&prepared, &media_id).await;
        prepared_info(prepared, class)
    }

    /// Prepare `principal`'s download of track `id` from `source`
    /// (PX-51).
    async fn prepare_track_download(
        &self,
        principal: Principal,
        id: &MediaId,
        class: DeviceClass,
        source: DownloadSource,
    ) -> Result<DownloadInfo, DownloadError> {
        use crate::downloads::music::MusicQuality;
        let quality = match source {
            DownloadSource::Original => MusicQuality::Original,
            DownloadSource::Aac256 => MusicQuality::Aac256,
            DownloadSource::Profile { .. } => {
                return Err(DownloadError::Invalid(
                    "a track is downloaded in original or aac256, not a profile".into(),
                ));
            }
            _ => {
                return Err(DownloadError::Invalid(
                    "a download source this server does not know".into(),
                ));
            }
        };
        let (path, descriptor) = self.services.media().describe(id).await?;
        let media_id = id.clone();
        let prepared = self
            .services
            .downloads
            .prepare_music(crate::downloads::MusicRequest {
                principal,
                media_id: &media_id,
                media: &path,
                descriptor: &descriptor,
                class,
                quality,
            })
            .await;
        self.record_download_source(&prepared, &media_id).await;
        prepared_info(prepared, class)
    }

    /// What `caller` may add to a download of film or episode `id`
    /// (`spoolframe:download-addons`): each audio track with its file's
    /// size, and each subtitle, with why one cannot be read as WebVTT.
    pub async fn addon_options(
        &self,
        caller: &Caller,
        id: &MediaId,
    ) -> Result<DownloadAddonOptions, DownloadError> {
        crate::traced::call("download", "addon_options", async move {
            use crate::downloads::addon;
            use spoolframe_protocol::downloads::{AddonAudio, AddonSubtitle};
            addon_item(id)?;
            let (_, descriptor) = self.services.media().describe(id).await?;
            let tracks = self
                .services
                .media()
                .item_tracks(id, &descriptor, &caller.who)
                .await?;
            // The class does not change a size: a converted track's rate is
            // the same on both.
            let audio = (0..descriptor.audio.len() as u32)
                .map(|track| {
                    let size = addon::audio(&descriptor, DeviceClass::Apple, track)
                        .ok()
                        .and_then(|plan| addon::estimate(&descriptor, track, &plan.decision));
                    AddonAudio {
                        track,
                        size,
                        left_out: None,
                    }
                })
                .collect();
            let ocr = self.services.subtitles.ocr();
            let subtitles = descriptor
                .subtitles
                .iter()
                .enumerate()
                .map(|(track, stream)| AddonSubtitle {
                    track: track as u32,
                    left_out: addon::subtitle_left_out(stream, ocr),
                })
                .collect();
            Ok(DownloadAddonOptions {
                tracks,
                audio,
                subtitles,
            })
        })
        .await
    }

    /// One chunk of subtitle `subtitle` of film or episode `id` as WebVTT
    /// (`spoolframe:download-addons`), as `ReadSubtitle` reads one: made
    /// as a playback's would be (converted, read as it is served, or read
    /// as text from pictures), and on an Apple device moved later by the
    /// film's start, onto the timeline of its MP4, which keeps the
    /// film's timestamps. The bytes, the text's length and its version.
    pub async fn read_track_subtitle(
        &self,
        caller: &Caller,
        id: &MediaId,
        subtitle: u32,
        offset: u64,
        version: Option<u64>,
    ) -> Result<(Vec<u8>, u64, u64), DownloadError> {
        crate::traced::call("download", "read_track_subtitle", async move {
            let class = offered(caller.client.platform)?;
            addon_item(id)?;
            let (path, descriptor) = self.services.media().describe(id).await?;
            let stream = descriptor.subtitles.get(subtitle as usize).ok_or_else(|| {
                DownloadError::Invalid(format!("subtitle {subtitle}: no such track"))
            })?;
            if let Some(reason) =
                crate::downloads::addon::subtitle_left_out(stream, self.services.subtitles.ocr())
            {
                return Err(DownloadError::Invalid(reason));
            }
            let text = crate::reads::read_text(
                self.services
                    .media()
                    .text_of(&path, stream, SubtitleFormat::WebVtt)
                    .await,
            )
            .await
            .map_err(DownloadError::Read)?;
            let start = match class {
                DeviceClass::Apple => {
                    self.services
                        .subtitles
                        .start_time(&path)
                        .await
                        .map_err(|e| {
                            tracing::warn!(%id, error = %e, "cannot read a film's start");
                            DownloadError::Unavailable("the media file could not be read".into())
                        })?
                }
                DeviceClass::Linux => Duration::ZERO,
            };
            let read = media::read_moved_subtitle(&text, offset, version, start).await?;
            self.services.metrics.subtitle_reads.inc();
            Ok(read)
        })
        .await
    }

    /// Prepare `caller`'s audio track `audio` of film or episode `id` as a
    /// file of its own (`spoolframe:download-addons`): a download like any
    /// other, for the caller's device.
    pub async fn prepare_audio_addon(
        &self,
        caller: &Caller,
        id: &MediaId,
        audio: u32,
    ) -> Result<DownloadInfo, DownloadError> {
        crate::traced::call("download", "prepare_audio_addon", async move {
            let class = offered(caller.client.platform)?;
            addon_item(id)?;
            let (path, descriptor) = self.services.media().describe(id).await?;
            let media_id = id.clone();
            let prepared = self
                .services
                .downloads
                .prepare_audio_addon(crate::downloads::AddonRequest {
                    principal: caller.principal(),
                    media_id: &media_id,
                    media: &path,
                    descriptor: &descriptor,
                    class,
                    audio,
                })
                .await;
            self.record_download_source(&prepared, &media_id).await;
            prepared_info(prepared, class)
        })
        .await
    }

    /// How `caller`'s downloads `ids` are. Each id is answered alone: one
    /// not the caller's (or no longer kept) is gone, and never fails the
    /// rest.
    pub async fn statuses(
        &self,
        caller: &Caller,
        ids: Vec<spoolframe_protocol::DownloadId>,
    ) -> Result<Statuses, DownloadError> {
        crate::traced::call("download", "statuses", async move {
            if ids.len() > spoolframe_protocol::downloads::MAX_ASKED {
                return Err(DownloadError::Invalid(format!(
                    "at most {} downloads are asked about at once",
                    spoolframe_protocol::downloads::MAX_ASKED
                )));
            }
            let who = &caller.who;
            let statuses = self
                .services
                .downloads
                .statuses(&caller.principal(), &ids)
                .await?;
            let hidden = self.hidden_downloads(who, statuses.keys()).await;
            // P8-07: those of a paired server's items, as it says.
            let mut remote = match self.federation(caller) {
                Some(federation) if !matches!(who, Who::Remote(_)) => {
                    federation.download_statuses(who, &ids).await?
                }
                _ => Default::default(),
            };
            let mut downloads = Vec::with_capacity(ids.len());
            let mut gone = Vec::new();
            for id in ids {
                if let Some(info) = remote.found.remove(&id) {
                    downloads.push(info);
                    continue;
                }
                // A download token's session (P8-07) sees its own item's.
                let status = statuses.get(&id).cloned().filter(|status| match who {
                    Who::Remote(remote) => crate::remote_sessions::reaches_download(
                        remote,
                        id.as_str(),
                        &status.media_id,
                    ),
                    _ => true,
                });
                match status {
                    Some(status) => {
                        let mut info = download_info(
                            id.into_string(),
                            &status.state,
                            status.class,
                            status.carried,
                            status.expected_size,
                        );
                        // P9-12: of a source no longer shared with them.
                        if hidden.contains(&info.id) {
                            no_longer_shared(&mut info);
                        }
                        downloads.push(info);
                    }
                    None => gone.push(id),
                }
            }
            Ok(Statuses { downloads, gone })
        })
        .await
    }

    /// Cancel `caller`'s download `id`.
    pub async fn cancel(&self, caller: &Caller, id: &str) -> Result<(), DownloadError> {
        crate::traced::call("download", "cancel", async move {
            let who = &caller.who;
            let principal = caller.principal();
            // P8-07: a paired server's item's, told to that server.
            if let Some(federation) = self.federation(caller)
                && !matches!(who, Who::Remote(_))
                && federation
                    .cancel_download(who, &spoolframe_protocol::DownloadId::from(id))
                    .await?
            {
                return Ok(());
            }
            // A download token's session cancels its own item's, and ends
            // with it: its download's tokens end at its cancel.
            if let Who::Remote(remote) = who {
                let status = self
                    .services
                    .downloads
                    .status(&principal, &spoolframe_protocol::DownloadId::from(id))
                    .await?;
                if !status.is_some_and(|status| {
                    crate::remote_sessions::reaches_download(remote, id, &status.media_id)
                }) {
                    return Err(DownloadError::NoSuchDownload);
                }
            }
            if self
                .services
                .downloads
                .cancel(&principal, &spoolframe_protocol::DownloadId::from(id))
                .await?
            {
                if let Who::Remote(remote) = who {
                    self.end_download_sessions(remote, id);
                }
                Ok(())
            } else {
                Err(DownloadError::NoSuchDownload)
            }
        })
        .await
    }

    /// A download token's session (P8-07) cancelled download `id`: the
    /// sessions download tokens opened for it end, its user's server's own
    /// for the item and a device's for that download alike. A download of
    /// SA's ends at its cancel.
    fn end_download_sessions(&self, remote: &crate::remote_sessions::RemoteSessionUser, id: &str) {
        use spoolframe_protocol::federation::TokenScope;
        let principal = remote.principal();
        let ended = self.services.auth.remote_sessions().end_where(|u| {
            u.scope == TokenScope::Download
                && u.principal() == principal
                && u.item == remote.item
                && u.download.as_ref().is_none_or(|one| one.as_str() == id)
        });
        tracing::debug!(
            download = id,
            ended,
            "a paired server's download is cancelled"
        );
    }

    /// What was watched offline (`entries`, as of the device's
    /// `device_now`), kept as `caller`'s: how each fared.
    pub async fn sync_offline_watch(
        &self,
        caller: &Caller,
        device_now: i64,
        entries: Vec<OfflineWatch>,
    ) -> Result<Vec<crate::watch::Synced>, DownloadError> {
        crate::traced::call("download", "sync_offline_watch", async move {
            use spoolframe_protocol::downloads::MAX_ASKED;
            if entries.len() > MAX_ASKED {
                return Err(DownloadError::Invalid(format!(
                    "at most {MAX_ASKED} entries are synced at once"
                )));
            }
            if let Some(empty) = entries
                .iter()
                .find(|e| e.position_ms.is_none() && e.watched.is_none())
            {
                return Err(DownloadError::Invalid(format!(
                    "the entry for {} has no position and no watched",
                    empty.id
                )));
            }
            let entries: Vec<_> = entries
                .into_iter()
                .map(|entry| {
                    let offline = crate::watch::Offline {
                        position: entry.position_ms.map(Duration::from_millis),
                        watched: entry.watched,
                        at: entry.at,
                        device_now,
                    };
                    (entry.id, offline)
                })
                .collect();
            Ok(self
                .services
                .watch
                .offline(caller.principal(), entries, Some(caller.origin))
                .await?)
        })
        .await
    }

    /// What changed, since `since`, of the music `caller` follows offline
    /// (PX-51): [`music_changes`] of this server's playlists.
    pub async fn music_changes(
        &self,
        caller: &Caller,
        artists: Vec<MediaId>,
        playlists: Vec<String>,
        liked: bool,
        since: Option<&str>,
    ) -> Result<(Vec<FollowedChange>, String), DownloadError> {
        crate::traced::call("download", "music_changes", async move {
            music_changes(
                &self.services.playlists,
                caller,
                artists,
                playlists,
                liked,
                since,
            )
            .await
        })
        .await
    }

    /// What was played and liked offline (`plays`, `liked`, as of the
    /// device's `device_now`), kept as `caller`'s: how each fared.
    pub async fn sync_offline_plays(
        &self,
        caller: &Caller,
        device_now: i64,
        plays: Vec<OfflinePlay>,
        liked: Vec<OfflineLike>,
    ) -> Result<(Vec<crate::watch::Synced>, Vec<crate::watch::Synced>), DownloadError> {
        crate::traced::call("download", "sync_offline_plays", async move {
            use spoolframe_protocol::downloads::MAX_ASKED;
            if plays.len() + liked.len() > MAX_ASKED {
                return Err(DownloadError::Invalid(format!(
                    "at most {MAX_ASKED} plays and likes are synced at once"
                )));
            }
            let principal = caller.principal();
            let actor = actor(caller);
            let endpoint = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
            let mut played = Vec::with_capacity(plays.len());
            for play in plays {
                let synced = self
                    .services
                    .watch
                    .offline_play(
                        principal,
                        &play.track,
                        crate::watch::OfflinePlay {
                            at: play.at,
                            device_now,
                            played: Duration::from_millis(play.played_ms),
                            endpoint_id: Some(&endpoint),
                            device_name: caller.client.device_name.as_deref(),
                            source: play.source.as_ref(),
                        },
                    )
                    .await?;
                played.push(synced);
            }
            let mut likes = Vec::with_capacity(liked.len());
            for like in liked {
                let synced = self
                    .services
                    .playlists
                    .offline_like(&actor, &like.track, like.liked, like.at, device_now)
                    .await?;
                likes.push(synced);
            }
            Ok((played, likes))
        })
        .await
    }

    /// A read of `caller`'s download `id`'s file (PX-38): at most `length`
    /// bytes from `offset`, and at most [`MAX_READ`]. Not a playback: no
    /// admission, no play. The file is held for the read, with `slot`,
    /// the place among the download reads the handler took for it.
    ///
    /// Who may read it is checked before: a paired server's session's
    /// scope and item, and the platform, by the handler (until RFC-016
    /// step 21 makes a paired server's ask neutral).
    pub async fn open(
        &self,
        caller: &Caller,
        id: &str,
        offset: u64,
        length: u64,
        slot: Option<crate::uplink::DownloadSlot>,
    ) -> Result<DownloadRead, DownloadError> {
        let who = &caller.who;
        // P9-12: a download of a source no longer shared with them is not
        // read, so it is not renewed either: it goes a day after its last
        // read, as any download does. Its source was recorded when it was
        // prepared, so no read asks the catalog.
        let hidden = &caller.hidden;
        if !hidden.is_empty()
            && !self
                .download_shown(who, &spoolframe_protocol::DownloadId::from(id), hidden)
                .await
        {
            return Err(DownloadError::NoSuchDownload);
        }
        let read = match self
            .services
            .downloads
            .open_read(&who.principal(), &spoolframe_protocol::DownloadId::from(id))
            .await
        {
            Ok(read) => read,
            // P8-07: not one of this server's own, so perhaps a paired
            // server's item's, read there and relayed. Asked only once this
            // server has none: its own downloads' reads cost nothing more.
            Err(crate::downloads::DownloadError::NotFound)
                if let Some(federation) = self.federation(caller)
                    && !matches!(who, Who::Remote(_)) =>
            {
                let read = federation
                    .read_download(
                        who,
                        &spoolframe_protocol::DownloadId::from(id),
                        offset,
                        length.min(MAX_READ),
                    )
                    .await?
                    .ok_or(DownloadError::NoSuchDownload)?;
                return Ok(DownloadRead {
                    size: read.size,
                    length: read.length,
                    body: Body::Relayed {
                        read: Box::new(crate::federation::Relay(read.stream)),
                        hold: Some(read.hold),
                        counted: None,
                    },
                });
            }
            Err(e) => return Err(e.into()),
        };
        let sent = length.min(MAX_READ).min(read.size.saturating_sub(offset));
        self.services.downloads.sending(sent);
        let unreadable = |e: std::io::Error| {
            tracing::warn!(path = %read.path.display(), error = %e, "cannot read a download's file");
            DownloadError::Unavailable("the download's file could not be read".into())
        };
        let mut file = tokio::fs::File::from_std(read.file.try_clone().map_err(unreadable)?);
        if sent > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(unreadable)?;
        }
        Ok(DownloadRead {
            size: read.size,
            length: sent,
            body: Body::File {
                file,
                holds: Holds {
                    download: Some(read),
                    slot,
                },
            },
        })
    }

    /// Whether `who`'s download `id` is of a source not in `hidden`, by
    /// the source recorded when it was prepared. One from before that was
    /// kept is placed now and recorded; one that cannot be placed is held
    /// hidden (fails closed). Not `who`'s, or gone: shown, for the read to
    /// say so.
    async fn download_shown(
        &self,
        who: &Who,
        id: &spoolframe_protocol::DownloadId,
        hidden: &BTreeSet<LibraryId>,
    ) -> bool {
        let downloads = &self.services.downloads;
        let source = match downloads.source(id).await {
            Ok(Some(source)) => source,
            Ok(None) => {
                let Ok(Some(status)) = self.services.downloads.status(&who.principal(), id).await
                else {
                    return true;
                };
                match self.source_of_item(&status.media_id).await {
                    Some(source) => {
                        if let Err(e) = downloads.set_source(id, &source).await {
                            tracing::warn!(error = %e, download = %id, "cannot record a download's source");
                        }
                        source
                    }
                    None => return false,
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, download = %id, "cannot read a download's source");
                return false;
            }
        };
        !hidden.iter().any(|h| h.to_string() == source)
    }

    /// The source item `media_id` (as written) is in, by the whole
    /// catalog; `None` when it cannot be placed now.
    async fn source_of_item(&self, media_id: &MediaId) -> Option<String> {
        let catalog = &self.services.catalog;
        match crate::catalog::scope::whole(
            "a download's source is placed by the whole catalog, hidden or not",
            async { catalog.library_of(media_id).await },
        )
        .await
        {
            Ok(Some(library)) => Some(library.to_string()),
            _ => None,
        }
    }

    /// Record the source of a download just prepared (P9-12), for its
    /// reads to check without the catalog.
    async fn record_download_source(
        &self,
        prepared: &Result<crate::downloads::Prepared, crate::downloads::DownloadError>,
        media_id: &MediaId,
    ) {
        let Ok(prepared) = prepared else {
            return;
        };
        if let Some(source) = self.source_of_item(media_id).await
            && let Err(e) = self
                .services
                .downloads
                .set_source(&prepared.id, &source)
                .await
        {
            tracing::warn!(error = %e, download = %prepared.id, "cannot record a download's source");
        }
    }

    /// Of `who`'s downloads `ids`, those of a source hidden from them
    /// (P9-12), by the source recorded when each was prepared, as a read
    /// of it is ([`Self::download_shown`]): Plex not answering never shows
    /// one hidden as available, and one from before sources were recorded
    /// that cannot be placed now is held hidden. To work served nothing,
    /// every one is.
    async fn hidden_downloads<'a>(
        &self,
        who: &Who,
        ids: impl Iterator<Item = &'a spoolframe_protocol::DownloadId>,
    ) -> HashSet<spoolframe_protocol::DownloadId> {
        use crate::catalog::scope::{Seen, seen_now};
        let hidden = match seen_now() {
            Seen::Everything => return HashSet::new(),
            Seen::Nothing => return ids.cloned().collect(),
            Seen::Without(hidden) => hidden,
        };
        let shown = ids
            .map(|id| async { (!self.download_shown(who, id, &hidden).await).then(|| id.clone()) });
        futures_util::future::join_all(shown)
            .await
            .into_iter()
            .flatten()
            .collect()
    }
}

/// What changed, since `since`, of the music `caller` follows offline
/// (PX-51), of `playlists`: the only part of the services it reads.
async fn music_changes(
    playlists_of: &crate::playlists::Playlists,
    caller: &Caller,
    artists: Vec<MediaId>,
    playlists: Vec<String>,
    liked: bool,
    since: Option<&str>,
) -> Result<(Vec<FollowedChange>, String), DownloadError> {
    use crate::playlists::Followed;
    use spoolframe_protocol::downloads::MAX_FOLLOWED;
    if artists.len() + playlists.len() > MAX_FOLLOWED {
        return Err(DownloadError::Invalid(format!(
            "at most {MAX_FOLLOWED} artists and playlists are asked about at once"
        )));
    }
    let followed: Vec<Followed> = artists
        .into_iter()
        .map(Followed::Artist)
        .chain(playlists.into_iter().map(Followed::Playlist))
        .chain(liked.then_some(Followed::Liked))
        .collect();
    Ok(crate::downloads::followed::changes(playlists_of, &actor(caller), &followed, since).await?)
}

/// `caller` acting with their rights, reaching paired servers' items when
/// their handshake does.
fn actor(caller: &Caller) -> Actor {
    Actor {
        federated: caller.negotiated.federated,
        ..caller.who.actor()
    }
}

/// Where a request about `id` goes when it is a paired server's item: that
/// server, through `federation` (P8-07), for a caller whose handshake
/// reaches it. `None` for this server's own items, served here as ever.
fn origin_of<'f>(
    federation: Option<&'f std::sync::Arc<Federation>>,
    id: &MediaId,
) -> Option<&'f std::sync::Arc<Federation>> {
    federation.filter(|_| id.remote().is_some())
}

/// The caller's capabilities from its handshake, with no display over
/// them; `None` when it gave none.
fn capabilities(caller: &Caller) -> Option<spoolframe_types::ClientCapabilities> {
    caller
        .negotiated
        .capabilities
        .as_ref()
        .map(|caps| caps.with_display(None))
}

/// The class `caller`'s download is made for, and what its device plays
/// when it says: the device `device` names, for a paired server's user
/// (P8-07), else the caller's, as [`offered`] says.
fn download_class(
    caller: &Caller,
    device: Option<&DownloadDevice>,
) -> Result<(DeviceClass, Option<spoolframe_types::ClientCapabilities>), DownloadError> {
    let (Who::Remote(_), Some(device)) = (&caller.who, device) else {
        return Ok((offered(caller.client.platform)?, None));
    };
    let class = offered(device.platform)?;
    Ok((class, device.capabilities.clone()))
}

/// The device a paired server's item is downloaded for (P8-07): the
/// caller's, as its handshake says.
fn device_of(caller: &Caller) -> DownloadDevice {
    DownloadDevice {
        platform: caller.client.platform,
        capabilities: caller.negotiated.capabilities.as_deref().cloned(),
    }
}

/// What a `class` device may download of a track (PX-51): its one audio
/// track, no profiles, and what original quality would be.
fn music_download_options(
    descriptor: &MediaDescriptor,
    class: DeviceClass,
) -> Result<DownloadOptionsInfo, DownloadError> {
    use crate::downloads::music::{MusicQuality, plan};
    use crate::downloads::plan::Decision;
    use spoolframe_protocol::downloads::OriginalDownload;
    let planned = plan(descriptor, class, MusicQuality::Original)
        .map_err(|e| DownloadError::Invalid(e.to_string()))?;
    Ok(DownloadOptionsInfo {
        tracks: descriptor.tracks(),
        preferred: DownloadTracks::Chosen {
            audio: vec![0],
            subtitles: Vec::new(),
        },
        profiles: Vec::new(),
        original: match planned.decision {
            Decision::AsIs => OriginalDownload::AsIs,
            Decision::Remux => OriginalDownload::Remux,
            Decision::Convert { .. } => OriginalDownload::Convert {
                video: false,
                audio: vec![0],
            },
        },
        left_out: Vec::new(),
        // Films and episodes only.
        estimates: Vec::new(),
    })
}

/// What a download of an item is: a film's or an episode's (PX-38), or
/// a track's (PX-51).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Downloadable {
    Film,
    Track,
}

/// Films and episodes are downloaded (PX-38), and tracks (PX-51);
/// nothing else.
fn downloadable(id: &MediaId) -> Result<Downloadable, DownloadError> {
    if crate::watch::tracked(id) {
        return Ok(Downloadable::Film);
    }
    if id.kind() != MediaKind::Track {
        return Err(DownloadError::Invalid(
            "only films, episodes and tracks are downloaded".into(),
        ));
    }
    Ok(Downloadable::Track)
}

/// A film or an episode has add-ons (`spoolframe:download-addons`);
/// nothing else.
fn addon_item(id: &MediaId) -> Result<(), DownloadError> {
    match downloadable(id)? {
        Downloadable::Film => Ok(()),
        Downloadable::Track => Err(DownloadError::Invalid(
            "only films and episodes have download add-ons".into(),
        )),
    }
}

/// What a device is told of a download just prepared, as `class`'s.
fn prepared_info(
    prepared: Result<crate::downloads::Prepared, crate::downloads::DownloadError>,
    class: DeviceClass,
) -> Result<DownloadInfo, DownloadError> {
    let prepared = prepared?;
    Ok(download_info(
        prepared.id.into_string(),
        &prepared.state,
        Some(class),
        Some(prepared.carried),
        prepared.expected_size,
    ))
}

/// A download on the wire (PX-38), with the size it is expected to be
/// when just prepared.
fn download_info(
    id: String,
    state: &crate::downloads::DownloadState,
    class: Option<DeviceClass>,
    carried: Option<crate::downloads::Carried>,
    expected_size: Option<u64>,
) -> DownloadInfo {
    use spoolframe_protocol::downloads::{DownloadFile, FileTracks};
    DownloadInfo {
        id: id.into(),
        state: state.to_wire(),
        file: class.zip(carried).map(|(class, carried)| DownloadFile {
            container: carried.container.unwrap_or_else(|| class.container()),
            tracks: FileTracks {
                audio: carried.audio,
                subtitles: carried.subtitles,
            },
        }),
        expected_size,
        no_longer_available: false,
    }
}

/// A download of a source no longer shared with its user (P9-12), as a
/// paired server's no longer shared is (P8-07): one made stays `Ready`,
/// marked so, for the device to keep; one not made failed.
fn no_longer_shared(info: &mut DownloadInfo) {
    use spoolframe_protocol::downloads::{DownloadFailure, DownloadState};
    match info.state {
        DownloadState::Ready { .. } => info.no_longer_available = true,
        _ => {
            info.state = DownloadState::Failed {
                reason: "it is no longer shared with you".into(),
                cause: DownloadFailure::NoLongerAvailable,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_protocol::downloads::{Followed, FollowedTracks, MAX_FOLLOWED};

    use super::*;
    use crate::assets::tests::harness;

    /// A platform with no downloads is told so, by name.
    #[test]
    fn a_platform_without_downloads_is_not_offered_them() {
        let refused = offered(Platform::Tvos).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "downloads on tvos: only an iPhone, iPad, Mac or Linux client downloads"
        );
    }

    /// More artists and playlists than one ask may follow are refused
    /// before any is looked up.
    #[tokio::test]
    async fn music_changes_refuse_more_than_may_be_followed_at_once() {
        crate::catalog::scope::as_person(async {
            let (playlists, caller, _dir) = harness("music-too-many").await;
            let playlists_asked = (0..=MAX_FOLLOWED).map(|n| n.to_string()).collect();
            let refused = music_changes(
                &playlists,
                &caller,
                Vec::new(),
                playlists_asked,
                false,
                None,
            )
            .await;
            assert!(matches!(refused, Err(DownloadError::Invalid(_))));
        })
        .await;
    }

    /// Liked tracks followed offline: their tracks at first, then, asked
    /// again with the cursor given, unchanged.
    #[tokio::test]
    async fn music_changes_tell_liked_tracks_then_unchanged_by_the_cursor() {
        crate::catalog::scope::as_person(async {
            let (playlists, caller, _dir) = harness("music-liked").await;
            let (first, cursor) =
                music_changes(&playlists, &caller, Vec::new(), Vec::new(), true, None)
                    .await
                    .unwrap();
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].followed, Followed::Liked);
            assert!(matches!(first[0].tracks, FollowedTracks::Tracks { .. }));
            let (again, _) = music_changes(
                &playlists,
                &caller,
                Vec::new(),
                Vec::new(),
                true,
                Some(&cursor),
            )
            .await
            .unwrap();
            assert_eq!(again[0].tracks, FollowedTracks::Unchanged);
        })
        .await;
    }
}
