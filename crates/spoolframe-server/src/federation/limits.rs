//! What a pair may send this server and ask of it (P8-04): the limits
//! P8-02 and P8-03 shipped as constants, operator settings since the
//! 2026-10-23 decision (`federation { … }`), with those constants as
//! their defaults. A very large library syncs once its limits are raised.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::Federation;
use super::replica::SyncLimits;
use crate::store::federation_tokens::TokenLimits;

/// A pair's limits, as the settings give them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// What one sync, and one origin, may put in the cache (H1).
    pub sync: SyncLimits,
    /// How long a library's walk answers every pair's sync (H2).
    pub walk_reuse: Duration,
    /// The most items of shows and artists kept walked for the next walk
    /// (seasons, episodes, albums, tracks), every library's together:
    /// past it, those walked longest ago go, and are walked again when
    /// next asked for.
    pub branch_items: usize,
    /// The most streams one pair's connection is answered on at once (H2).
    pub max_streams: usize,
    /// Each pair's images in a burst, then a hundred a second (H2).
    pub artwork_burst: u32,
    /// Each pair's assertions in a burst, then one a second (H2).
    pub assertion_burst: u32,
    /// Each pair's subtitle searches and downloads in a burst, then one
    /// every 10 s (P8-07).
    pub subtitle_burst: u32,
    /// The most play tokens that work at once (H3).
    pub tokens: TokenLimits,
    /// The most download tokens that work at once (P8-07): unused ones,
    /// and the download sessions open. Apart from the play tokens' so
    /// that downloads, which live for hours, never take a play's place.
    pub download_tokens: TokenLimits,
    /// The most play token sessions a pair holds open at once (F8-06),
    /// those being redeemed among them: past it a token is refused, and
    /// not used up. Every pair's together are held to
    /// [`crate::remote_sessions::MAX_PLAY_SESSIONS`] too.
    pub play_sessions: u64,
}

impl Limits {
    /// Six hours: a walk reused longer could outlive the Plex changes
    /// that made it out of date, which are remembered only a while past
    /// [`spoolframe_plex::changes::LONGEST_KEPT`]. A setting above it is
    /// held to it (`federation.walk_reuse_secs`).
    pub const MAX_WALK_REUSE_SECS: u64 = spoolframe_plex::changes::LONGEST_KEPT.as_secs();
}

impl Default for Limits {
    /// Today's values: generous for a big library (a 200,000-item answer
    /// takes 1,000 full pages), a sync and a few images at a time, and a
    /// user's few plays in a token's five minutes.
    fn default() -> Self {
        Self {
            sync: SyncLimits {
                pages: 2_000,
                items: 200_000,
                origin_items: 500_000,
                // A film's item is a KiB or two; past these, an answer is
                // its summaries' padding, not a library.
                bytes: 1 << 30,
                origin_bytes: 2 << 30,
            },
            walk_reuse: Duration::from_secs(60),
            // A big music library's tracks: a few hundred MiB at most.
            branch_items: 200_000,
            max_streams: spoolframe_federation::MAX_STREAMS,
            artwork_burst: 200,
            assertion_burst: 30,
            subtitle_burst: 20,
            tokens: TokenLimits {
                per_user: 10,
                per_peer: 500,
            },
            // A followed playlist's tracks, each its own download.
            download_tokens: TokenLimits {
                per_user: 200,
                per_peer: 2_000,
            },
            // A pair's users' plays at once, each kept five minutes past
            // its last use.
            play_sessions: 200,
        }
    }
}

impl Federation {
    /// The pairs' limits now.
    pub fn limits(&self) -> Limits {
        *self.limits.lock()
    }

    /// New limits: a live setting. A sync, a walk, an ask and a mint read
    /// them as they start; a connection's streams are fixed when it opens,
    /// so the new count holds for the connections made after.
    pub fn set_limits(&self, limits: Limits) {
        *self.limits.lock() = limits;
        self.max_streams
            .store(limits.max_streams, Ordering::Relaxed);
    }
}
