//! The Spoolframe media server. The binary only parses arguments and wires
//! what lives here, so tests reach everything the binary does.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The kernel (RFC-016 step 10) is a crate of its own; its modules keep
// their `crate::` and `spoolframe_server::` paths through these
// re-exports, for the modules not moved yet and for tests/it.
pub use spoolframe_kernel::{
    admission, announce, clock, connected, connections, files, identity, link_stats, log_ring,
    media_sandbox, meter, principal, recent, redact, refusals, sealing, secrets, store,
    subtitle_site, tls, wan,
};
use spoolframe_kernel::{ifaddrs, keyed_locks};
// The session layer (step 11), the same way.
use spoolframe_session::connection_users;
// The library layer (step 12), the same way; its stand-ins only where
// they were built before.
pub use spoolframe_library::{
    catalog, content_changes, covers, next_up, opensubtitles, playlists, plex_sync, search,
    sharing, shows, subdl, subtitle_downloads, subtitle_sync, tracks, watch,
};
#[cfg(any(test, feature = "test-support"))]
pub use spoolframe_library::{test_holds, test_support};
// The vod layer (step 13), the same way; reads and wire_errors privately,
// as they were private.
// The assets and downloads layer (step 14), the same way.
pub use spoolframe_bulk::{artwork, downloads, faces, hybrid, previews};
pub use spoolframe_session::{
    app_passkeys, auth, device_sign_in, invites, oauth, oidc, pairing_relay, passkeys,
    plex_accounts, portable, remote_sessions, ties,
};
pub use spoolframe_vod::{
    ahead, encode, index_ahead, ocr_ahead, optimized, planner, playback, subtitle_ahead, subtitles,
    transcode, warm_up,
};
use spoolframe_vod::{reads, wire_errors};

pub mod admin;
mod admin_http;
pub mod backup;
mod client;
pub mod config;
mod content_teller;
mod events;
pub mod federation;
pub mod gpu_status;
pub mod http_playback;
pub mod libraries;
pub mod logs;
pub mod mcp;
pub mod metrics;
pub mod network;
mod operations;
pub mod own_relay;
pub mod playback_debug;
pub mod plex_sync_seed;
pub mod protocol_info;
pub mod relay_access;
pub mod relay_nat;
pub mod runtime;
pub mod services;
pub mod telemetry;
pub mod uplink;
mod web;
