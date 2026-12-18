//! Pictures (RFC-016 §3.9): artwork and frame preview sheets opened, the
//! previews an item has, and a playlist's uploaded cover, in two phases
//! (§3.8). Who asks is authenticated, and its locks checked, before any
//! of these: by the handler.

use std::sync::Arc;

use spoolframe_catalog::CatalogError;
use spoolframe_protocol::playlists::PlaylistSummary;
use spoolframe_protocol::{ArtworkFace, ArtworkRequest, ArtworkSize};
use spoolframe_types::{ArtworkId, MediaId, Namespace};

use crate::artwork::{Artwork, ArtworkError};
use crate::context::Caller;
use crate::playlists::{Playlists, PlaylistsError};
use crate::previews::{self, PreviewState};
use crate::principal::Actor;
use crate::services::Services;

/// Why a picture, or an item's previews, could not be had or kept.
#[derive(Debug, thiserror::Error)]
pub enum AssetError {
    /// Nothing by that name for who asks; what was looked for.
    #[error("not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// A size this server does not serve a picture at.
    #[error("artwork size {} is not served", .0.as_str())]
    BadSize(ArtworkSize),
    #[error(transparent)]
    Artwork(#[from] ArtworkError),
    #[error(transparent)]
    Playlists(#[from] PlaylistsError),
    /// An upload's picture says it is larger than a cover may be.
    #[error("the picture is too large")]
    ImageTooLarge,
    /// An item's previews are being made.
    #[error("previews are {done_percent}% made")]
    PreviewsNotReady { done_percent: u8 },
    /// An item that has no previews, and will have none.
    #[error("no previews")]
    NoPreviews,
}

impl crate::traced::Outcome for AssetError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::Catalog(_) => "catalog",
            Self::BadSize(_) => "bad_size",
            Self::Artwork(_) => "artwork",
            Self::Playlists(_) => "playlists",
            Self::ImageTooLarge => "image_too_large",
            Self::PreviewsNotReady { .. } => "previews_not_ready",
            Self::NoPreviews => "no_previews",
        }
    }
}

/// Pictures, as the use cases serve them.
pub struct Assets<'a> {
    services: &'a Services,
}

impl Services {
    /// Pictures: artwork, previews and playlist covers.
    pub fn assets(&self) -> Assets<'_> {
        Assets { services: self }
    }
}

