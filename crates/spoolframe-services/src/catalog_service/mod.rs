//! The catalog's requests (RFC-016 §3.9): libraries and their pages, an
//! item and its show, search, playlists and likes, watch state and the
//! rows of Home, tracks and subtitles, and a flush of what was kept from
//! Plex. Who asks is authenticated, and its locks and gates checked,
//! before any of these: by the handler.
//!
//! Every call is served the catalog without the libraries hidden from
//! who asks ([`Caller::hidden`]): it enters that scope itself, so the
//! engines below read it as they did when the handler entered it.
//!
//! Not here: a playback's progress (`vod`), an item's previews (`assets`).
//! The module is not `catalog`: that name is the library crate's catalog,
//! and the layer check knows modules by name.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use spoolframe_catalog::CatalogError;
use spoolframe_types::Item;

use crate::context::Caller;
use crate::federation::Federation;
use crate::media::MediaError;
use crate::playlists::PlaylistsError;
use crate::principal::{Actor, Principal};
use crate::services::Services;
use crate::store::StoreError;
use crate::watch::WatchError;

mod browse;
mod flush;
mod playlists;
mod tracks;
mod watch;

pub use browse::{ItemDetails, ItemsPage, Searched};
#[doc(hidden)]
pub use flush::{told_not_found, told_unavailable};
pub use watch::SavedPlay;

/// The most items one page or search returns, whatever the client asks.
pub const MAX_PAGE: u32 = 500;

/// Why a catalog request was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum CatalogServiceError {
    /// The request is not one the server can act on; why, for the client.
    #[error("{0}")]
    Invalid(String),
    /// Nothing by that name for who asks; what was looked for.
    #[error("not found: {0}")]
    NotFound(String),
    /// What this server or this caller does not do.
    #[error("{0} is not supported")]
    Unsupported(String),
    /// What the request needs is not set up on this server.
    #[error("not set up")]
    NotSetUp,
    /// Only an admin may.
    #[error("an admin is required")]
    AdminRequired,
    /// The request is not for a portable account (P7-06).
    #[error("not for portable users")]
    NotForPortableUsers,
    /// Too soon after the last: when to ask again.
    #[error("rate limited")]
    RateLimited(Duration),
    /// Something the request needs cannot be had now; why, for the client.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// An item to flush that was looked up and not had: an item not
    /// there and one not served are both not found.
    #[error("flush lookup: {0}")]
    FlushLookup(CatalogError),
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error(transparent)]
    Playlists(#[from] PlaylistsError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    SubtitleDownload(#[from] crate::subtitle_downloads::DownloadError),
    #[error(transparent)]
    Timing(#[from] crate::subtitle_sync::TimingError),
    #[error(transparent)]
    PlayFrom(#[from] crate::federation::PlayFromError),
    #[error(transparent)]
    ServerRow(#[from] crate::federation::ServerRowError),
    #[error(transparent)]
    PlexImport(#[from] crate::playlists::plex_import::ImportError),
    /// A paired server's answer to a subtitle request passed on to it
    /// (P8-07): its wire error, until peering's are neutral.
    #[error("{0:?}")]
    #[expect(
        clippy::disallowed_types,
        reason = "the envelope guard (RFC-016 step 23): a paired server's wire error, until peering's are neutral"
    )]
    Remote(spoolframe_protocol::Error),
}

impl crate::traced::Outcome for CatalogServiceError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::NotFound(_) => "not_found",
            Self::Unsupported(_) => "unsupported",
            Self::NotSetUp => "not_set_up",
            Self::AdminRequired => "admin_required",
            Self::NotForPortableUsers => "not_for_portable_users",
            Self::RateLimited(_) => "rate_limited",
            Self::Unavailable(_) => "unavailable",
            Self::Catalog(_) => "catalog",
            Self::FlushLookup(_) => "flush_lookup",
            Self::Watch(_) => "watch",
            Self::Playlists(_) => "playlists",
            Self::Store(_) => "store",
            Self::Media(_) => "media",
            Self::SubtitleDownload(_) => "subtitle_download",
            Self::Timing(_) => "timing",
            Self::PlayFrom(_) => "play_from",
            Self::ServerRow(_) => "server_row",
            Self::PlexImport(_) => "plex_import",
            Self::Remote(_) => "remote",
        }
    }
}

/// The catalog's requests, as the use cases serve them.
pub struct CatalogService<'a> {
    services: &'a Services,
}

impl Services {
    /// The catalog's requests: browsing, playlists, watch state, tracks.
    pub fn catalog_service(&self) -> CatalogService<'_> {
        CatalogService { services: self }
    }
}

/// `f`, the catalog service's `call`, served the catalog without what is
/// hidden from `caller`, in its span ([`crate::traced::call`], which also
/// boxes it).
fn scoped<'a, T, F>(
    caller: &Caller,
    call: &'static str,
    f: F,
) -> impl Future<Output = Result<T, CatalogServiceError>> + 'a
where
    F: Future<Output = Result<T, CatalogServiceError>> + 'a,
{
    crate::catalog::scope::within_shared(
        caller.hidden.clone(),
        crate::traced::call("catalog", call, f),
    )
}

impl CatalogService<'_> {
    /// Federation for `caller`: on, and reachable by them (a client that
    /// named it, and one of this server's own accounts).
    fn federation(&self, caller: &Caller) -> Option<&Arc<Federation>> {
        self.services
            .federation
            .as_ref()
            .filter(|_| caller.negotiated.federated)
    }

    /// Who asks, as playlists know them: a paired server's items are
    /// theirs only when federation is.
    fn actor(&self, caller: &Caller) -> Actor {
        Actor {
            federated: self.federation(caller).is_some(),
            ..caller.who.actor()
        }
    }

    /// Fill in `principal`'s watch state on `items`, in one lookup.
    async fn fill(
        &self,
        principal: Principal,
        items: impl Iterator<Item = &mut Item>,
    ) -> Result<(), CatalogServiceError> {
        let mut items: Vec<_> = items.collect();
        Ok(self.services.watch.fill(principal, &mut items).await?)
    }
}

/// `Invalid` for an item that is not a show.
fn not_a_show(show: &spoolframe_types::MediaId) -> Result<(), CatalogServiceError> {
    if show.is_show() {
        return Ok(());
    }
    Err(CatalogServiceError::Invalid(format!(
        "{show} is not a show"
    )))
}

#[cfg(test)]
mod tests;
