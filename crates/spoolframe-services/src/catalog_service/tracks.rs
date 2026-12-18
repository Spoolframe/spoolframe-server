//! An item's tracks: what it has, who asks's preferences and overrides,
//! subtitles searched for and downloaded (PX-02) and their timing (PX-03).

use std::sync::Arc;

use spoolframe_protocol::{Selection, TrackPreferencesInfo};
use spoolframe_types::{
    MediaId, MediaTracks, SubtitleDownloaded, SubtitleSearch, SubtitleTiming, TrackPreferences,
};

use super::{CatalogService, CatalogServiceError, scoped};
use crate::context::Caller;
use crate::federation::Federation;
use crate::tracks::TrackOverride;

impl CatalogService<'_> {
    /// Item `id`'s tracks.
    pub async fn tracks(
        &self,
        caller: &Caller,
        id: MediaId,
    ) -> Result<MediaTracks, CatalogServiceError> {
        scoped(caller, "tracks", async {
            let media = self.services.media();
            let (_, descriptor) = media.describe(&id).await?;
            Ok(media.item_tracks(&id, &descriptor, &caller.who).await?)
        })
        .await
    }

    /// Subtitles for `id` a site has, in `language`. A paired server's
    /// item: its server searches, as it plans the play (P8-07).
    pub async fn search_subtitles(
        &self,
        caller: &Caller,
        id: MediaId,
        language: Option<String>,
    ) -> Result<SubtitleSearch, CatalogServiceError> {
        scoped(caller, "search_subtitles", async {
            if let Some(federation) = self.origin_of(caller, &id) {
                return federation
                    .search_subtitles_of(&caller.who, &id, language.as_deref())
                    .await
                    .map_err(CatalogServiceError::Remote);
            }
            Ok(self
                .services
                .subtitle_downloads
                .search(&id, language.as_deref(), &caller.who.actor())
                .await?)
        })
        .await
    }

    /// Search result `result` downloaded and kept beside `id`. A paired
    /// server's item: its server keeps the file (P8-07).
    pub async fn download_subtitle(
        &self,
        caller: &Caller,
        id: MediaId,
        result: String,
    ) -> Result<SubtitleDownloaded, CatalogServiceError> {
        scoped(caller, "download_subtitle", async {
            if let Some(federation) = self.origin_of(caller, &id) {
                return federation
                    .download_subtitle_of(&caller.who, &id, &result)
                    .await
                    .map_err(CatalogServiceError::Remote);
            }
            let who = &caller.who;
            let asker = crate::subtitle_downloads::Asker {
                actor: who.actor(),
                name: who.display_name().to_owned(),
            };
            Ok(self
                .services
                .subtitle_downloads
                .download(&id, &result, &asker)
                .await?)
        })
        .await
    }

    /// Downloaded subtitle `download` of `id` removed.
    pub async fn remove_subtitle_download(
        &self,
        caller: &Caller,
        id: MediaId,
        download: spoolframe_protocol::SubtitleDownloadId,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "remove_subtitle_download", async {
            if let Some(federation) = self.origin_of(caller, &id) {
                return federation
                    .remove_subtitle_download_of(&caller.who, &id, &download)
                    .await
                    .map_err(CatalogServiceError::Remote);
            }
            Ok(self
                .services
                .subtitle_downloads
                .remove(&id, &download, &caller.who.actor())
                .await?)
        })
        .await
    }

    /// Subtitle `track` of `id` synced to its audio.
    pub async fn sync_subtitle(
        &self,
        caller: &Caller,
        id: MediaId,
        track: u32,
    ) -> Result<SubtitleTiming, CatalogServiceError> {
        scoped(caller, "sync_subtitle", async {
            let track = self.subtitle_track(&id, track).await?;
            Ok(self.services.subtitle_timings.sync(track).await?)
        })
        .await
    }

    /// Subtitle `track` of `id` back to the timing it came with.
    pub async fn use_original_subtitle_timing(
        &self,
        caller: &Caller,
        id: MediaId,
        track: u32,
    ) -> Result<SubtitleTiming, CatalogServiceError> {
        scoped(caller, "use_original_subtitle_timing", async {
            let track = self.subtitle_track(&id, track).await?;
            Ok(self.services.subtitle_timings.use_original(track).await?)
        })
        .await
    }

    /// Subtitle `track` of `id` moved by `offset_ms`.
    pub async fn set_subtitle_offset(
        &self,
        caller: &Caller,
        id: MediaId,
        track: u32,
        offset_ms: i64,
    ) -> Result<SubtitleTiming, CatalogServiceError> {
        scoped(caller, "set_subtitle_offset", async {
            let track = self.subtitle_track(&id, track).await?;
            let who = &caller.who;
            Ok(self
                .services
                .subtitle_timings
                .set_offset(
                    track,
                    offset_ms,
                    &caller.principal().to_string(),
                    who.display_name(),
                )
                .await?)
        })
        .await
    }

    /// Who asks's track preferences, with what they mean on this server.
    pub async fn track_preferences(
        &self,
        caller: &Caller,
    ) -> Result<TrackPreferencesInfo, CatalogServiceError> {
        scoped(caller, "track_preferences", async {
            let preferences = self
                .services
                .auth
                .store()
                .track_preferences(caller.principal())
                .await?;
            let subtitles = &self.services.subtitles;
            let ocr_offered = !subtitles.ocr().languages().is_empty();
            Ok(TrackPreferencesInfo {
                bitmap_in_effect: Some(if ocr_offered {
                    subtitles.preference(preferences.subtitles.bitmap)
                } else {
                    spoolframe_types::BitmapPreference::Pictures
                }),
                preferences,
                ocr_offered,
            })
        })
        .await
    }

    pub async fn set_track_preferences(
        &self,
        caller: &Caller,
        preferences: &TrackPreferences,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_track_preferences", async {
            Ok(self
                .services
                .auth
                .store()
                .set_track_preferences(caller.principal(), preferences)
                .await?)
        })
        .await
    }

    /// `selection` kept as who asks's pick for `id`, and an episode's
    /// for the rest of its show.
    pub async fn set_track_override(
        &self,
        caller: &Caller,
        id: MediaId,
        selection: Selection,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_track_override", async {
            let media = self.services.media();
            let (_, descriptor) = media.describe(&id).await?;
            let override_ = TrackOverride::from_selection(&descriptor.tracks(), selection);
            let scope = media.override_scope(&id).await?;
            Ok(self
                .services
                .auth
                .store()
                .set_track_override(caller.principal(), &scope, &override_)
                .await?)
        })
        .await
    }

    pub async fn clear_track_override(
        &self,
        caller: &Caller,
        id: MediaId,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "clear_track_override", async {
            let scope = self.services.media().override_scope(&id).await?;
            Ok(self
                .services
                .auth
                .store()
                .clear_track_override(caller.principal(), &scope)
                .await?)
        })
        .await
    }

    /// Where a request about `id` goes when it is a paired server's item:
    /// that server (P8-07), for a caller federation reaches. `None` for
    /// this server's own items, served here as ever.
    fn origin_of(&self, caller: &Caller, id: &MediaId) -> Option<&Arc<Federation>> {
        self.federation(caller).filter(|_| id.remote().is_some())
    }

    /// Subtitle `track` of item `id`, to retime (PX-03).
    async fn subtitle_track(
        &self,
        id: &MediaId,
        track: u32,
    ) -> Result<crate::subtitle_sync::TrackRef, CatalogServiceError> {
        let (media, descriptor) = self.services.media().describe(id).await?;
        Ok(crate::subtitle_sync::TrackRef {
            id: id.clone(),
            media,
            descriptor,
            index: track,
        })
    }
}
