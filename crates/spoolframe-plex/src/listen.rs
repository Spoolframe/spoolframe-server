//! Following one Plex server's notification stream (RFC-007): each event
//! read ([`crate::events`]) changes the tags it names in the catalog's
//! table of changes ([`crate::changes`]).
//!
//! The stream is `/:/eventsource/notifications`, asked with the token the
//! catalog already holds, as the `X-Plex-Token` header as every other
//! request sends it: no URL here ever carries the token. A stream that
//! ends, fails or says nothing for [`SILENT_AFTER`] is dropped and asked
//! for again, after a wait that doubles from [`FIRST_WAIT`] up to
//! [`LONGEST_WAIT`], and starts over once a stream stayed up
//! [`STEADY_AFTER`]. Each connection changes its whole server: nothing is
//! replayed, so anything may have changed while it was down. A line or an
//! event past [`crate::events::MOST_BYTES`] drops the stream too.
//!
//! The client follows no redirect: the token goes as a header, and a
//! redirect could carry it to another host. One that cannot be built
//! leaves the server unfollowed, rather than fall back to a client that
//! does follow them.
//!
//! Plex's events name no parent: an episode's, a season's or an album's
//! is looked up in the items its catalog keeps ([`KeptLink`]), which a
//! replaced catalog points at its own. One not kept (a new episode never
//! is) is asked of Plex off the stream's loop: the orphans that come
//! within [`ORPHANS_GATHERED_FOR`] are asked at one go, up to
//! [`ORPHANS_PER_READ`] a request, and one already waiting is not asked
//! twice. What is under their parents changes once Plex answers; their
//! section and their whole server, if it does not. A scan that adds a thousand episodes in a
//! minute costs a few reads: siblings come together, and past
//! [`crate::events::FOLD_AFTER`] nothing is asked at all.
//!
//! Logs and counts name the server's id, the event's type and why a
//! stream dropped; never an item, a title, a path or the token.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use spoolframe_catalog::CatalogError;
use tokio::sync::mpsc;

use crate::changes::{Changes, Tag};
use crate::events::{EventKind, Follower, Frame, Frames, Orphan, Parents, read};
use crate::{KeptItems, PlexCatalog};

/// The stream's path on a PMS.
const PATH: &str = "/:/eventsource/notifications";

/// How long a stream may say nothing before it is taken as dropped. Plex
/// sends `ping` every 10 s in production recordings.
pub const SILENT_AFTER: Duration = Duration::from_secs(60);

/// The wait before the first reconnect after a drop.
pub const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait between reconnects.
pub const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// How long a stream must stay up for the wait to start over.
pub const STEADY_AFTER: Duration = Duration::from_secs(300);

/// How long the orphans an event names are gathered before Plex is asked
/// their parents: the episodes of one season come together, and one read
/// asks for them all. At most one read is begun per wait.
pub const ORPHANS_GATHERED_FOR: Duration = Duration::from_secs(2);

/// The most orphans one read asks for.
pub const ORPHANS_PER_READ: usize = 100;

/// The most orphans waiting to be asked for: past it, an orphan changes
/// its section at once.
const ORPHANS_WAITING: usize = 4096;

/// What one server's stream did, from when its listener was made: counts
/// only.
#[derive(Debug, Default)]
pub struct EventStats {
    events: [AtomicU64; EventKind::ALL.len()],
    unparsed: AtomicU64,
    too_long: AtomicU64,
    connected: AtomicBool,
    reconnects: AtomicU64,
}

/// [`EventStats`] as read at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCounts {
    /// Events by type, in [`EventKind::ALL`]'s order.
    pub events: Vec<(EventKind, u64)>,
    /// Events that did not parse.
    pub unparsed: u64,
    /// Streams dropped for a line or an event past
    /// [`crate::events::MOST_BYTES`].
    pub too_long: u64,
    /// Whether the stream is up now.
    pub connected: bool,
    /// Connections opened after the first.
    pub reconnects: u64,
}

impl EventStats {
    pub fn counts(&self) -> EventCounts {
        EventCounts {
            events: EventKind::ALL
                .iter()
                .map(|kind| (*kind, self.events[kind.index()].load(Ordering::Relaxed)))
                .collect(),
            unparsed: self.unparsed.load(Ordering::Relaxed),
            too_long: self.too_long.load(Ordering::Relaxed),
            connected: self.connected.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
        }
    }
}

