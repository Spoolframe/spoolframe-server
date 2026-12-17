//! The Spoolframe server's `spoolframe/client/1` handler (RFC-016): the
//! accept loop and its connections, the events stream, the protocol's
//! version and features, and the telling of what changed in Plex. It
//! decodes a request, calls the use-case layer (`spoolframe-services`) and
//! encodes its answer. It builds on `spoolframe-services` and the layers
//! below it; the HTTP playback port, its sibling, is not one of them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_bulk::{artwork, downloads};
// Only the unit tests name it.
#[cfg(test)]
use spoolframe_kernel::clock;
use spoolframe_kernel::{
    admission, announce, connected, connections, link_stats, principal, refusals, store,
};
// The stand-ins and the decode counter of the library's (`decode_request`
// counts there for the integration tests too).
#[cfg(any(test, feature = "test-support"))]
use spoolframe_library::test_support;
use spoolframe_library::{catalog, playlists, sharing, subtitle_sync, tracks, watch};
use spoolframe_peering::federation;
use spoolframe_services::{metrics, operations, services, telemetry, uplink};
use spoolframe_session::{
    auth, connection_id, connection_users, invites, pairing_relay, passkeys, remote_sessions,
};
use spoolframe_vod::{playback, wire_errors};

pub mod client;
mod connection_registry;
mod content_teller;
mod events;
pub mod protocol_info;
