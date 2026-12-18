//! Playlists in the web UI (PX-40): the `me.playlist*` methods.
//!
//! The web UI talks to the admin API, not the client protocol, so these
//! are the same [`Playlists`] service the client protocol and the MCP
//! tools call, with the session user as the [`Actor`]. Who may do what is
//! decided there, never here: an admin's rights over server-wide
//! playlists come with `Actor::admin`, read from the user's role at each
//! call, so there is no `admin.*` twin of any of them. Each reads the
//! catalog as the client protocol serves the user's apps: without the
//! sources hidden from them ([`AdminApi::as_seen_by`], P9-12).

use jsonrpsee::core::RpcResult;
use jsonrpsee::types::ErrorObjectOwned;
use spoolframe_admin_api::{
    NewPlaylist, PlaylistBuiltin, PlaylistChanges, PlaylistDetail, PlaylistEditOp,
    PlaylistEntryInfo, PlaylistInfo, PlaylistKinds, PlaylistOwner, PlaylistShare, PlaylistSharing,
    PlexPlaylistImport, PlexPlaylistMade, PlexPlaylistUnmapped, ShareableUser, error_code,
};
use spoolframe_protocol::playlists::{
    Builtin, Kinds, PlaylistEdit, PlaylistOwnerKind, PlaylistShare as WireShare, PlaylistSummary,
    Visibility,
};
use spoolframe_types::MediaId;

use super::{AdminApi, error, internal};
use crate::playlists::people;
use crate::playlists::plex_import::{self, ImportError};
use crate::playlists::{PlaylistUpdate, Playlists, PlaylistsError};
use crate::principal::{Actor, Principal};
use crate::store::sessions::ApiSessionUser;

impl AdminApi {
    /// The playlists service, or why there is none.
    pub(super) fn playlists_service(&self) -> RpcResult<&Playlists> {
        self.library
            .as_ref()
            .map(|l| l.playlists.as_ref())
            .ok_or_else(|| {
                error(
                    error_code::NOT_CONFIGURED,
                    "this server has no library for playlists",
                )
            })
    }

    /// `f`, every catalog read it makes leaving out the sources hidden
    /// from `user` (P9-12), as their apps' requests do: the items, and the
    /// posters a mosaic is made of, of a source they do not see.
    async fn as_seen_by<F: std::future::Future>(&self, user: &ApiSessionUser, f: F) -> F::Output {
        let hidden = self
            .library
            .as_ref()
            .map(|library| library.sharing.hidden_from(&actor(user)))
            .unwrap_or_default();
        crate::catalog::scope::within(hidden, f).await
    }

    pub(super) async fn my_playlists(&self, user: ApiSessionUser) -> RpcResult<Vec<PlaylistInfo>> {
        let playlists = self.playlists_service()?;
        let (mut list, _notes) = self
            .as_seen_by(&user, playlists.list(&actor(&user)))
            .await
            .map_err(playlists_error)?;
        // Pin notes are the apps' to show (Pinned is theirs): the web UI
        // leaves them, so dismissing them here never hides one from an app.
        // Liked and All first (PX-43), then by name.
        list.sort_by_cached_key(|p| {
            let builtin = match p.builtin {
                Some(Builtin::Liked) => 0,
                Some(Builtin::All) => 1,
                Some(_) => 2,
                None => 3,
            };
            (builtin, p.name.to_lowercase())
        });
        Ok(list.iter().map(info).collect())
    }

    pub(super) async fn my_playlist(
        &self,
        user: ApiSessionUser,
        id: &str,
        offset: u32,
        limit: u32,
    ) -> RpcResult<PlaylistDetail> {
        let playlists = self.playlists_service()?;
        let page = self
            .as_seen_by(&user, playlists.get(&actor(&user), id, offset, limit))
            .await
            .map_err(playlists_error)?;
        Ok(PlaylistDetail {
            playlist: info(&page.playlist),
            entries: page
                .entries
                .into_iter()
                .map(|e| PlaylistEntryInfo {
                    entry: e.entry,
                    item: e.item,
                    unavailable: e.unavailable,
                    liked: e.liked,
                })
                .collect(),
            offset: page.offset,
            total: page.total,
            playable: page.playable,
        })
    }

