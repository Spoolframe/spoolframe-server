//! The Spoolframe server's library layer (RFC-016): the catalog over its
//! sources, playlists and their covers, watch state and play history,
//! search, sharing, next up, the Plex sync and subtitle downloads and
//! timings. It builds on `spoolframe-session` and the kernel, and on
//! nothing above them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_kernel::{
    clock, files, keyed_locks, meter, principal, recent, store, subtitle_site,
};
// Only the Plex sync's unit tests name it.
#[cfg(test)]
use spoolframe_kernel::secrets;
use spoolframe_session::plex_accounts;

pub mod catalog;
pub mod content_changes;
pub mod covers;
pub mod next_up;
pub mod opensubtitles;
pub mod playlists;
pub mod plex_sync;
pub mod search;
pub mod sharing;
pub mod shows;
pub mod subdl;
pub mod subtitle_downloads;
pub mod subtitle_sync;
#[cfg(any(test, feature = "test-support"))]
pub mod test_holds;
#[cfg(any(test, feature = "test-support"))]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
pub mod test_support;
pub mod tracks;
pub mod watch;
