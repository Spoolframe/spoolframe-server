//! What changed in the server's catalog, told to apps (RFC-007, feature
//! `spoolframe:catalog-changes`).
//!
//! The server follows each Plex server's notifications and drops what it
//! kept of what changed. A connection with the feature on is then sent
//! `ContentChanged`, naming the libraries whose lists changed and the
//! items whose details changed, so an app drops only those of what it
//! keeps. The server gathers the changes for a short while
//! ([`GATHERED_FOR`]) and sends them as one event; past [`MOST_ITEMS`]
//! items it names none and sets `every_item` instead. Each connection is
//! told only of the libraries its people may see, and of items in them.
//!
//! `FlushCatalog` asks the server to drop what it kept from Plex of one
//! [`FlushTarget`], for when something looks out of date and no
//! notification said so. The next read of it asks Plex. Apps with the
//! feature are sent `ContentChanged` for it, as for a notification.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use spoolframe_types::{LibraryId, MediaId};

/// How long a server gathers changes before it sends them as one
/// `ContentChanged`.
pub const GATHERED_FOR: Duration = Duration::from_secs(1);

/// The most items one `ContentChanged` names; past it, it names none and
/// sets `every_item`, and names their libraries where it knows them.
pub const MOST_ITEMS: usize = 200;

/// How often one account may ask for a `FlushCatalog`: once in this
/// long. A second within it is `RateLimited` with the time left.
pub const FLUSH_EVERY: Duration = Duration::from_secs(10);

/// What `FlushCatalog` drops.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FlushTarget {
    /// One Plex item: its details, and what is under it (a show's
    /// seasons and episodes, an album's tracks). Anyone who sees it.
    Item { id: MediaId },
    /// One Plex library: its pages and filter values, recently added and
    /// people's items. Anyone who sees it.
    Library { id: LibraryId },
    /// Everything read from every Plex server: items, lists, filter
    /// values and sorts, and which images may be served. Admins only.
    /// Image files are kept: an image's id changes with the image.
    Everything,
    /// A target this build does not know: `InvalidInput`.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use spoolframe_types::{MediaKind, Namespace};

    use super::*;

    #[test]
    fn each_target_has_its_wire_name_and_an_unknown_one_reads_as_unknown() {
        let film = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let library = LibraryId::new(Namespace::Plex, "2").unwrap();
        for (target, wire) in [
            (
                FlushTarget::Item { id: film },
                serde_json::json!({"type": "item", "id": "plex:movie:1"}),
            ),
            (
                FlushTarget::Library { id: library },
                serde_json::json!({"type": "library", "id": "plex:2"}),
            ),
            (
                FlushTarget::Everything,
                serde_json::json!({"type": "everything"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&target).unwrap(), wire);
            assert_eq!(serde_json::from_value::<FlushTarget>(wire).unwrap(), target);
        }
        let newer: FlushTarget =
            serde_json::from_value(serde_json::json!({"type": "playlist", "id": "p"})).unwrap();
        assert_eq!(newer, FlushTarget::Unknown);
    }
}
