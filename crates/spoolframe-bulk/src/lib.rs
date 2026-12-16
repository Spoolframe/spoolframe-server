//! The Spoolframe server's assets and downloads (RFC-016): artwork and the
//! faces its crops keep, preview sheets, the hybrid cache they share, and
//! downloads for offline play. It builds on `spoolframe-vod` and the layers
//! below it, and on nothing above them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_kernel::{files, keyed_locks, meter, principal, store};
#[cfg(test)]
use spoolframe_library::test_support;
use spoolframe_library::{catalog, covers, playlists, subtitle_sync, tracks};
use spoolframe_vod::{ahead, encode, optimized, planner, subtitles, transcode};

pub mod artwork;
pub mod downloads;
pub mod faces;
pub mod hybrid;
pub mod previews;
