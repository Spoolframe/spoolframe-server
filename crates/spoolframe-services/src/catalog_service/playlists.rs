//! Playlists (PX-40), their pins, likes (PX-43), sharing and the Plex
//! import: each the playlists engine's call, as who asks.

use spoolframe_protocol::playlists::{
    EntryId, PinNote, PlaySettings, PlaylistEdit, PlaylistEntry, PlaylistNext, PlaylistPage,
    PlaylistSummary, PlexImport, ShareCandidatePage,
};
use spoolframe_types::MediaId;

use super::{CatalogService, CatalogServiceError, scoped};
use crate::context::Caller;
use crate::playlists::PlaylistUpdate;

impl CatalogService<'_> {
    /// The playlists who asks sees, and the notes of pins they lost.
    pub async fn list_playlists(
        &self,
        caller: &Caller,
    ) -> Result<(Vec<PlaylistSummary>, Vec<PinNote>), CatalogServiceError> {
        scoped(caller, "list_playlists", async {
            Ok(self.services.playlists.list(&self.actor(caller)).await?)
        })
        .await
    }

    /// A page of playlist `id`.
    pub async fn playlist(
        &self,
        caller: &Caller,
        id: &str,
        offset: u32,
        limit: u32,
    ) -> Result<PlaylistPage, CatalogServiceError> {
        scoped(caller, "playlist", async {
            Ok(self
                .services
                .playlists
                .get(&self.actor(caller), id, offset, limit)
                .await?)
        })
        .await
    }

    pub async fn create_playlist(
        &self,
        caller: &Caller,
        name: &str,
        kinds: spoolframe_protocol::playlists::Kinds,
        visibility: spoolframe_protocol::playlists::Visibility,
    ) -> Result<PlaylistSummary, CatalogServiceError> {
        scoped(caller, "create_playlist", async {
            Ok(self
                .services
                .playlists
                .create(&self.actor(caller), name, kinds, visibility)
                .await?)
        })
        .await
    }

    pub async fn update_playlist(
        &self,
        caller: &Caller,
        id: &str,
        update: PlaylistUpdate,
    ) -> Result<PlaylistSummary, CatalogServiceError> {
        scoped(caller, "update_playlist", async {
            Ok(self
                .services
                .playlists
                .update(&self.actor(caller), id, update)
                .await?)
        })
        .await
    }

    /// `edits` to playlist `id` at `revision`: its revision after, and the
    /// entries added.
    pub async fn edit_playlist(
        &self,
        caller: &Caller,
        id: &str,
        revision: u64,
        edits: Vec<PlaylistEdit>,
    ) -> Result<(u64, Vec<EntryId>), CatalogServiceError> {
        scoped(caller, "edit_playlist", async {
            Ok(self
                .services
                .playlists
                .edit(&self.actor(caller), id, revision, edits)
                .await?)
        })
        .await
    }

    pub async fn remove_playlist_art(
        &self,
        caller: &Caller,
        id: &str,
    ) -> Result<PlaylistSummary, CatalogServiceError> {
        scoped(caller, "remove_playlist_art", async {
            Ok(self
                .services
                .playlists
                .remove_art(&self.actor(caller), id)
                .await?)
        })
        .await
    }

    pub async fn delete_playlist(
        &self,
        caller: &Caller,
        id: &str,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "delete_playlist", async {
            Ok(self
                .services
                .playlists
                .delete(&self.actor(caller), id)
                .await?)
        })
        .await
    }

    pub async fn pin_playlist(
        &self,
        caller: &Caller,
        id: &str,
        position: u32,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "pin_playlist", async {
            Ok(self
                .services
                .playlists
                .pin(&self.actor(caller), id, position)
                .await?)
        })
        .await
    }

    pub async fn unpin_playlist(
        &self,
        caller: &Caller,
        id: &str,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "unpin_playlist", async {
            Ok(self
                .services
                .playlists
                .unpin(&self.actor(caller), id)
                .await?)
        })
        .await
    }

    /// Play playlist `id` from entry `from` (or its start): what plays
    /// first, none when nothing is left.
    pub async fn play_playlist(
        &self,
        caller: &Caller,
        id: &str,
        from: Option<EntryId>,
        settings: PlaySettings,
    ) -> Result<Option<PlaylistNext>, CatalogServiceError> {
        scoped(caller, "play_playlist", async {
            Ok(self
                .services
                .playlists
                .play(&self.actor(caller), id, from, settings)
                .await?)
        })
        .await
    }

    /// What plays after entry `after` of playlist `id`.
    pub async fn next_in_playlist(
        &self,
        caller: &Caller,
        id: &str,
        after: EntryId,
    ) -> Result<Option<PlaylistNext>, CatalogServiceError> {
        scoped(caller, "next_in_playlist", async {
            Ok(self
                .services
                .playlists
                .next(&self.actor(caller), id, after)
                .await?)
        })
        .await
    }

    pub async fn upcoming_in_playlist(
        &self,
        caller: &Caller,
        id: &str,
        limit: u32,
    ) -> Result<Vec<PlaylistEntry>, CatalogServiceError> {
        scoped(caller, "upcoming_in_playlist", async {
            Ok(self
                .services
                .playlists
                .upcoming(&self.actor(caller), id, limit)
                .await?)
        })
        .await
    }

    pub async fn set_playlist_settings(
        &self,
        caller: &Caller,
        id: &str,
        settings: PlaySettings,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_playlist_settings", async {
            Ok(self
                .services
                .playlists
                .set_settings(&self.actor(caller), id, settings)
                .await?)
        })
        .await
    }

    /// The linked Plex account's playlists brought over, or with
    /// `dry_run` what would be. Only an account of this server's has one.
    pub async fn import_plex_playlists(
        &self,
        caller: &Caller,
        dry_run: bool,
    ) -> Result<PlexImport, CatalogServiceError> {
        scoped(caller, "import_plex_playlists", async {
            let user = caller
                .who
                .local()
                .ok_or(CatalogServiceError::NotForPortableUsers)?;
            let Some(sync) = &self.services.plex_sync else {
                return Err(CatalogServiceError::NotFound(
                    "a linked Plex account".into(),
                ));
            };
            Ok(crate::playlists::plex_import::import(
                &self.services.playlists,
                sync,
                &self.actor(caller),
                user.user,
                dry_run,
            )
            .await?)
        })
        .await
    }

    pub async fn dismiss_pin_notes(&self, caller: &Caller) -> Result<(), CatalogServiceError> {
        scoped(caller, "dismiss_pin_notes", async {
            Ok(self
                .services
                .playlists
                .dismiss_pin_notes(&self.actor(caller))
                .await?)
        })
        .await
    }

    /// Like `items` (PX-43): the Liked playlist as it is now.
    pub async fn like(
        &self,
        caller: &Caller,
        items: &[MediaId],
    ) -> Result<PlaylistSummary, CatalogServiceError> {
        scoped(caller, "like", async {
            Ok(self
                .services
                .playlists
                .like(&self.actor(caller), items)
                .await?)
        })
        .await
    }

    pub async fn unlike(
        &self,
        caller: &Caller,
        items: &[MediaId],
    ) -> Result<PlaylistSummary, CatalogServiceError> {
        scoped(caller, "unlike", async {
            Ok(self
                .services
                .playlists
                .unlike(&self.actor(caller), items)
                .await?)
        })
        .await
    }

    /// Who playlist `id` may be shared with, a page of those `query`
    /// matches.
    pub async fn share_candidates(
        &self,
        caller: &Caller,
        id: &str,
        query: &str,
        offset: u32,
        limit: u32,
    ) -> Result<ShareCandidatePage, CatalogServiceError> {
        scoped(caller, "share_candidates", async {
            Ok(self
                .services
                .playlists
                .share_candidates(&self.actor(caller), id, query, offset, limit)
                .await?)
        })
        .await
    }

    /// The Recently Played row: `limit` cards at most.
    pub async fn recently_played_row(
        &self,
        caller: &Caller,
        limit: u32,
    ) -> Result<Vec<spoolframe_protocol::recently_played::RecentCard>, CatalogServiceError> {
        scoped(caller, "recently_played_row", async {
            Ok(self
                .services
                .playlists
                .recently_played_row(
                    &self.actor(caller),
                    limit.min(spoolframe_protocol::recently_played::MAX_ROW),
                    self.federation(caller).is_some(),
                )
                .await?)
        })
        .await
    }
}
