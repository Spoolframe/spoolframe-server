//! The Spoolframe server's video-on-demand layer (RFC-016): what a playback
//! plays and how (the planner, playbacks and their range reads), encoding
//! and transcoding on the host's GPUs, optimized copies, subtitles, and the
//! work made ahead of time (keyframe indexes, subtitles, OCR, warm-ups). It
//! builds on `spoolframe-library` and the layers below it, and on nothing
//! above them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_kernel::{
    clock, files, keyed_locks, link_stats, meter, recent, redact, store, subtitle_site,
};
// Only the unit tests name these.
#[cfg(test)]
use spoolframe_kernel::{log_ring, principal};
#[cfg(test)]
use spoolframe_library::test_support;
use spoolframe_library::{catalog, next_up, sharing, subtitle_downloads, tracks, watch};
use spoolframe_session::auth;

pub mod ahead;
pub mod encode;
pub mod index_ahead;
pub mod ocr_ahead;
pub mod optimized;
pub mod planner;
pub mod playback;
pub mod reads;
pub mod subtitle_ahead;
pub mod subtitles;
pub mod transcode;
pub mod warm_up;
pub mod wire_errors;
