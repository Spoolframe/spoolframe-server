//! A playback's handle, the part of spoolframe-protocol's media reads a
//! service names.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A playback session on the server: one planned file, bound to the
/// session and endpoint that started it. Opaque to the client.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlaybackHandle(pub String);

impl fmt::Debug for PlaybackHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not a credential on its own (it is bound to a session and an
        // endpoint), but there is no reason to log it.
        f.write_str("PlaybackHandle(<redacted>)")
    }
}
