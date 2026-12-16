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
pub use spoolframe_session::{
    app_passkeys, auth, device_sign_in, invites, oauth, oidc, pairing_relay, passkeys,
    plex_accounts, portable, remote_sessions, ties,
};

pub mod admin;
mod admin_http;
pub mod ahead;
pub mod artwork;
pub mod backup;
mod client;
pub mod config;
mod content_teller;
pub mod downloads;
pub mod encode;
mod events;
pub mod faces;
pub mod federation;
pub mod gpu_status;
pub mod http_playback;
pub mod hybrid;
pub mod index_ahead;
pub mod libraries;
pub mod logs;
pub mod mcp;
pub mod metrics;
pub mod network;
pub mod ocr_ahead;
mod operations;
pub mod optimized;
pub mod own_relay;
pub mod planner;
pub mod playback;
pub mod playback_debug;
pub mod plex_sync_seed;
pub mod previews;
pub mod protocol_info;
mod reads;
pub mod relay_access;
pub mod relay_nat;
pub mod runtime;
pub mod services;
pub mod subtitle_ahead;
pub mod subtitles;
pub mod telemetry;
pub mod transcode;
pub mod uplink;
pub mod warm_up;
mod web;
mod wire_errors;
