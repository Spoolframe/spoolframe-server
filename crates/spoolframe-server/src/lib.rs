//! The Spoolframe media server. The binary only parses arguments and wires
//! what lives here, so tests reach everything the binary does.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The server's crates (RFC-016 steps 10-15): their modules keep the
// `crate::` and `spoolframe_server::` paths they had here, for the modules
// still in this crate and for tests/it, through these re-exports.

// The kernel (step 10).
use spoolframe_kernel::keyed_locks;
pub use spoolframe_kernel::{
    admission, announce, clock, connected, connections, files, identity, link_stats, log_ring,
    media_sandbox, meter, principal, refusals, sealing, secrets, store, subtitle_site, tls, wan,
};

// The session layer (step 11).
use spoolframe_session::connection_users;
pub use spoolframe_session::{
    app_passkeys, auth, device_sign_in, invites, oauth, oidc, pairing_relay, passkeys,
    plex_accounts, portable, remote_sessions, ties,
};

// The library layer (step 12); its stand-ins only where they were built
// before.
#[cfg(any(test, feature = "test-support"))]
pub use spoolframe_library::test_support;
pub use spoolframe_library::{
    catalog, content_changes, covers, next_up, opensubtitles, playlists, plex_sync, search,
    sharing, shows, subdl, subtitle_downloads, subtitle_sync, tracks, watch,
};

// The vod layer (step 13); reads and wire_errors privately, as they were
// private.
pub use spoolframe_vod::{
    ahead, encode, index_ahead, ocr_ahead, optimized, planner, playback, subtitle_ahead, subtitles,
    transcode, warm_up,
};
use spoolframe_vod::{reads, wire_errors};

// The assets and downloads layer (step 14).
pub use spoolframe_bulk::{artwork, downloads, faces, hybrid, previews};

// The paired servers' layer (step 15).
pub use spoolframe_peering::{federation, relay_access};

// The use-case layer (step 17); operations privately, as it was private.
use spoolframe_services::operations;
pub use spoolframe_services::{gpu_status, metrics, playback_debug, services, telemetry, uplink};

pub mod admin;
mod admin_http;
pub mod backup;
// Public only for `client::remote_ask`, which the authorization matrix in
// tests/it reads (RFC-016 §3.4); the handler itself is the crate's.
#[doc(hidden)]
pub mod client;
pub mod config;
mod content_teller;
mod events;
pub mod http_playback;
pub mod libraries;
pub mod logs;
pub mod mcp;
pub mod network;
pub mod own_relay;
pub mod plex_sync_seed;
pub mod protocol_info;
pub mod relay_nat;
pub mod runtime;
mod web;
