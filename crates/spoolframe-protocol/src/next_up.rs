//! Next up, the person's own (feature `spoolframe:next-up-remove`).
//!
//! Home's Next up holds, for each show watched lately, the episode after
//! the one watched last. A person takes a show off it in two ways:
//!
//! - `HideShowFromNextUp` removes the show's current run. The show stays
//!   off Next up until the person finishes an episode of it after the
//!   remove; then the episode after that one is in Next up again. What
//!   counts is when it was finished: an episode finished before the
//!   remove but reaching the server after it (an offline device, a Plex
//!   sync) does not, and neither does an episode watched already played
//!   to its credits or marked watched again. Once ended, a run stays
//!   ended.
//! - `BlockShowFromNextUp` keeps the show off Next up whatever they
//!   watch, until `UnblockShowFromNextUp`. `ShowsBlockedFromNextUp`
//!   lists those shows ([`BlockedShow`]), for a page to unblock them.
//!
//! Both are of the show, not of one copy of it: another copy with the
//! same external ids (a paired server's, a second library's) stays off
//! Next up too.
//!
//! Each has its undo (`UnhideShowFromNextUp`, `UnblockShowFromNextUp`)
//! for an "Undo" toast. Each change goes with an operation id: a retry is
//! answered as the first was, as a hide sent later would start its run
//! at its own time, and any change sent again after another device's
//! later one would undo it. Neither changes the show's progress or watched
//! state, nor Continue watching: an episode in progress stays there.

use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use spoolframe_types::{MediaId, Show};

/// A show the person keeps off Next up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct BlockedShow {
    /// The show's id: what `UnblockShowFromNextUp` takes.
    pub id: MediaId,
    /// The show as the catalog has it now; `None` when it cannot say (the
    /// show is gone, or its server is down). Show `id`'s block all the
    /// same, so the person can lift it.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub show: Option<Show>,
    /// When it was blocked. Unix seconds on the wire.
    #[serde(with = "spoolframe_types::serde_time::unix_seconds")]
    pub blocked_at: SystemTime,
}
