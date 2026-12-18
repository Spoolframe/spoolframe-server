//! The Spoolframe server's paired servers (RFC-016): the federation over
//! this server's store and catalog (the `spoolframe/federation/1` handler's
//! traits, pairing, grants, shares, copies, and plays and downloads from a
//! pair), and relay access. It builds on `spoolframe-bulk` and the layers
//! below it, and on nothing above them.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The modules below keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_bulk::{artwork, downloads};
use spoolframe_kernel::{
    announce, connections, identity, keyed_locks, meter, principal, store, wan,
};
#[cfg(any(test, feature = "test-support"))]
use spoolframe_library::test_support;
use spoolframe_library::{catalog, search, subtitle_downloads, watch};
// Only the unit tests name it.
#[cfg(test)]
use spoolframe_library::subtitle_sync;
use spoolframe_session::{auth, invites, remote_sessions};
use spoolframe_vod::{planner, playback, wire_errors};

pub mod federation;
pub mod relay_access;
