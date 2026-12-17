//! The Spoolframe server's use-case layer (RFC-016): what a protocol
//! handler calls, and the contexts it calls it with. Today it holds the
//! services every handler is given (`Services`), retry deduplication, the
//! metrics and their history, telemetry, the uplink that tells the LAN from
//! the WAN, and the playback debug and GPU pages; the use cases extracted
//! from the client/1 handler join them. It builds on `spoolframe-peering`
//! and the layers below it, and on nothing above them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_bulk::{artwork, downloads, faces, previews};
use spoolframe_kernel::{
    announce, clock, connected, connections, files, ifaddrs, keyed_locks, link_stats,
    media_sandbox, meter, principal, store, subtitle_site, wan,
};
// Only the unit tests name them.
#[cfg(test)]
use spoolframe_kernel::log_ring;
#[cfg(test)]
use spoolframe_library::test_support;
use spoolframe_library::{
    catalog, covers, next_up, playlists, plex_sync, search, sharing, shows, subtitle_downloads,
    subtitle_sync, tracks, watch,
};
use spoolframe_peering::federation;
use spoolframe_session::{
    app_passkeys, auth, device_sign_in, invites, pairing_relay, passkeys, plex_accounts, portable,
    remote_sessions, ties,
};
use spoolframe_vod::{
    encode, index_ahead, ocr_ahead, optimized, planner, playback, reads, subtitle_ahead, subtitles,
    transcode, warm_up,
};

pub mod assets;
pub mod body;
pub mod catalog_service;
pub mod context;
pub mod download;
pub mod gpu_status;
pub mod media;
pub mod metrics;
pub mod operations;
pub mod playback_debug;
pub mod services;
pub mod session;
pub mod telemetry;
mod traced;
pub mod uplink;
pub mod vod;
