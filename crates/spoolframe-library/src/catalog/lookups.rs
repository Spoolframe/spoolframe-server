//! How the walk caches' lookups went: the meta libraries' merged walks
//! ([`super::meta::Walks`]) and the watch-state walks
//! (`crate::watch::browse`). A miss and an expired entry each cost a
//! full walk of every source, so `/metrics` counts them apart from a hit
//! (proposal 1/3, server catalog performance).
//!
//! The counts are process-wide, not the caches': a catalog's walks go
//! when it is replaced, and a counter that restarted with each replace
//! would read as a reset at every config change.

use std::sync::atomic::{AtomicU64, Ordering};

/// What a cache lookup found, with the value on a hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup<T> {
    Hit(T),
    /// No entry for the key.
    Miss,
    /// An entry, past the time it is kept for.
    Expired,
    /// No fresh entry, but another caller was already walking for the
    /// key: this one waited for that walk rather than walk again.
    Joined,
    /// An entry past the time it is fresh for but not yet too old to
    /// answer with, while one walk for the key is made again behind it.
    Stale(T),
}

impl<T> Lookup<T> {
    pub fn hit(self) -> Option<T> {
        match self {
            Self::Hit(value) => Some(value),
            Self::Miss | Self::Expired | Self::Joined | Self::Stale(_) => None,
        }
    }

    /// The outcome as the metrics and spans name it.
    pub fn outcome(&self) -> &'static str {
        match self {
            Self::Hit(_) => "hit",
            Self::Miss => "miss",
            Self::Expired => "expired",
            Self::Joined => "joined",
            Self::Stale(_) => "stale",
        }
    }

    fn index(&self) -> usize {
        match self {
            Self::Hit(_) => 0,
            Self::Miss => 1,
            Self::Expired => 2,
            Self::Joined => 3,
            Self::Stale(_) => 4,
        }
    }
}

/// Which walk cache a lookup was in.
#[derive(Debug, Clone, Copy)]
pub enum WalkCache {
    Meta,
    Watch,
}

impl WalkCache {
    pub const ALL: [Self; 2] = [Self::Meta, Self::Watch];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Meta => "meta",
            Self::Watch => "watch",
        }
    }
}

pub const OUTCOMES: [&str; 5] = ["hit", "miss", "expired", "joined", "stale"];

/// Lookups by cache, then by outcome in [`OUTCOMES`]' order.
static LOOKUPS: [[AtomicU64; 5]; 2] = [
    [const { AtomicU64::new(0) }; 5],
    [const { AtomicU64::new(0) }; 5],
];

/// What a lookup that walked or waited counts as: [`Lookup::Joined`]
/// when it waited for another caller's walk, else what it found.
pub fn after_flight<T>(found: Lookup<T>, role: spoolframe_catalog::flight::Role) -> Lookup<T> {
    match role {
        spoolframe_catalog::flight::Role::Joined => Lookup::Joined,
        _ => found,
    }
}

/// Count `lookup` in `cache`, and hand it back.
pub fn counted<T>(cache: WalkCache, lookup: Lookup<T>) -> Lookup<T> {
    LOOKUPS[cache as usize][lookup.index()].fetch_add(1, Ordering::Relaxed);
    lookup
}

/// Each cache's lookups so far, as `(cache, outcome, count)`.
pub fn counts() -> Vec<(&'static str, &'static str, u64)> {
    WalkCache::ALL
        .iter()
        .flat_map(|cache| {
            OUTCOMES.iter().enumerate().map(move |(i, outcome)| {
                (
                    cache.as_str(),
                    *outcome,
                    LOOKUPS[*cache as usize][i].load(Ordering::Relaxed),
                )
            })
        })
        .collect()
}
