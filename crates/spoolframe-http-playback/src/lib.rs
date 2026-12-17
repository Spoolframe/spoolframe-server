//! The Spoolframe server's HTTP playback port (RFC-016, PX-49): a
//! playback's HLS, or its file, over plain HTTP, for a player with no Iroh.
//! A second front end for video on demand, beside the client/1 handler: it
//! builds on `spoolframe-services` and the layers below it; the client/1
//! handler, its sibling, is not one of them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The module below keeps its `crate::` paths here, as it had in
// spoolframe-server, so it moved unchanged.
use spoolframe_kernel::{announce, clock, files};
use spoolframe_peering::federation;
use spoolframe_services::{metrics, services};
use spoolframe_session::auth;
use spoolframe_vod::{encode, playback, reads};

pub mod http_playback;
