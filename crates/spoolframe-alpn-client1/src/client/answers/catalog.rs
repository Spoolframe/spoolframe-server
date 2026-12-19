//! The catalog's answers: browsing, playlists, watch state, track
//! preferences and subtitles' timing.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Catalog`] one, in `cx`.
    pub(in crate::client) async fn answer_catalog(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx {
            connection,
            state,
            hello,
            caller,
            ..
        } = cx;
        let catalog_service = self.services.catalog_service();
        match request {
            Request::Libraries => catalog_service
                .libraries(&caller)
                .await
                .map(|libraries| Reply::Libraries { libraries })
                .map_err(catalog_service_error),
            Request::Items {
                library,
                offset,
                limit,
                sort,
                filter,
            } => catalog_service
                .items(&caller, library, offset, limit, sort, filter)
                .await
                .map(items_reply)
                .map_err(catalog_service_error),
            Request::ItemFilterValues { library, scope } => catalog_service
                .item_filter_values(&caller, library, scope)
                .await
                .map(|values| Reply::ItemFilterValues { values })
                .map_err(catalog_service_error),
            Request::NextEpisode {
                item,
                mode,
                specials,
            } => catalog_service
                .next_episode(&caller, item, mode, specials)
                .await
                .map(|item| Reply::NextEpisode { item })
                .map_err(catalog_service_error),
            Request::ShowNext { show } => catalog_service
                .show_next(&caller, show)
                .await
                .map(|item| Reply::NextEpisode { item })
                .map_err(catalog_service_error),
            Request::EpisodeOrder { show } => catalog_service
                .episode_order(&caller, show)
                .await
                .map(|order| Reply::EpisodeOrder { order })
                .map_err(catalog_service_error),
            Request::ShowEpisodes { show } => catalog_service
                .show_episodes(&caller, show)
                .await
                .map(Reply::ShowEpisodes)
                .map_err(catalog_service_error),
            Request::SetEpisodeOrder { show, order } => catalog_service
                .set_episode_order(&caller, show, order)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::Item { id } => {
                // A film or episode whose details are open may be played
                // next: its subtitles read ahead for this device, from
                // when it is found, whatever else its details then need.
                // Every ahead job off: not even the caps resolved. Called
                // in the request's scope, which the work it spawns carries.
                let read_ahead = |item: &spoolframe_types::Item| {
                    if !(matches!(id.kind(), MediaKind::Movie | MediaKind::Episode)
                        && id.remote().is_none()
                        && self.services.next_up.on())
                    {
                        return;
                    }
                    let link = context::Link::reading(state);
                    self.services.vod().read_ahead_details(
                        &caller,
                        &link,
                        id.clone(),
                        crate::tracks::scope_of(item),
                    );
                };
                let details = catalog_service
                    .item(&caller, id.clone(), read_ahead)
                    .await
                    .map_err(catalog_service_error)?;
                Ok(Reply::Item {
                    item: details.item,
                    children: details.children,
                    markers: details.markers,
                    playlists: details.playlists,
                    liked: details.liked,
                    liked_children: details.liked_children,
                    copies: details.copies,
                    show_type: details.show_type,
                })
            }
            Request::ListPlaylists => catalog_service
                .list_playlists(&caller)
                .await
                .map(|(playlists, pin_notes)| Reply::Playlists {
                    playlists,
                    pin_notes,
                })
                .map_err(catalog_service_error),
            Request::GetPlaylist { id, offset, limit } => catalog_service
                .playlist(&caller, id.as_str(), offset, limit)
                .await
                .map(Reply::Playlist)
                .map_err(catalog_service_error),
            Request::CreatePlaylist {
                name,
                kinds,
                visibility,
            } => catalog_service
                .create_playlist(&caller, &name, kinds, visibility)
                .await
                .map(Reply::PlaylistInfo)
                .map_err(catalog_service_error),
            Request::UpdatePlaylist {
                id,
                name,
                kinds,
                visibility,
            } => catalog_service
                .update_playlist(
                    &caller,
                    id.as_str(),
                    crate::playlists::PlaylistUpdate {
                        name,
                        kinds,
                        visibility,
                    },
                )
                .await
                .map(Reply::PlaylistInfo)
                .map_err(catalog_service_error),
            Request::EditPlaylist {
                id,
                revision,
                edits,
            } => catalog_service
                .edit_playlist(&caller, id.as_str(), revision, edits)
                .await
                .map(|(revision, added)| Reply::PlaylistEdited {
                    revision,
                    added: Some(added),
                })
                .map_err(catalog_service_error),
            Request::RemovePlaylistArt { id } => catalog_service
                .remove_playlist_art(&caller, id.as_str())
                .await
                .map(Reply::PlaylistInfo)
                .map_err(catalog_service_error),
            Request::DeletePlaylist { id } => catalog_service
                .delete_playlist(&caller, id.as_str())
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::PinPlaylist { id, position } => catalog_service
                .pin_playlist(&caller, id.as_str(), position)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::UnpinPlaylist { id } => catalog_service
                .unpin_playlist(&caller, id.as_str())
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::PlayPlaylist {
                id,
                from,
                shuffle,
                repeat,
                skip_watched,
            } => catalog_service
                .play_playlist(
                    &caller,
                    id.as_str(),
                    from,
                    spoolframe_protocol::playlists::PlaySettings {
                        shuffle,
                        repeat,
                        skip_watched,
                    },
                )
                .await
                .map(playing)
                .map_err(catalog_service_error),
            Request::NextInPlaylist { id, after } => catalog_service
                .next_in_playlist(&caller, id.as_str(), after)
                .await
                .map(playing)
                .map_err(catalog_service_error),
            Request::UpcomingInPlaylist { id, limit } => catalog_service
                .upcoming_in_playlist(&caller, id.as_str(), limit)
                .await
                .map(|entries| Reply::PlaylistUpcoming { entries })
                .map_err(catalog_service_error),
            Request::SetPlaylistSettings {
                id,
                shuffle,
                repeat,
                skip_watched,
            } => catalog_service
                .set_playlist_settings(
                    &caller,
                    id.as_str(),
                    spoolframe_protocol::playlists::PlaySettings {
                        shuffle,
                        repeat,
                        skip_watched,
                    },
                )
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::ImportPlexPlaylists { dry_run } => catalog_service
                .import_plex_playlists(&caller, dry_run)
                .await
                .map(Reply::PlexImport)
                .map_err(catalog_service_error),
            Request::DismissPinNotes => catalog_service
                .dismiss_pin_notes(&caller)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::Like { items } => catalog_service
                .like(&caller, &items)
                .await
                .map(Reply::PlaylistInfo)
                .map_err(catalog_service_error),
            Request::Unlike { items } => catalog_service
                .unlike(&caller, &items)
                .await
                .map(Reply::PlaylistInfo)
                .map_err(catalog_service_error),
            Request::ListShareCandidates {
                id,
                query,
                offset,
                limit,
            } => catalog_service
                .share_candidates(&caller, id.as_str(), &query, offset, limit)
                .await
                .map(Reply::ShareCandidates)
                .map_err(catalog_service_error),
            Request::Search(search) => catalog_service
                .search(&caller, search)
                .await
                .map(|searched| match searched {
                    Searched::Results(results) => Reply::Search(results),
                    Searched::Hits(hits) => Reply::SearchHits(hits),
                })
                .map_err(catalog_service_error),
            Request::SetPlayFrom { title, from } => catalog_service
                .set_play_from(&caller, title, from)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::RecentlyPlayed {
                kinds,
                offset,
                limit,
            } => catalog_service
                .recently_played(&caller, kinds, offset, limit)
                .await
                .map(items_reply)
                .map_err(catalog_service_error),
            Request::PersonItems {
                person,
                offset,
                limit,
            } => catalog_service
                .person_items(&caller, person, offset, limit)
                .await
                .map(items_reply)
                .map_err(catalog_service_error),
            // Experimental (P8-03): a paired server's item plays from
            // there, and its progress comes here, to the user's home.
            Request::UpdateWatchProgress { id, position_ms } => {
                let played = catalog_service
                    .update_watch_progress(&caller, id, position_ms)
                    .await
                    .map_err(catalog_service_error)?;
                if let Some(played) = played {
                    self.plays.remote_progressed(
                        &played,
                        Duration::from_millis(position_ms),
                        spoolframe_protocol::EndpointKey::from_bytes(
                            *connection.remote_id().as_bytes(),
                        ),
                        hello.device_name.clone(),
                    );
                }
                Ok(Reply::Done)
            }
            // Feature `spoolframe:save-position`: a playback's last report
            // and its stop, for one the server ended, with no playback
            // started to take them. Run in the person's scope as every
            // request is: an item they may not see is `NotFound`.
            Request::SavePosition {
                id,
                position_ms,
                ago_ms,
            } => {
                let saved = catalog_service
                    .save_position(&caller, id, position_ms, ago_ms.unwrap_or(0))
                    .await
                    .map_err(catalog_service_error)?;
                match saved {
                    // A paired server's item's save, written: its play's
                    // word, as its report was; but none opens for a play
                    // this server's start closed (`Plays::remote_saved`).
                    Some(saved) if saved.written => self.plays.remote_saved(
                        &saved.played,
                        saved.position,
                        spoolframe_protocol::EndpointKey::from_bytes(
                            *connection.remote_id().as_bytes(),
                        ),
                        hello.device_name.clone(),
                    ),
                    // Kept older: an open play goes on (a paused playback's
                    // minute save, FD-110); none opens.
                    Some(saved) => self.plays.remote_kept(&saved.played),
                    None => {}
                }
                Ok(Reply::Done)
            }
            Request::MarkWatched { id } => catalog_service
                .mark(&caller, id, true)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::MarkUnwatched { id } => catalog_service
                .mark(&caller, id, false)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::SetServerRow { server_id, shown } => catalog_service
                .set_server_row(&caller, server_id, shown)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::HideFromContinueWatching { id } => catalog_service
                .hide_from_continue_watching(&caller, id, true)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::UnhideFromContinueWatching { id } => catalog_service
                .hide_from_continue_watching(&caller, id, false)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::HideShowFromNextUp { show } => catalog_service
                .hide_show_from_next_up(&caller, show, true)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::UnhideShowFromNextUp { show } => catalog_service
                .hide_show_from_next_up(&caller, show, false)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::BlockShowFromNextUp { show } => catalog_service
                .block_show_from_next_up(&caller, show, true)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::UnblockShowFromNextUp { show } => catalog_service
                .block_show_from_next_up(&caller, show, false)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::ShowsBlockedFromNextUp => catalog_service
                .shows_blocked_from_next_up(&caller)
                .await
                .map(|shows| Reply::ShowsBlockedFromNextUp { shows })
                .map_err(catalog_service_error),
            Request::Home => catalog_service
                .home(&caller)
                .await
                .map(Reply::Home)
                .map_err(catalog_service_error),
            Request::Tracks { id } => catalog_service
                .tracks(&caller, id)
                .await
                .map(Reply::Tracks)
                .map_err(catalog_service_error),
            // A paired server's item: its server searches and keeps the
            // file, as it plans the play (P8-07).
            Request::SearchSubtitles { id, language } => catalog_service
                .search_subtitles(&caller, id, language)
                .await
                .map(Reply::SubtitleResults)
                .map_err(catalog_service_error),
            Request::DownloadSubtitle { id, result } => catalog_service
                .download_subtitle(&caller, id, result)
                .await
                .map(Reply::SubtitleDownloaded)
                .map_err(catalog_service_error),
            Request::RemoveSubtitleDownload { id, download } => catalog_service
                .remove_subtitle_download(&caller, id, download)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::SyncSubtitle { id, track } => catalog_service
                .sync_subtitle(&caller, id, track)
                .await
                .map(Reply::SubtitleTiming)
                .map_err(catalog_service_error),
            Request::UseOriginalSubtitleTiming { id, track } => catalog_service
                .use_original_subtitle_timing(&caller, id, track)
                .await
                .map(Reply::SubtitleTiming)
                .map_err(catalog_service_error),
            Request::SetSubtitleOffset {
                id,
                track,
                offset_ms,
            } => catalog_service
                .set_subtitle_offset(&caller, id, track, offset_ms)
                .await
                .map(Reply::SubtitleTiming)
                .map_err(catalog_service_error),
            Request::GetPreviews { id } => self
                .services
                .assets()
                .previews(&id)
                .await
                .map(Reply::Previews)
                .map_err(asset_error),
            Request::GetTrackPreferences => catalog_service
                .track_preferences(&caller)
                .await
                .map(Reply::TrackPreferences)
                .map_err(catalog_service_error),
            Request::SetTrackPreferences { preferences } => catalog_service
                .set_track_preferences(&caller, &preferences)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::RecentlyPlayedRow { limit } => catalog_service
                .recently_played_row(&caller, limit)
                .await
                .map(|cards| Reply::RecentlyPlayedRow { cards })
                .map_err(catalog_service_error),
            Request::RecentlyPlayedPreferences => catalog_service
                .recently_played_preferences(&caller)
                .await
                .map(|preferences| Reply::RecentlyPlayedPreferences { preferences })
                .map_err(catalog_service_error),
            Request::SetRecentlyPlayedPreferences { preferences } => catalog_service
                .set_recently_played_preferences(&caller, &preferences)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::FlushCatalog { target } => catalog_service
                .flush(&caller, &target)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::SetTrackOverride { id, selection } => catalog_service
                .set_track_override(&caller, id, selection)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            Request::ClearTrackOverride { id } => catalog_service
                .clear_track_override(&caller, id)
                .await
                .map(|()| Reply::Done)
                .map_err(catalog_service_error),
            _ => not_answered_after_sign_in(),
        }
    }

    /// `SetPlaylistArt` (PX-53): who may, and how large, are checked
    /// before the picture is read off the stream; then it is read, within
    /// the stall limit, and decoded and kept. The cover's id.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::client) async fn set_playlist_art(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &Hello,
        session: SessionId,
        id: &str,
        length: u64,
        mut recv: RecvStream,
    ) -> Result<ArtworkId, Error> {
        let (session, who) = self
            .authenticate_unrestricted(connection, state, Some(session))
            .await?;
        state.locks.lock().use_session(&session)?;
        // Unlocked: the check just above let it in.
        let caller = self.caller(connection, state, hello, (&session, &who), true);
        // Who may, and how large, checked; a turn taken before the picture
        // is read, held until it is kept: how many pictures are held at
        // once is bounded, however many streams carry them.
        let upload = self
            .services
            .assets()
            .begin_art_upload(&caller, id, length)
            .await
            .map_err(asset_error)?;
        let stall = self.connections.admission().stalled_read;
        // Held as it arrives: one that says 20 MB and sends little holds
        // little.
        let mut bytes = Vec::new();
        let mut chunk = vec![0; 64 << 10];
        while (bytes.len() as u64) < length {
            let want = ((length - bytes.len() as u64) as usize).min(chunk.len());
            let read = tokio::time::timeout(
                stall,
                tokio::io::AsyncReadExt::read(&mut recv, &mut chunk[..want]),
            )
            .await
            .map_err(|_| Error::Malformed {
                message: "the picture stopped arriving".into(),
            })?
            .map_err(|e| Error::Malformed {
                message: format!("the picture could not be read: {e}"),
            })?;
            if read == 0 {
                return Err(Error::Malformed {
                    message: format!(
                        "the stream ended {} bytes into a picture of {length}",
                        bytes.len()
                    ),
                });
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        let summary = upload.finish(&bytes).await.map_err(asset_error)?;
        summary.artwork.ok_or(Error::Internal)
    }

    pub(in crate::client) async fn find_artwork(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &Hello,
        request: ArtworkRequest,
    ) -> Result<Artwork, Error> {
        // A session a one-time password opened may only choose a new
        // password: no image, preview sheets included, as no other
        // content either.
        let (session, who) = self
            .authenticate_unrestricted(connection, state, Some(request.session.clone()))
            .await?;
        state.locks.lock().use_session(&session)?;
        // Unlocked: the check just above let it in.
        let caller = self.caller(connection, state, hello, (&session, &who), true);
        self.services
            .assets()
            .artwork(&caller, request)
            .await
            .map_err(asset_error)
    }

    /// What is known of the faces in backdrop `id`, for a connection that
    /// named `smart-crop` (PX-64).
    pub(in crate::client) async fn faces_for(
        &self,
        hello: &Hello,
        id: &ArtworkId,
    ) -> Option<Vec<spoolframe_protocol::ArtworkFace>> {
        let named = hello
            .experimental
            .iter()
            .any(|n| n == spoolframe_protocol::experimental::SMART_CROP);
        if !named {
            return None;
        }
        self.services.assets().faces(id).await
    }
}
