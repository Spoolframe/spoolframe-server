//! The Spoolframe server's sign-in layer (RFC-016): users' sessions and
//! PINs, passkeys, OAuth and OpenID Connect, device sign-in, invites,
//! Plex accounts, portable credentials and the ties of paired servers'
//! users. It builds on `spoolframe-kernel` and on nothing above it.
//!
//! AGPL-3.0-or-later. Clients reach it only over the protocol; they never
//! link this crate.

// The kernel's modules keep their `crate::` paths here, as they had in
// spoolframe-server, so the modules moved unchanged.
use spoolframe_kernel::{
    admission, announce, clock, files, ifaddrs, principal, refusals, secrets, store,
};

pub mod app_passkeys;
pub mod auth;
#[cfg(any(test, feature = "test-support"))]
mod auth_holds;
pub mod connection_id;
pub mod connection_users;
pub mod device_sign_in;
pub mod invites;
pub mod oauth;
pub mod oidc;
pub mod pairing_relay;
pub mod passkeys;
pub mod plex_accounts;
pub mod portable;
pub mod remote_sessions;
pub mod ties;

#[cfg(test)]
mod test_keys;
