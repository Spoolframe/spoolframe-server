//! Downloads' answers: what may be downloaded, preparing and reading it,
//! and what a device kept offline synced back.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Downloads`] one, in `cx`.
    pub(in crate::client) async fn answer_downloads(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx { caller, .. } = cx;
        let download = self.services.download();
        match request {
            // P8-07: a paired server's item is planned and made there, for
            // this device; this server keeps the record.
            Request::DownloadOptions { id, device } => download
                .options(&caller, &id, device.as_ref())
                .await
                .map(Reply::DownloadOptions)
                .map_err(download_service_error),
            Request::PrepareDownload {
                id,
                source,
                tracks,
                device,
            } => download
                .prepare(&caller, &id, source, tracks, device.as_ref())
                .await
                .map(Reply::Download)
                .map_err(download_service_error),
            Request::DownloadAddonOptions { id } => download
                .addon_options(&caller, &id)
                .await
                .map(Reply::DownloadAddonOptions)
                .map_err(download_service_error),
            Request::ReadTrackSubtitle {
                id,
                subtitle,
                offset,
                version,
            } => download
                .read_track_subtitle(&caller, &id, subtitle, offset, version)
                .await
                .map(|(bytes, total, version)| Reply::SubtitleChunk {
                    format: SubtitleFormat::WebVtt,
                    bytes,
                    total,
                    version,
                })
                .map_err(download_service_error),
            Request::PrepareAudioAddon { id, audio } => download
                .prepare_audio_addon(&caller, &id, audio)
                .await
                .map(Reply::Download)
                .map_err(download_service_error),
            Request::DownloadStatus { ids } => download
                .statuses(&caller, ids)
                .await
                .map(|statuses| Reply::Downloads {
                    downloads: statuses.downloads,
                    gone: statuses.gone.into_iter().collect(),
                })
                .map_err(download_service_error),
            Request::CancelDownload { id } => download
                .cancel(&caller, id.as_str())
                .await
                .map(|()| Reply::Done)
                .map_err(download_service_error),
            Request::SyncOfflineWatch {
                device_now,
                entries,
            } => download
                .sync_offline_watch(&caller, device_now, entries)
                .await
                .map(|synced| Reply::OfflineWatchSynced {
                    outcomes: synced.into_iter().map(Into::into).collect(),
                })
                .map_err(download_service_error),
            Request::MusicDownloadChanges {
                artists,
                playlists,
                liked,
                since,
            } => download
                .music_changes(&caller, artists, playlists, liked, since.as_deref())
                .await
                .map(|(changes, cursor)| Reply::MusicDownloadChanges { changes, cursor })
                .map_err(download_service_error),
            Request::SyncOfflinePlays {
                device_now,
                plays,
                liked,
            } => download
                .sync_offline_plays(&caller, device_now, plays, liked)
                .await
                .map(|(plays, liked)| Reply::OfflinePlaysSynced {
                    plays: plays.into_iter().map(Into::into).collect(),
                    liked: liked.into_iter().map(Into::into).collect(),
                })
                .map_err(download_service_error),
            _ => not_answered_after_sign_in(),
        }
    }
}
