//! How much apps were told of what changed in Plex (RFC-007,
//! `ContentChanged`, feature `spoolframe:catalog-changes`), for the
//! metrics. The telling itself is the client protocol's
//! (`content_teller`); the live catalog holds the counts.

use std::sync::atomic::{AtomicU64, Ordering};

/// What was told, for the metrics: events, and those past
/// [`MOST_ITEMS`](spoolframe_protocol::catalog_changes::MOST_ITEMS).
#[derive(Debug, Default)]
pub struct Told {
    events: AtomicU64,
    capped: AtomicU64,
}

impl Told {
    /// One event was sent; `capped` when it named too many items to list.
    pub(crate) fn note(&self, capped: bool) {
        self.events.fetch_add(1, Ordering::Relaxed);
        if capped {
            self.capped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Events sent, and of those how many named too many items to list.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.events.load(Ordering::Relaxed),
            self.capped.load(Ordering::Relaxed),
        )
    }
}
