//! The Spoolframe media server. The binary only parses arguments and wires
//! what lives here, so tests reach everything the binary does.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

pub mod admin;
mod admin_http;
pub mod admission;
pub mod ahead;
pub mod announce;
pub mod app_passkeys;
pub mod artwork;
pub mod auth;
pub mod backup;
pub mod catalog;
mod client;
pub mod clock;
pub mod config;
pub mod connected;
mod connection_users;
pub mod content_changes;
pub mod covers;
pub mod device_sign_in;
pub mod downloads;
pub mod encode;
mod events;
pub mod faces;
pub mod federation;
pub mod files;
pub mod gpu_status;
pub mod http_playback;
pub mod hybrid;
pub mod identity;
mod ifaddrs;
pub mod index_ahead;
pub mod invites;
mod keyed_locks;
pub mod libraries;
pub mod link_stats;
pub mod logs;
pub mod mcp;
pub mod media_sandbox;
pub mod metrics;
pub mod network;
pub mod next_up;
pub mod oauth;
pub mod ocr_ahead;
pub mod oidc;
pub mod opensubtitles;
mod operations;
pub mod optimized;
pub mod own_relay;
pub mod pairing_relay;
pub mod passkeys;
pub mod planner;
pub mod playback;
pub mod playback_debug;
pub mod playlists;
pub mod plex_accounts;
pub mod plex_sync;
pub mod plex_sync_seed;
pub mod portable;
pub mod previews;
pub mod principal;
pub mod protocol_info;
pub mod recent;
pub mod redact;
pub mod refusals;
pub mod relay_access;
pub mod relay_nat;
pub mod remote_sessions;
pub mod runtime;
pub mod sealing;
pub mod search;
pub mod sharing;
pub mod shows;
pub mod store;
pub mod subdl;
pub mod subtitle_ahead;
pub mod subtitle_downloads;
pub mod subtitle_site;
pub mod subtitle_sync;
pub mod subtitles;
pub mod telemetry;
#[cfg(any(test, feature = "test-support"))]
pub mod test_holds;
#[cfg(any(test, feature = "test-support"))]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
pub mod test_support;
pub mod ties;
pub mod tls;
pub mod tracks;
pub mod transcode;
pub mod uplink;
pub mod wan;
pub mod warm_up;
pub mod watch;
mod web;

/// `bytes` random bytes from the OS, as hex: a name or a secret no one
/// can guess.
pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the OS gives random bytes");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
