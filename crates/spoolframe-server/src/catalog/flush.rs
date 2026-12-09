//! A flush on demand (RFC-007, `FlushCatalog`): what the server kept from
//! Plex of an item, a library or everything is dropped, for when something
//! looks out of date and no Plex event said so.
//!
//! A flush goes through the same tags as an event ([`spoolframe_plex::Tag`]):
//! every cache that follows them finds its entries out of date, reads in
//! flight among them, and the next read asks Plex. Nothing is read ahead,
//! and nothing is emptied.
//!
//! One account flushes once in [`FLUSH_EVERY`]; flushes are counted by
//! target and outcome, never by what they name.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use spoolframe_plex::Tag;
use spoolframe_protocol::catalog_changes::FLUSH_EVERY;
use spoolframe_types::{LibraryId, MediaId, Namespace};

use super::Composite;
use super::ids;
use crate::clock::Clock;
use crate::recent::Recent;

/// The most accounts whose last flush is kept: far more than flush in
/// ten seconds. Past it, those older than [`FLUSH_EVERY`] go, then all.
const MOST_ACCOUNTS: usize = 4096;

/// A flush's target, checked: a Plex item or library, or everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flush {
    Item(MediaId),
    Library(LibraryId),
    Everything,
}

impl Flush {
    /// Its name in the metrics: one of [`Target::ALL`].
    pub fn target(&self) -> Target {
        match self {
            Self::Item(_) => Target::Item,
            Self::Library(_) => Target::Library,
            Self::Everything => Target::Everything,
        }
    }

    /// The tags it changes, in `composite`: an item's own and what is
    /// under it; a library's section, recently added and people;
    /// everything each Plex server's. A library or an item of no Plex
    /// server configured now changes nothing.
    pub fn tags(&self, composite: &Composite) -> Vec<Tag> {
        match self {
            Self::Item(id) => {
                let (server, local) = ids::media_local(id);
                if composite.server(server).is_none() {
                    return Vec::new();
                }
                vec![
                    Tag::item(server, local.key()),
                    Tag::children(server, local.key()),
                ]
            }
            Self::Library(id) => {
                let (server, local) = ids::library_local(id);
                if composite.server(server).is_none() {
                    return Vec::new();
                }
                vec![Tag::section(server, local.key()), Tag::Recent, Tag::People]
            }
            Self::Everything => composite
                .servers()
                .iter()
                .map(|s| Tag::server(&s.id))
                .collect(),
        }
    }
}

/// Why a target is not one to flush: not a Plex item or library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("only a Plex item, a Plex library or everything is flushed")]
pub struct NotPlex;

impl TryFrom<&spoolframe_protocol::FlushTarget> for Flush {
    type Error = NotPlex;

    /// A meta library, a paired server's item or library, and a target
    /// this build does not know are not Plex's.
    fn try_from(target: &spoolframe_protocol::FlushTarget) -> Result<Self, NotPlex> {
        use spoolframe_protocol::FlushTarget as T;
        match target {
            T::Item { id } if id.namespace() == Namespace::Plex => Ok(Self::Item(id.clone())),
            T::Library { id } if id.namespace() == Namespace::Plex => Ok(Self::Library(id.clone())),
            T::Everything => Ok(Self::Everything),
            _ => Err(NotPlex),
        }
    }
}

/// What a flush asked for, as the metrics name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Item,
    Library,
    Everything,
    /// Not a Plex item or library.
    Other,
}

impl Target {
    pub const ALL: [Self; 4] = [Self::Item, Self::Library, Self::Everything, Self::Other];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Library => "library",
            Self::Everything => "everything",
            Self::Other => "other",
        }
    }
}

/// How a flush ended, as the metrics name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Within [`FLUSH_EVERY`] of the account's last.
    RateLimited,
    /// `Everything` from someone who is not an admin.
    AdminRequired,
    /// An item or library they do not see, or that is not there.
    NotFound,
    /// Not a Plex item or library.
    Invalid,
    /// It could not be done: the server is not set up, or Plex could not
    /// be asked whether the item is there.
    Failed,
}

impl Outcome {
    pub const ALL: [Self; 6] = [
        Self::Done,
        Self::RateLimited,
        Self::AdminRequired,
        Self::NotFound,
        Self::Invalid,
        Self::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::RateLimited => "rate_limited",
            Self::AdminRequired => "admin_required",
            Self::NotFound => "not_found",
            Self::Invalid => "invalid",
            Self::Failed => "failed",
        }
    }
}

/// A flush admitted: when, as [`Flushes::release`] knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn(std::time::Instant);