/// Why a stream was dropped: the only thing logged of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropped {
    /// The PMS could not be reached, or the stream broke.
    Unreachable,
    /// The PMS answered with this status.
    Refused(u16),
    /// The PMS ended the stream.
    Ended,
    /// Nothing came for [`SILENT_AFTER`].
    Silent,
}

impl Dropped {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Refused(_) => "refused",
            Self::Ended => "ended",
            Self::Silent => "silent",
        }
    }
}

/// Whether a refusal is logged as a warning: the first of its status
/// since the stream was last refused with another or dropped otherwise.
/// A PMS that does not offer the stream (404) refuses it at every
/// reconnect, each minute, and a warning a minute says nothing new.
#[derive(Debug, Default)]
struct Refusals {
    last: Option<u16>,
}

impl Refusals {
    /// Whether `status` is news: a warning, not a debug line.
    fn refused(&mut self, status: u16) -> bool {
        self.last.replace(status) != Some(status)
    }

    /// The stream dropped some other way.
    fn other(&mut self) {
        self.last = None;
    }
}

/// What a stream is opened with: the server's id, its address, its token
/// and the table its events change. A listener and the catalogs it serves
/// are compared by it ([`PlexCatalog::same_stream`]), and holding it keeps
/// no catalog alive.
#[derive(Clone)]
pub struct StreamTarget {
    pub(crate) server: String,
    pub(crate) base: String,
    pub(crate) token: Option<String>,
    pub(crate) changes: Weak<Changes>,
}

impl std::fmt::Debug for StreamTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamTarget")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

/// The catalog a stream looks an item's parents up in, in its items kept
/// or by asking Plex: the live catalog of its server, which a replace
/// that keeps the stream points it at ([`KeptLink::point_at`]). Holding
/// it keeps no catalog alive.
#[derive(Clone, Default)]
pub struct KeptLink(Arc<Mutex<Weak<PlexCatalog>>>);

impl std::fmt::Debug for KeptLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeptLink").finish_non_exhaustive()
    }
}

impl KeptLink {
    /// Look parents up in `catalog` from now on.
    pub fn point_at(&self, catalog: &Arc<PlexCatalog>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(catalog);
    }

    fn catalog(&self) -> Option<Arc<PlexCatalog>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
    }

    fn items(&self) -> Option<Arc<KeptItems>> {
        self.catalog().map(|catalog| catalog.items.clone())
    }
}

/// A server's stream up, in its table of changes and in its counts,
/// until dropped: however its connection ends, its task aborted too, the
/// stream is down in both (review of PR #87: an aborted task never
/// reached the reset after its connection).
struct Up<'a> {
    changes: &'a Changes,
    server: &'a str,
    connected: &'a AtomicBool,
}

impl<'a> Up<'a> {
    fn of(changes: &'a Changes, server: &'a str, connected: &'a AtomicBool) -> Self {
        changes.set_following(server, true);
        connected.store(true, Ordering::Relaxed);
        Self {
            changes,
            server,
            connected,
        }
    }
}

impl Drop for Up<'_> {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::Relaxed);
        self.changes.set_following(self.server, false);
    }
}