    pub(super) async fn create_playlist(
        &self,
        user: ApiSessionUser,
        playlist: NewPlaylist,
    ) -> RpcResult<PlaylistInfo> {
        let playlists = self.playlists_service()?;
        let made = self
            .as_seen_by(
                &user,
                playlists.create(
                    &actor(&user),
                    &playlist.name,
                    kinds(playlist.kinds),
                    visibility(playlist.sharing),
                ),
            )
            .await
            .map_err(playlists_error)?;
        Ok(info(&made))
    }

    pub(super) async fn update_playlist(
        &self,
        user: ApiSessionUser,
        id: &str,
        changes: PlaylistChanges,
    ) -> RpcResult<PlaylistInfo> {
        let update = PlaylistUpdate {
            name: changes.name,
            kinds: changes.kinds.map(kinds),
            visibility: changes.sharing.map(visibility),
        };
        let playlists = self.playlists_service()?;
        let updated = self
            .as_seen_by(&user, playlists.update(&actor(&user), id, update))
            .await
            .map_err(playlists_error)?;
        Ok(info(&updated))
    }

    pub(super) async fn edit_playlist(
        &self,
        user: ApiSessionUser,
        id: &str,
        revision: u64,
        edits: Vec<PlaylistEditOp>,
    ) -> RpcResult<u64> {
        let edits = edits
            .into_iter()
            .map(edit)
            .collect::<RpcResult<Vec<PlaylistEdit>>>()?;
        let playlists = self.playlists_service()?;
        self.as_seen_by(&user, playlists.edit(&actor(&user), id, revision, edits))
            .await
            .map(|(revision, _)| revision)
            .map_err(playlists_error)
    }

    /// Like `items` (`like`) or unlike them (PX-43): Liked after.
    pub(super) async fn like_items(
        &self,
        user: ApiSessionUser,
        items: Vec<String>,
        like: bool,
    ) -> RpcResult<PlaylistInfo> {
        let items = items
            .iter()
            .map(|id| item_id(id))
            .collect::<RpcResult<Vec<MediaId>>>()?;
        let playlists = self.playlists_service()?;
        let liked = if like {
            self.as_seen_by(&user, playlists.like(&actor(&user), &items))
                .await
        } else {
            self.as_seen_by(&user, playlists.unlike(&actor(&user), &items))
                .await
        };
        Ok(info(&liked.map_err(playlists_error)?))
    }

    /// Take playlist `id`'s uploaded cover away (PX-53).
    pub(super) async fn remove_playlist_art(
        &self,
        user: ApiSessionUser,
        id: &str,
    ) -> RpcResult<PlaylistInfo> {
        let playlists = self.playlists_service()?;
        let after = self
            .as_seen_by(&user, playlists.remove_art(&actor(&user), id))
            .await
            .map_err(playlists_error)?;
        Ok(info(&after))
    }

    /// Give playlist `id` the cover in `bytes` (PX-53): the web UI's and
    /// the CLI's upload, over HTTP, as the caller in `ext`.
    pub(crate) async fn set_playlist_art(
        &self,
        ext: &jsonrpsee::Extensions,
        id: &str,
        bytes: &[u8],
    ) -> RpcResult<PlaylistInfo> {
        let (_, user) = self.caller(ext).await?;
        let playlists = self.playlists_service()?;
        let after = self
            .as_seen_by(&user, playlists.set_art(&actor(&user), id, bytes))
            .await
            .map_err(playlists_error)?;
        Ok(info(&after))
    }

    /// Whether the caller in `ext` may change playlist `id`'s cover: what
    /// an upload is checked by before its body is read.
    pub(crate) async fn may_set_playlist_art(
        &self,
        ext: &jsonrpsee::Extensions,
        id: &str,
    ) -> RpcResult<()> {
        let (_, user) = self.caller(ext).await?;
        self.playlists_service()?
            .may_set_art(&actor(&user), id)
            .await
            .map(|_| ())
            .map_err(playlists_error)
    }

