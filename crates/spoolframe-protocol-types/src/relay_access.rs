//! Who an endpoint is to the main server, for its relay.

use serde::{Deserialize, Serialize};

/// Who an endpoint is to the main server, for its relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Tier {
    /// The server itself, a device of its users (one with a live session
    /// or trusted for a user), or the holder of an invite that
    /// makes an account here (`create-user`, any role).
    Owner,
    /// The holder of an invite for a portable user or a server,
    /// and later those users and servers themselves; a paired server's
    /// user's device holding a play token, and while the session it opened
    /// lives.
    Friend,
    /// Anyone else.
    Stranger,
    /// A tier this build does not know: a stranger.
    #[serde(other)]
    Unknown,
}