/// One Plex server's stream, followed until the task running
/// [`Listener::run`] is dropped.
pub struct Listener {
    url: String,
    token: Option<String>,
    server: String,
    changes: Arc<Changes>,
    stats: Arc<EventStats>,
    kept: KeptLink,
    http: reqwest::Client,
    silent_after: Duration,
    first_wait: Duration,
    orphans_gathered_for: Duration,
    /// The orphans waiting to be asked for, by key.
    waiting: Mutex<HashSet<String>>,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl Listener {
    /// A listener for `catalog`'s server, changing its table of changes
    /// and counting into `stats`; the error when its client cannot be
    /// built, and the stream is not followed.
    pub fn new(catalog: &Arc<PlexCatalog>, stats: Arc<EventStats>) -> Result<Self, CatalogError> {
        // No timeout for the whole request: the stream is meant to last.
        // Silence is noticed between reads instead. As every PMS client,
        // it follows no redirect, so the token never leaves the PMS.
        let http = crate::http_client(&catalog.base, None, None)?;
        let kept = KeptLink::default();
        kept.point_at(catalog);
        Ok(Self {
            url: format!("{}{PATH}", catalog.base),
            token: catalog.token.clone(),
            server: catalog.server_id().to_owned(),
            changes: catalog.changes().clone(),
            stats,
            kept,
            http,
            silent_after: SILENT_AFTER,
            first_wait: FIRST_WAIT,
            orphans_gathered_for: ORPHANS_GATHERED_FOR,
            waiting: Mutex::default(),
        })
    }

    /// Where it looks an item's parents up, for pointing it at a replaced
    /// catalog's items.
    pub fn kept_link(&self) -> KeptLink {
        self.kept.clone()
    }

    /// The same, noticing silence after `silent_after` and waiting
    /// `first_wait` first: for tests, which cannot wait a minute.
    #[doc(hidden)]
    #[must_use]
    pub fn timed(mut self, silent_after: Duration, first_wait: Duration) -> Self {
        self.silent_after = silent_after;
        self.first_wait = first_wait;
        self
    }

    /// The same, gathering orphans for `wait`: for tests.
    #[doc(hidden)]
    #[must_use]
    pub fn gathering_orphans_for(mut self, wait: Duration) -> Self {
        self.orphans_gathered_for = wait;
        self
    }

    /// Follow the stream, reconnecting as it drops, and ask Plex the
    /// parents of the orphans its events name, for as long as the future
    /// is polled.
    pub async fn run(self) {
        let (orphans, asked) = mpsc::channel(ORPHANS_WAITING);
        futures_util::future::join(self.stream(&orphans), self.look_up(asked)).await;
    }

    /// Ask Plex the parents of each orphan `asked` sends, those that come
    /// within [`ORPHANS_GATHERED_FOR`] at one go; then change what is
    /// under them, or the section and server of one whose parents are not
    /// found.
    async fn look_up(&self, mut asked: mpsc::Receiver<Orphan>) {
        while let Some(first) = asked.recv().await {
            tokio::time::sleep(self.orphans_gathered_for).await;
            let mut gathered = vec![first];
            while let Ok(more) = asked.try_recv() {
                gathered.push(more);
            }
            // Taken now: one that comes again while it is asked is asked
            // again, its parents then known or not.
            {
                let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
                for orphan in &gathered {
                    waiting.remove(&orphan.item);
                }
            }
            for some in gathered.chunks(ORPHANS_PER_READ) {
                self.parents_of(some).await;
            }
        }
    }

    /// What is under each of `orphans`' parents changes, as Plex says
    /// them. For one whose parents it does not say (not found, or Plex
    /// failing), its section and the whole server change: the replies of
    /// its show and season are tagged with what is under them, not with
    /// the section, and would keep the old episode (review of PR #87).
    async fn parents_of(&self, orphans: &[Orphan]) {
        let keys: Vec<&str> = orphans.iter().map(|o| o.item.as_str()).collect();
        let found = match self.kept.catalog() {
            Some(catalog) => match catalog.read_parents(&keys).await {
                Ok(found) => found,
                Err(e) => {
                    tracing::debug!(server = %self.server, error = %e, "cannot ask a Plex server the parents of items its events named");
                    Default::default()
                }
            },
            None => Default::default(),
        };
        let mut tags = Vec::new();
        for orphan in orphans {
            match found.get(&orphan.item) {
                Some(parents) => {
                    tags.extend(parents.iter().map(|key| Tag::children(&self.server, key)));
                }
                None => tags.extend(self.parents_unknown(&orphan.section)),
            }
        }
        if !tags.is_empty() {
            self.changes.touch(tags);
        }
    }

    /// What changes for an item of `section` whose parents are not known:
    /// its section, and the whole server, under which they are.
    fn parents_unknown(&self, section: &str) -> [Tag; 2] {
        [
            Tag::section(&self.server, section),
            Tag::server(&self.server),
        ]
    }

    /// Ask for `orphan`'s parents, unless it waits already; its section
    /// and its server change at once if too many wait.
    fn ask(&self, orphan: Orphan, orphans: &mpsc::Sender<Orphan>) {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.contains(&orphan.item) {
            return;
        }
        let (item, section) = (orphan.item.clone(), orphan.section.clone());
        match orphans.try_send(orphan) {
            Ok(()) => {
                waiting.insert(item);
            }
            Err(_) => {
                drop(waiting);
                self.changes.touch(self.parents_unknown(&section));
            }
        }
    }

    /// Follow the stream, reconnecting as it drops.
    async fn stream(&self, orphans: &mpsc::Sender<Orphan>) {
        let mut follower = Follower::looking_up(&self.server);
        let mut wait = self.first_wait;
        let mut first = true;
        let mut refusals = Refusals::default();
        loop {
            if !first {
                self.stats.reconnects.fetch_add(1, Ordering::Relaxed);
            }
            first = false;
            let began = Instant::now();
            let dropped = self.follow(&mut follower, orphans).await;
            if began.elapsed() >= STEADY_AFTER {
                wait = self.first_wait;
            }
            let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
            match dropped {
                Dropped::Refused(status) if refusals.refused(status) => tracing::warn!(
                    server = %self.server,
                    status,
                    wait_ms,
                    "the Plex server refused its event stream; said once until it changes"
                ),
                Dropped::Refused(status) => tracing::debug!(
                    server = %self.server,
                    status,
                    wait_ms,
                    "the Plex server refused its event stream again"
                ),
                why => {
                    refusals.other();
                    tracing::info!(
                    server = %self.server,
                    why = why.as_str(),
                    wait_ms,
                    "a Plex event stream dropped: reconnecting"
                    );
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT.max(self.first_wait));
        }
    }

    /// One connection, read until it drops.
    async fn follow(&self, follower: &mut Follower, orphans: &mpsc::Sender<Orphan>) -> Dropped {
        let mut request = self
            .http
            .get(&self.url)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(token) = &self.token {
            request = request.header("X-Plex-Token", token);
        }
        // The headers in as long as a silence is allowed: a PMS, or a
        // proxy, that takes the connection and never answers is dropped
        // and followed again, as a silent stream is.
        let mut response = match tokio::time::timeout(self.silent_after, request.send()).await {
            Err(_) => return Dropped::Silent,
            Ok(Err(_)) => return Dropped::Unreachable,
            Ok(Ok(response)) => response,
        };
        if !response.status().is_success() {
            return Dropped::Refused(response.status().as_u16());
        }
        // Before it is counted as up: a read once it is up is after it.
        self.changes.touch(follower.connected());
        // Down again however this connection ends, its task aborted too.
        let _up = Up::of(&self.changes, &self.server, &self.stats.connected);
        tracing::info!(server = %self.server, "following a Plex server's events");
        let mut frames = Frames::default();
        loop {
            let chunk = match tokio::time::timeout(self.silent_after, response.chunk()).await {
                Err(_) => return Dropped::Silent,
                Ok(Err(_)) => return Dropped::Unreachable,
                Ok(Ok(None)) => return Dropped::Ended,
                Ok(Ok(Some(chunk))) => chunk,
            };
            let Ok(read) = frames.push(&chunk) else {
                self.stats.too_long.fetch_add(1, Ordering::Relaxed);
                return Dropped::Unreachable;
            };
            for frame in read {
                self.event(&frame, follower, orphans);
            }
        }
    }

    /// One event: counted, read, and its tags changed.
    fn event(&self, frame: &Frame, follower: &mut Follower, orphans: &mpsc::Sender<Orphan>) {
        let kind = EventKind::of(&frame.event);
        self.stats.events[kind.index()].fetch_add(1, Ordering::Relaxed);
        match read(frame) {
            Ok(notice) => {
                let kept = self.kept.items();
                let tags = follower.follow(&notice, kept.as_deref().map(|k| k as &dyn Parents));
                if !tags.is_empty() {
                    self.changes.touch(tags);
                }
                for orphan in follower.take_orphans() {
                    self.ask(orphan, orphans);
                }
            }
            // The parser's own message may quote the event: only its type.
            Err(e) => {
                self.stats.unparsed.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(server = %self.server, kind = e.kind, "a Plex event did not parse");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PMS that refuses the stream at each reconnect is warned of
    /// once, until its answer changes or the stream drops another way.
    #[test]
    fn a_refusal_is_warned_of_once_until_it_changes() {
        let mut refusals = Refusals::default();
        assert!(refusals.refused(404));
        assert!(!refusals.refused(404));
        assert!(!refusals.refused(404));
        assert!(refusals.refused(401), "another status");
        assert!(refusals.refused(404));
        refusals.other();
        assert!(refusals.refused(404), "after another drop");
    }
}