impl Assets<'_> {
    /// The image `request` asks for, for `caller`: a paired server's only
    /// for who is shown its items, an uploaded cover only for who sees a
    /// playlist that has it, and none of a source hidden from them.
    pub async fn artwork(
        &self,
        caller: &Caller,
        request: ArtworkRequest,
    ) -> Result<Artwork, AssetError> {
        crate::traced::call("assets", "artwork", async move {
            // A mosaic's parts are inside its id: one of a paired server's
            // posters is that server's image as much as its own id is.
            let federated = spoolframe_protocol::federation::names_federated(&request)
                || matches!(
                    crate::covers::local(&request.id),
                    Some(crate::covers::Local::Mosaic(parts)) if parts.iter().any(|p| p.remote().is_some())
                );
            let who = &caller.who;
            // A paired server's image only for who is shown its items: not a
            // portable account (`federation_for`).
            if federated && !caller.negotiated.federated {
                return Err(AssetError::NotFound("a paired server's item".into()));
            }
            // An uploaded cover (PX-53) is a user's photo: only for who sees a
            // playlist that has it.
            if matches!(
                crate::covers::local(&request.id),
                Some(crate::covers::Local::Cover(_))
            ) && !self
                .services
                .playlists
                .sees_art(&who.actor(), &request.id)
                .await?
            {
                return Err(AssetError::NotFound(request.id.to_string()));
            }
            // P9-12: a hidden source's image is not served to them, nor its
            // film's preview sheets.
            let hidden = caller.hidden.clone();
            if request.id.namespace() == Namespace::Preview {
                return crate::catalog::scope::within_shared(
                    hidden,
                    self.preview_sheet(&request.id, request.size),
                )
                .await;
            }
            Ok(crate::catalog::scope::within_shared(
                hidden,
                self.services.artwork.get(&request.id, request.size),
            )
            .await?)
        })
        .await
    }

    /// What is known of the faces in backdrop `id` (PX-64), for a caller
    /// whose handshake asked for them. Asks the database, so only for a
    /// backdrop: a grid of posters costs no reads.
    pub async fn faces(&self, id: &ArtworkId) -> Option<Vec<ArtworkFace>> {
        let faces = self
            .services
            .artwork
            .faces()
            .filter(|_| crate::faces::is_backdrop(id))?;
        faces.known(id).await
    }

    /// A sheet of frame previews (P3-13), from the previews cache rather
    /// than the catalog's. A size below the sheet's scales it whole; the
    /// client scales the tile rectangles to match.
    async fn preview_sheet(
        &self,
        id: &ArtworkId,
        size: ArtworkSize,
    ) -> Result<Artwork, AssetError> {
        let not_found = || AssetError::NotFound(id.to_string());
        let (key, n) = previews::sheet_of(id).ok_or_else(not_found)?;
        let etag = format!("{key}-{n}-{}", size.as_str());
        let width = match size {
            ArtworkSize::Unknown => return Err(AssetError::BadSize(size)),
            size => size.width(),
        };
        let bytes = match width {
            None => self.services.previews.sheet(key, n).await,
            Some(width) => self
                .services
                .previews
                .sheet_at(key, n, width)
                .await
                .map(|b| b.as_ref().clone()),
        }
        .ok_or_else(not_found)?;
        Ok(Artwork {
            bytes,
            content_type: "image/jpeg".into(),
            etag,
        })
    }

    /// Item `id`'s frame previews (P3-13), once made.
    pub async fn previews(
        &self,
        id: &MediaId,
    ) -> Result<spoolframe_protocol::Previews, AssetError> {
        crate::traced::call("assets", "previews", async move {
            match self.services.previews.state(id).await? {
                PreviewState::Ready { key, meta } => Ok(previews::reply(&key, &meta)),
                PreviewState::Making { done_percent } => {
                    Err(AssetError::PreviewsNotReady { done_percent })
                }
                PreviewState::None => Err(AssetError::NoPreviews),
            }
        })
        .await
    }

    /// The first phase of setting playlist `id`'s cover (PX-53): who may,
    /// and how large, are checked before the picture is read; then a turn
    /// is taken, so how many pictures are held at once is bounded, however
    /// many streams carry them. The caller reads the picture and
    /// [finishes](ArtUpload::finish); dropping the upload gives the turn
    /// back.
    pub async fn begin_art_upload(
        &self,
        caller: &Caller,
        id: &str,
        length: u64,
    ) -> Result<ArtUpload, AssetError> {
        crate::traced::call("assets", "begin_art_upload", async move {
            ArtUpload::begin(&self.services.playlists, caller, id, length).await
        })
        .await
    }
}

/// A playlist cover being uploaded, between its checks and its keeping:
/// it holds an upload turn until it is finished or dropped.
#[derive(Debug)]
pub struct ArtUpload {
    playlists: Arc<Playlists>,
    actor: Actor,
    id: String,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

impl ArtUpload {
    /// [`Assets::begin_art_upload`], of `playlists`: the only part of the
    /// services an upload reads.
    pub(crate) async fn begin(
        playlists: &Arc<Playlists>,
        caller: &Caller,
        id: &str,
        length: u64,
    ) -> Result<Self, AssetError> {
        let actor = caller.who.actor();
        playlists.may_set_art(&actor, id).await?;
        if length > spoolframe_protocol::playlists::MAX_ART_BYTES {
            return Err(AssetError::ImageTooLarge);
        }
        // Taken before the picture is read, held until it is kept.
        let turn = playlists.upload_turn_owned().await?;
        Ok(Self {
            playlists: playlists.clone(),
            actor,
            id: id.to_owned(),
            _turn: turn,
        })
    }

