//! The Spoolframe server's runtime (RFC-016): the configuration, the admin
//! API and its HTTP listener, the MCP server, backups, the libraries'
//! settings, the logs, the network endpoint that serves both handlers, the
//! operator's own relay, the web UI's files and the running server's
//! reloads. It wires the client/1 handler and the HTTP playback port over
//! the use-case layer and the layers below it.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_alpn_client1::{client, protocol_info};
use spoolframe_bulk::{artwork, downloads, hybrid, previews};
use spoolframe_http_playback::http_playback;
// Only the unit tests name these.
#[cfg(test)]
use spoolframe_kernel::clock;
use spoolframe_kernel::{
    admission, announce, connections, files, identity, log_ring, media_sandbox, principal,
    refusals, sealing, store, subtitle_site, wan,
};
use spoolframe_library::{
    catalog, covers, opensubtitles, playlists, plex_sync, search, sharing, subdl,
    subtitle_downloads, subtitle_sync, tracks, watch,
};
#[cfg(test)]
use spoolframe_library::{next_up, test_support};
use spoolframe_peering::{federation, relay_access};
use spoolframe_services::{
    gpu_status, metrics, operations, playback_debug, services, telemetry, uplink,
};
use spoolframe_session::{
    auth, device_sign_in, invites, oauth, oidc, passkeys, plex_accounts, remote_sessions,
};
#[cfg(test)]
use spoolframe_vod::{ahead, ocr_ahead};
use spoolframe_vod::{
    encode, index_ahead, optimized, playback, subtitle_ahead, subtitles, transcode, warm_up,
};

pub mod admin;
mod admin_http;
pub mod backup;
pub mod config;
pub mod libraries;
pub mod logs;
pub mod mcp;
pub mod network;
pub mod own_relay;
pub mod plex_sync_seed;
pub mod relay_nat;
pub mod runtime;
mod web;
