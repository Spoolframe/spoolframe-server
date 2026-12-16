//! The Spoolframe server's lowest layer (RFC-016): the store and its
//! migrations, the identity, keys and sealing, files, the clock, admission
//! and the facts about the network every part of the server above shares.
//! It names no crate of the server's above it.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

pub mod admission;
pub mod announce;
pub mod clock;
pub mod connected;
pub mod connections;
pub mod files;
pub mod identity;
pub mod ifaddrs;
pub mod keyed_locks;
pub mod link_stats;
pub mod log_ring;
pub mod media_sandbox;
pub mod meter;
pub mod principal;
pub mod recent;
pub mod redact;
pub mod refusals;
pub mod sealing;
pub mod secrets;
pub mod store;
pub mod subtitle_site;
pub mod tls;
pub mod wan;