    /// `bytes`, the picture read, decoded and kept as the cover: the
    /// playlist as it is now. The turn is given back after.
    pub async fn finish(self, bytes: &[u8]) -> Result<PlaylistSummary, AssetError> {
        crate::traced::call("assets", "finish_art_upload", async move {
            Ok(self.playlists.set_art(&self.actor, &self.id, bytes).await?)
        })
        .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use futures_util::FutureExt;
    use spoolframe_media::Prober;
    use spoolframe_media::sandbox::Tool;
    use spoolframe_protocol::SessionId;
    use spoolframe_protocol::playlists::{Kinds, Visibility};
    use spoolframe_types::{Platform, Role};

    use super::*;
    use crate::context::{ClientInfo, Negotiated};
    use crate::covers::{Covers, UPLOADS};
    use crate::principal::Who;
    use crate::store::Store;
    use crate::store::sessions::SessionUser;
    use crate::test_support::FakeCatalog;
    use crate::watch::{Watch, WatchRules};

    /// Playlists that keep covers, on a store of their own, and a caller
    /// signed in as its one user. The last part holds the directory.
    pub(crate) async fn harness(test: &str) -> (Arc<Playlists>, Caller, impl Sized) {
        let dir = crate::store::test_helpers::state_dir(&format!("services-{test}")).await;
        let store = Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(spoolframe_kernel::clock::Clock::frozen());
        let catalog = Arc::new(FakeCatalog::new(dir.join("media").join("movie.mkv")));
        // Never run: nothing here probes a file.
        let prober = Arc::new(Prober::new(
            Tool::unconfined(dir.join("no-ffprobe")),
            Prober::DEFAULT_TIMEOUT,
        ));
        let watch = Arc::new(Watch::new(
            store.clone(),
            catalog.clone(),
            prober,
            WatchRules::default(),
        ));
        let user = store
            .add_user("alice", None, "phc", Role::Consumer)
            .await
            .unwrap();
        // Never decoded: no upload here is finished.
        let covers = Arc::new(Covers::new(dir.as_ref(), Tool::unconfined("ffmpeg")));
        let playlists = Arc::new(Playlists::new(store, catalog, watch).with_covers(covers));
        let caller = Caller {
            who: Who::Local(SessionUser {
                user,
                username: "alice".into(),
                display_name: "alice".into(),
                role: Role::Consumer,
                pin_required: false,
                authenticated_at: 0,
                signed_in_with: None,
                password_change_only: false,
            }),
            session: SessionId::from("session"),
            device: iroh::SecretKey::from_bytes(&[7; 32]).public(),
            origin: spoolframe_session::connection_id::ConnectionId::next(),
            unlocked: true,
            client: ClientInfo {
                platform: Platform::Ios,
                device_name: None,
                client_name: "test".into(),
                language: None,
            },
            negotiated: Negotiated::default(),
            hidden: Arc::default(),
        };
        (playlists, caller, dir)
    }

    /// Whether an upload turn is free now: taking one is ready at once
    /// when one is, and waits when none is.
    fn turn_free(playlists: &Playlists) -> bool {
        playlists.upload_turn_owned().now_or_never().is_some()
    }

    /// An upload dropped after its checks and before its picture is kept
    /// (the stream reset, the picture stalled) gives its turn back: with
    /// every turn held, one dropped lets the next upload begin.
    #[tokio::test]
    async fn an_upload_dropped_between_its_phases_gives_its_turn_back() {
        crate::catalog::scope::as_person(async {
            let (playlists, caller, _dir) = harness("upload-dropped").await;
            let actor = caller.who.actor();
            let kinds = Kinds {
                movies: true,
                episodes: true,
                tracks: true,
            };
            let id = playlists
                .create(&actor, "Road trip", kinds, Visibility::Personal)
                .await
                .unwrap()
                .id;
            let mut held = Vec::new();
            for _ in 0..UPLOADS {
                held.push(
                    ArtUpload::begin(&playlists, &caller, id.as_str(), 1024)
                        .await
                        .unwrap(),
                );
            }
            assert!(!turn_free(&playlists), "each upload begun holds a turn");
            drop(held.pop());
            assert!(turn_free(&playlists), "the dropped upload's turn is back");
            ArtUpload::begin(&playlists, &caller, id.as_str(), 1024)
                .await
                .unwrap();
        })
        .await;
    }

    /// A picture said to be larger than a cover may be is refused before
    /// a turn is taken: with every turn held, it is refused at once rather
    /// than waiting for one.
    #[tokio::test]
    async fn an_upload_too_large_is_refused_without_a_turn() {
        crate::catalog::scope::as_person(async {
            let (playlists, caller, _dir) = harness("upload-too-large").await;
            let kinds = Kinds {
                movies: true,
                episodes: true,
                tracks: true,
            };
            let id = playlists
                .create(
                    &caller.who.actor(),
                    "Road trip",
                    kinds,
                    Visibility::Personal,
                )
                .await
                .unwrap()
                .id;
            let mut held = Vec::new();
            for _ in 0..UPLOADS {
                held.push(
                    ArtUpload::begin(&playlists, &caller, id.as_str(), 1024)
                        .await
                        .unwrap(),
                );
            }
            assert!(!turn_free(&playlists), "each upload begun holds a turn");
            let refused = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                ArtUpload::begin(
                    &playlists,
                    &caller,
                    id.as_str(),
                    spoolframe_protocol::playlists::MAX_ART_BYTES + 1,
                ),
            )
            .await;
            assert!(
                matches!(refused, Ok(Err(AssetError::ImageTooLarge))),
                "{refused:?}"
            );
        })
        .await;
    }
}