    /// A turn to read an upload's picture ([`Playlists::upload_turn`]).
    pub(crate) async fn playlist_upload_turn(&self) -> RpcResult<tokio::sync::SemaphorePermit<'_>> {
        self.playlists_service()?
            .upload_turn()
            .await
            .map_err(playlists_error)
    }

    /// Playlist `id`'s picture at `size`, for the caller in `ext` who
    /// sees it (PX-53), and its artwork id.
    pub(crate) async fn playlist_art_image(
        &self,
        ext: &jsonrpsee::Extensions,
        id: &str,
        size: spoolframe_protocol::ArtworkSize,
    ) -> RpcResult<(String, crate::artwork::Artwork)> {
        let (_, user) = self.caller(ext).await?;
        let playlists = self.playlists_service()?;
        let Some(cache) = &self.artwork else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server serves no artwork",
            ));
        };
        // Both the picture chosen and its pixels as the user's apps get
        // them: a mosaic's parts are read through the catalog too.
        self.as_seen_by(&user, async {
            let art = playlists
                .art(&actor(&user), id)
                .await
                .map_err(playlists_error)?;
            let image = cache.get(&art, size).await.map_err(|e| match e {
                crate::artwork::ArtworkError::Catalog(e) => super::catalog::catalog_error(e),
                other => internal(other),
            })?;
            Ok((art.to_string(), image))
        })
        .await
    }

    pub(super) async fn delete_playlist(&self, user: ApiSessionUser, id: &str) -> RpcResult<()> {
        self.playlists_service()?
            .delete(&actor(&user), id)
            .await
            .map_err(playlists_error)
    }

    /// Whom `user` can share a playlist with: the same list the client
    /// protocol's `ListShareCandidates` pages through, all of it.
    pub(super) async fn share_candidates(
        &self,
        user: ApiSessionUser,
    ) -> RpcResult<Vec<ShareableUser>> {
        let candidates = people::share_candidates(self.auth.store(), actor(&user).principal)
            .await
            .map_err(playlists_error)?;
        Ok(candidates
            .into_iter()
            .map(|c| ShareableUser {
                user_id: c.principal.to_string(),
                display_name: c.display_name,
            })
            .collect())
    }

    pub(super) async fn import_plex_playlists(
        &self,
        user: ApiSessionUser,
        dry_run: bool,
    ) -> RpcResult<PlexPlaylistImport> {
        let playlists = self.playlists_service()?;
        let Some(sync) = &self.plex_sync else {
            return Err(error(
                error_code::NOT_CONFIGURED,
                "this server does not link Plex accounts",
            ));
        };
        let who = actor(&user);
        let importing = plex_import::import(playlists, sync, &who, user.user, dry_run);
        let done = self
            .as_seen_by(&user, importing)
            .await
            .map_err(|e| match e {
                ImportError::NotLinked => {
                    error(error_code::NOT_CONFIGURED, "link your Plex account first")
                }
                ImportError::Playlists(e) => playlists_error(e),
                ImportError::Sync(e) => {
                    tracing::warn!(error = %e, "a Plex playlist import failed");
                    error(error_code::UNAVAILABLE, "Plex could not be read")
                }
            })?;
        Ok(PlexPlaylistImport {
            made: done
                .made
                .into_iter()
                .map(|m| PlexPlaylistMade {
                    name: m.name,
                    playlist_id: m.playlist_id.map(String::from),
                    entries: m.entries,
                })
                .collect(),
            unmapped: done
                .unmapped
                .into_iter()
                .map(|u| PlexPlaylistUnmapped {
                    playlist: u.playlist,
                    title: u.title,
                    reason: u.reason,
                })
                .collect(),
            notes: done.notes,
        })
    }
}

/// The session's user, with their rights now.
pub(super) fn actor(user: &ApiSessionUser) -> Actor {
    Actor {
        principal: Principal::LocalUser(user.user),
        admin: user.role.is_admin(),
        federated: false,
    }
}

fn kinds(k: PlaylistKinds) -> Kinds {
    Kinds {
        movies: k.movies,
        episodes: k.episodes,
        tracks: k.tracks,
    }
}

fn visibility(sharing: PlaylistSharing) -> Visibility {
    match sharing {
        PlaylistSharing::Personal => Visibility::Personal,
        PlaylistSharing::ServerWide => Visibility::ServerWide,
        PlaylistSharing::Shared { with } => Visibility::Shared {
            with: with
                .into_iter()
                .map(|s| WireShare::new(s.user_id, s.can_edit))
                .collect(),
        },
    }
}