/// Each account's last flush, and every flush's outcome.
#[derive(Debug)]
pub struct Flushes {
    /// By account: when it last flushed, within [`FLUSH_EVERY`].
    last: Recent<String>,
    counts: [[AtomicU64; Outcome::ALL.len()]; Target::ALL.len()],
}

impl Flushes {
    /// Flushes timed by `clock`.
    pub fn new(clock: Clock) -> Self {
        Self {
            last: Recent::with_clock(FLUSH_EVERY, MOST_ACCOUNTS, clock),
            counts: Default::default(),
        }
    }

    /// Whether `account` may flush now: then it is noted as its last, and
    /// the turn it took is what [`Self::release`] gives back; otherwise
    /// how long it is to wait.
    pub fn admit(&self, account: &str) -> Result<Turn, Duration> {
        self.last.due_at(account.to_owned()).map(Turn)
    }

    /// Give back `account`'s `turn`: the flush it was admitted for was
    /// refused after all, and does not count. A turn taken since, its
    /// lookup having outlasted [`FLUSH_EVERY`], stays.
    pub fn release(&self, account: &str, turn: Turn) {
        self.last.forget_mark(&account.to_owned(), turn.0);
    }

    pub fn count(&self, target: Target, outcome: Outcome) {
        self.counts[target as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Every flush so far, by target and outcome.
    pub fn counts(&self) -> Vec<(Target, Outcome, u64)> {
        Target::ALL
            .iter()
            .flat_map(|target| {
                Outcome::ALL.iter().map(move |outcome| {
                    let n =
                        self.counts[*target as usize][*outcome as usize].load(Ordering::Relaxed);
                    (*target, *outcome, n)
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_plex::PlexCatalog;
    use spoolframe_protocol::FlushTarget;

    fn composite() -> Composite {
        let plex = PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        Composite::single("Tower", plex)
    }

    #[test]
    fn a_second_flush_within_ten_seconds_waits_for_the_rest_of_them() {
        let clock = Clock::default();
        let flushes = Flushes::new(clock.clone());
        assert!(flushes.admit("local:a").is_ok());
        clock.advance(Duration::from_secs(3));
        assert_eq!(flushes.admit("local:a"), Err(Duration::from_secs(7)));
        assert!(flushes.admit("local:b").is_ok(), "another account");
        clock.advance(Duration::from_secs(7));
        let turn = flushes.admit("local:a").unwrap();
        flushes.release("local:a", turn);
        assert!(flushes.admit("local:a").is_ok(), "given back");
    }

    /// A flush whose lookup outlasted ten seconds, refused after another
    /// flush of the account was admitted: only its own turn is given
    /// back, and the account still waits after the other.
    #[test]
    fn a_turn_given_back_late_leaves_the_turn_after_it() {
        let clock = Clock::default();
        let flushes = Flushes::new(clock.clone());
        let slow = flushes.admit("local:a").unwrap();
        clock.advance(Duration::from_secs(10));
        assert!(flushes.admit("local:a").is_ok(), "the next");
        flushes.release("local:a", slow);
        assert_eq!(flushes.admit("local:a"), Err(Duration::from_secs(10)));
    }

    #[test]
    fn each_target_changes_its_own_tags() {
        let composite = composite();
        let item = Flush::Item("plex:show:10".parse().unwrap());
        assert_eq!(
            item.tags(&composite),
            [Tag::item("plex", "10"), Tag::children("plex", "10")]
        );
        let library = Flush::Library("plex:2".parse().unwrap());
        assert_eq!(
            library.tags(&composite),
            [Tag::section("plex", "2"), Tag::Recent, Tag::People]
        );
        assert_eq!(Flush::Everything.tags(&composite), [Tag::server("plex")]);
        // A server not configured: nothing.
        let elsewhere = Flush::Item("plex:movie:cabin:1".parse().unwrap());
        assert!(elsewhere.tags(&composite).is_empty());
    }

    #[test]
    fn only_a_plex_item_or_library_or_everything_is_flushed() {
        let flush = |target: FlushTarget| Flush::try_from(&target);
        assert!(flush(FlushTarget::Everything).is_ok());
        assert!(
            flush(FlushTarget::Item {
                id: "plex:movie:1".parse().unwrap()
            })
            .is_ok()
        );
        for other in [
            FlushTarget::Library {
                id: LibraryId::meta(spoolframe_types::LibraryKind::Movies),
            },
            FlushTarget::Item {
                id: "fed:movie:mzxw6ytbojtg633c:plex:1".parse().unwrap(),
            },
            FlushTarget::Unknown,
        ] {
            assert_eq!(flush(other), Err(NotPlex));
        }
    }
}
