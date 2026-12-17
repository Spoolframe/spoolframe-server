//! The client protocol's `Error` for what the library and the server
//! refuse, said one way: client/1 tells a device, and a paired server's
//! subtitle asks (`federation::subtitles`) tell the pair what a device
//! would be told (PX-02). The mapping lives below both, so neither names
//! the other for it (RFC-016 step 4), and there is one copy of it.
//!
//! The one place in this crate that names the wire `Error`, until
//! federation's subtitle asks (`federation::subtitles`) tell a pair in
//! neutral errors and the client/1 handler maps them: then this file moves
//! to the handler and the expect below goes.
#![expect(
    clippy::disallowed_types,
    reason = "the envelope guard (RFC-016 step 23): the wire Error mapping stays here until federation subtitles move"
)]

use spoolframe_catalog::CatalogError;
use spoolframe_protocol::Error;

/// The target of the lines `client` logged before RFC-016 moved their
/// code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page that
/// names that module still matches them.
const CLIENT_TARGET: &str = "spoolframe_server::client";

/// A failure the client cannot act on: logged, and told as `Internal`.
pub fn internal(e: impl std::fmt::Display) -> Error {
    tracing::error!(target: CLIENT_TARGET, error = %e, "request failed");
    Error::Internal
}

/// A subtitle search, download or removal refused, as the client sees it
/// (PX-02). The site's own words go to the log: they may name the
/// account.
pub fn download_error(e: crate::subtitle_downloads::DownloadError) -> Error {
    use crate::subtitle_downloads::DownloadError;
    use crate::subtitle_site::SiteError;
    match e {
        DownloadError::NoSource => Error::NoSubtitleSource,
        DownloadError::NotFound(what) => Error::NotFound { what: what.into() },
        DownloadError::NotAllowed(_) => Error::NotAllowed,
        DownloadError::QuotaExhausted {
            whose,
            resets_at,
            site,
        } => Error::QuotaExhausted {
            whose,
            resets_at,
            site: site.map(|s| s.id().into()),
        },
        DownloadError::InvalidInput(message) => Error::InvalidInput { message },
        DownloadError::Site {
            error: SiteError::RateLimited { retry_after_ms },
            ..
        } => Error::RateLimited { retry_after_ms },
        DownloadError::Site { site, error } => {
            // The site's own words in the log only (`SiteError::user_message`).
            if matches!(error, SiteError::Refused { .. }) {
                tracing::warn!(target: CLIENT_TARGET, %site, %error, "a subtitle site refused the server; check its API key and account");
            } else {
                tracing::warn!(target: CLIENT_TARGET, %site, %error, "a subtitle search or download failed");
            }
            Error::Unavailable {
                message: error.user_message(site),
            }
        }
        DownloadError::Catalog(e) => catalog_error(e),
        DownloadError::Unavailable(message) => Error::Unavailable { message },
        DownloadError::Io(message) => {
            tracing::warn!(target: CLIENT_TARGET, error = %message, "a downloaded subtitle could not be kept or removed");
            Error::Internal
        }
        DownloadError::Store(e) => internal(e),
    }
}

/// A catalog failure as the client sees it. Backend details (the PMS URL,
/// file paths) go to the log, not to the client.
pub fn catalog_error(e: CatalogError) -> Error {
    match e {
        // A library removed or never added is, to a client, not there.
        CatalogError::NotFound(what)
        | CatalogError::ForeignId(what)
        | CatalogError::NotServed(what) => Error::NotFound { what },
        CatalogError::NotPlayable(id) => Error::NotFound {
            what: format!("a media file for {id}"),
        },
        CatalogError::MediaFileUnavailable(_) => {
            tracing::warn!(target: CLIENT_TARGET, error = %e, "media file unavailable");
            Error::Unavailable {
                message: "the media file is not readable on the server".into(),
            }
        }
        CatalogError::Unreachable { .. } | CatalogError::Backend { .. } => {
            tracing::warn!(target: CLIENT_TARGET, error = %e, "catalog unavailable");
            Error::Unavailable {
                message: "the library is unavailable".into(),
            }
        }
        CatalogError::NotSetUp => Error::NotSetUp,
        // Said as the reply it would have been: an app from before knows it.
        CatalogError::TooLarge { bytes, .. } => {
            tracing::warn!(target: CLIENT_TARGET, error = %e, "a paired server's hierarchy is too large to browse");
            Error::ReplyTooLarge { bytes }
        }
        // A sort or filter the library does not offer: the client asked
        // for what `ItemFilterValues` did not list.
        CatalogError::CannotBrowse(message) => Error::InvalidInput { message },
    }
}