fn edit(op: PlaylistEditOp) -> RpcResult<PlaylistEdit> {
    Ok(match op {
        PlaylistEditOp::Add { id, before } => PlaylistEdit::Add {
            id: item_id(&id)?,
            before,
        },
        PlaylistEditOp::Remove { entry } => PlaylistEdit::Remove { entry },
        PlaylistEditOp::Move { entry, before } => PlaylistEdit::Move { entry, before },
    })
}

/// `id` as an item's id: `INVALID_INPUT` for anything else.
pub(super) fn item_id(id: &str) -> RpcResult<MediaId> {
    id.parse::<MediaId>().map_err(|_| {
        error(
            error_code::INVALID_INPUT,
            format!("{id:?} is not an item id"),
        )
    })
}

/// A playlist as the admin API gives it.
fn info(p: &PlaylistSummary) -> PlaylistInfo {
    PlaylistInfo {
        id: p.id.to_string(),
        name: p.name.clone(),
        kinds: PlaylistKinds {
            movies: p.kinds.movies,
            episodes: p.kinds.episodes,
            tracks: p.kinds.tracks,
        },
        owner: match p.owner_kind {
            PlaylistOwnerKind::Mine => PlaylistOwner::Mine,
            PlaylistOwnerKind::ServerWide => PlaylistOwner::ServerWide,
            _ => PlaylistOwner::SharedWithMe,
        },
        sharing: match &p.visibility {
            Visibility::ServerWide => PlaylistSharing::ServerWide,
            Visibility::Shared { with } => PlaylistSharing::Shared {
                with: with
                    .iter()
                    .map(|s| PlaylistShare {
                        user_id: s.user_id.to_string(),
                        can_edit: s.can_edit,
                    })
                    .collect(),
            },
            _ => PlaylistSharing::Personal,
        },
        can_edit: p.can_edit,
        can_manage: p.can_manage,
        revision: p.revision,
        builtin: p.builtin.and_then(|b| match b {
            Builtin::Liked => Some(PlaylistBuiltin::Liked),
            Builtin::All => Some(PlaylistBuiltin::All),
            _ => None,
        }),
        artwork: p.artwork.as_ref().map(ToString::to_string),
        custom_art: p.custom_art,
    }
}

/// The service's refusal, as the admin API says it.
pub(crate) fn playlists_error(e: PlaylistsError) -> ErrorObjectOwned {
    match e {
        PlaylistsError::NotFound => error(error_code::NO_SUCH_PLAYLIST, "no such playlist"),
        PlaylistsError::NoItem(_) | PlaylistsError::InvalidInput(_) => {
            error(error_code::INVALID_INPUT, e.to_string())
        }
        PlaylistsError::ReadOnly => error(error_code::PLAYLIST_READ_ONLY, e.to_string()),
        PlaylistsError::AdminRequired => error(error_code::FORBIDDEN, e.to_string()),
        PlaylistsError::KindNotAllowed(kind) => error(
            error_code::KIND_NOT_ALLOWED,
            format!("this playlist does not take {}", kind_name(kind)),
        ),
        PlaylistsError::NotLikeable(_) => error(error_code::KIND_NOT_ALLOWED, e.to_string()),
        PlaylistsError::Conflict { revision } => ErrorObjectOwned::owned(
            error_code::PLAYLIST_CONFLICT,
            e.to_string(),
            Some(serde_json::json!({ "revision": revision })),
        ),
        PlaylistsError::NotAllowed => error(error_code::NOT_ALLOWED, e.to_string()),
        PlaylistsError::ImageTooLarge => error(
            error_code::IMAGE_TOO_LARGE,
            "the picture is too large: at most 20 MB and 40 megapixels",
        ),
        PlaylistsError::ImageUnreadable(_) => error(
            error_code::IMAGE_UNREADABLE,
            "the picture cannot be read: a JPEG, PNG, WebP or HEIC is taken",
        ),
        PlaylistsError::Unavailable(message) => error(error_code::UNAVAILABLE, message),
        PlaylistsError::Catalog(e) => super::catalog::catalog_error(e),
        PlaylistsError::Store(e) => internal(e),
        PlaylistsError::Io(e) => internal(e),
    }
}

fn kind_name(kind: spoolframe_types::MediaKind) -> &'static str {
    use spoolframe_types::MediaKind as K;
    match kind {
        K::Movie => "movies",
        K::Show | K::Season | K::Episode => "episodes",
        K::Artist | K::Album | K::Track => "music",
    }
}
