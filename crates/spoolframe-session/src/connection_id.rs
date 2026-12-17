//! What a device's connection is known by while it is open: its number,
//! given once from a counter and never given again.
//!
//! Not the transport's `stable_id`, the address of the connection's
//! state: once a connection is freed, a later one may be given the same
//! address. Something noted by `stable_id` after the first connection's
//! cleanup (a request's task that ran on) would then be the later
//! connection's: another device's listeners, or another user's sessions.

use std::sync::atomic::{AtomicU64, Ordering};

/// One connection, of every connection this process accepts. Ordered as
/// they opened: a later connection's id is greater, which is how a
/// killed app's playbacks are told from those of the app opened again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(u64);

impl ConnectionId {
    /// A number no connection had before: one per connection, as it
    /// opens.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_two_connections_are_numbered_alike() {
        let ids: std::collections::HashSet<ConnectionId> =
            (0..1000).map(|_| ConnectionId::next()).collect();
        assert_eq!(ids.len(), 1000);
    }
}
