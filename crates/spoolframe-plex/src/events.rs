//! Plex's notification stream (RFC-007), as `/:/eventsource/notifications`
//! sends it, and the tags ([`crate::changes`]) each event changes.
//!
//! The stream is Server-Sent Events: an `event:` line naming the type, a
//! `data:` line of JSON, then a blank line. The API is not documented:
//! what is read here is what production recordings show, and an event
//! that does not parse is counted and left alone.
//!
//! What the recordings showed (2026-12-07):
//! - `TimelineEntry` is one object over EventSource (the WebSocket form is
//!   reported to send an array; both are read), and `sectionID` and
//!   `itemID` are strings.
//! - A film added goes through states 0, 1 and 4 to 5; a metadata refresh
//!   (an edit) sends 5, 4, 5. A done add and a done edit look the same,
//!   so a done entry changes what either would.
//! - Extras come with `sectionID` -1 and type 12: not a library change.
//! - `library.update.section` activities carry `Context.librarySectionID`
//!   from their first `updated` on; their `started` has none. A scan's
//!   item can be done after its section's activity ended.
//! - No other activity named a section or an item.
//! - No timeline entry carried `parentItemID` or `rootItemID` (review of
//!   PR #87): an episode's, a season's, an album's or a track's parents
//!   are looked up in what was read of its server ([`Parents`]): the
//!   parents of each child read, in a listing of its parent's or alone.
//!   What is under them changes. One never read (a new episode always
//!   is) is an [`Orphan`]: a listener asks Plex for its parents, in one
//!   read for many ([`crate::listen`]), and what is under them changes
//!   then. A follower that asks nobody changes its section at once
//!   instead. The parents an entry names are still read, should a Plex
//!   send them.
//!
//! Only `timeline` and `activity` events change anything. A reconnect
//! changes the whole server ([`Follower::connected`]): nothing is replayed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::changes::Tag;

/// The `identifier` of a library change: other timeline entries are not.
const LIBRARY: &str = "com.plexapp.plugins.library";

/// A timeline entry's state once Plex has done with an item.
const DONE: i64 = 5;

/// A timeline entry's state for an item deleted. Not seen live yet: from
/// the RFC's sources (Tautulli, python-plexapi).
const DELETED: i64 = 9;

/// The activity type of a section's scan.
const SCAN: &str = "library.update.section";

/// The most scans followed at once: Plex runs one per section at a time.
const SCANS_FOLLOWED: usize = 64;

/// How long a scan may say nothing before it is taken as ended unseen:
/// its `ended` lost, as the stream dropped a frame or Plex never sent
/// it. Plex sends a scan's `updated` every few seconds while it runs, so
/// ten minutes of silence is not a scan still going; and what it held
/// back (its section, recently added, people) would otherwise wait for
/// the next reconnect.
pub const SCAN_LOST_AFTER: Duration = Duration::from_secs(10 * 60);

/// How many items of one server may change within [`BURST`] before the
/// rest change the whole server instead: a scan that adds a whole library
/// would otherwise leave a tag per item in the table of changes for as
/// long as it remembers ([`crate::changes::FORGOTTEN_AFTER`]). Past it,
/// no item's tag is written for the rest of the burst, nor its parents
/// looked up. The server's tag changes once as the burst passes it, and
/// once more as the burst ends if items changed since; in a scan, once
/// as the scan ends. Each change of the server drops all its caches and
/// tells every app `every_item`, so not once per item.
pub const FOLD_AFTER: usize = 200;

/// The window [`FOLD_AFTER`] counts within.
pub const BURST: Duration = Duration::from_secs(60);

/// The longest line, and the largest event, a stream may send: a
/// timeline or activity event is a few hundred bytes. Past it the stream
/// is dropped, rather than its buffer growing without bound.
pub const MOST_BYTES: usize = 1 << 20;

/// Plex's types of item, as a timeline entry's `type` says them.
pub(crate) const SEASON: i64 = 3;
pub(crate) const EPISODE: i64 = 4;
pub(crate) const ALBUM: i64 = 9;
pub(crate) const TRACK: i64 = 10;

/// The types whose change changes what is under a show or an artist.
const CHILD_TYPES: [i64; 4] = [SEASON, EPISODE, ALBUM, TRACK];

/// Where the parents of an item are looked up, as Plex's events name
/// none: the items kept of its server ([`crate::KeptItems`]).
pub trait Parents {
    /// The keys of `item`'s parent and grandparent, for an item of Plex
    /// type `kind`, if they are known.
    fn parents(&self, item: &str, kind: i64) -> Option<Vec<String>>;
}

/// An item whose parents were not known as its event came: what a
/// listener asks Plex for ([`Follower::take_orphans`]). Until then, its
/// section stands for nothing above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub item: String,
    pub section: String,
}

/// The types of event, as the metrics name them: a fixed list, every
/// other under [`EventKind::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    Timeline,
    Activity,
    Playing,
    Progress,
    Ping,
    Status,
    Reachability,
    Account,
    Preference,
    BackgroundProcessingQueue,
    Transcode,
    Other,
}

impl EventKind {
    pub const ALL: [Self; 12] = [
        Self::Timeline,
        Self::Activity,
        Self::Playing,
        Self::Progress,
        Self::Ping,
        Self::Status,
        Self::Reachability,
        Self::Account,
        Self::Preference,
        Self::BackgroundProcessingQueue,
        Self::Transcode,
        Self::Other,
    ];

    /// The kind an `event:` line names.
    pub fn of(name: &str) -> Self {
        match name {
            "timeline" => Self::Timeline,
            "activity" => Self::Activity,
            "playing" => Self::Playing,
            "progress" => Self::Progress,
            "ping" => Self::Ping,
            "status" => Self::Status,
            "reachability" => Self::Reachability,
            "account" => Self::Account,
            "preference" => Self::Preference,
            "backgroundProcessingQueue" => Self::BackgroundProcessingQueue,
            "transcodeSession.update" | "transcodeSession.end" | "transcodeSession.start" => {
                Self::Transcode
            }
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeline => "timeline",
            Self::Activity => "activity",
            Self::Playing => "playing",
            Self::Progress => "progress",
            Self::Ping => "ping",
            Self::Status => "status",
            Self::Reachability => "reachability",
            Self::Account => "account",
            Self::Preference => "preference",
            Self::BackgroundProcessingQueue => "background_processing_queue",
            Self::Transcode => "transcode",
            Self::Other => "other",
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// One event as the stream framed it: its type and its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub event: String,
    pub data: String,
}

/// Server-Sent Events framing: bytes in, events out. A frame split across
/// chunks waits for the rest, up to [`MOST_BYTES`].
#[derive(Debug, Default)]
pub struct Frames {
    /// What is not a whole line yet.
    pending: Vec<u8>,
    event: String,
    data: Vec<String>,
    /// The bytes of `data` so far.
    data_bytes: usize,
}

/// A line or an event longer than [`MOST_BYTES`]: the stream is not one
/// to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a Plex event stream sent more than {MOST_BYTES} bytes in one line or event")]
pub struct TooLong;

impl Frames {
    /// The events `chunk` completes, or [`TooLong`] once a line or an
    /// event passes [`MOST_BYTES`]. After that the framing is lost: the
    /// stream is dropped.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, TooLong> {
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            if end > MOST_BYTES {
                return Err(TooLong);
            }
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.event.is_empty() || !self.data.is_empty() {
                    self.data_bytes = 0;
                    frames.push(Frame {
                        event: std::mem::take(&mut self.event),
                        data: std::mem::take(&mut self.data).join("\n"),
                    });
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.event = value.to_owned(),
                "data" => {
                    self.data_bytes += value.len() + 1;
                    if self.data_bytes > MOST_BYTES {
                        return Err(TooLong);
                    }
                    self.data.push(value.to_owned());
                }
                _ => {}
            }
        }
        if self.pending.len() > MOST_BYTES {
            return Err(TooLong);
        }
        Ok(frames)
    }
}

/// An event read: the type, and what the code reads of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Timeline(Vec<Entry>),
    Activity(Activity),
    /// Any other type: read for its type alone.
    Other(EventKind),
}

/// A timeline entry: an item's state, by section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub identifier: String,
    pub section: i64,
    pub item: String,
    pub parent: Option<String>,
    pub root: Option<String>,
    /// Plex's type of item: 1 a film, 2 a show, 3 a season, 4 an
    /// episode, 8 an artist, 9 an album, 10 a track, 12 an extra.
    pub kind: Option<i64>,
    pub state: i64,
}

/// An activity's start, progress or end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    /// `started`, `updated` or `ended`.
    pub event: String,
    pub uuid: String,
    pub kind: String,
    pub section: Option<String>,
    pub item: Option<String>,
}

/// Why an event was not read.
#[derive(Debug, thiserror::Error)]
#[error("a Plex {kind} event did not parse: {message}")]
pub struct Unparsed {
    pub kind: &'static str,
    message: String,
}

/// A key Plex sends as text or as a number.
#[derive(Deserialize)]
#[serde(untagged)]
enum Key {
    Text(String),
    Number(i64),
}

impl Key {
    fn text(self) -> String {
        match self {
            Key::Text(t) => t,
            Key::Number(n) => n.to_string(),
        }
    }
}

/// One object, or several.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    Many(Vec<T>),
    One(T),
}

#[derive(Deserialize)]
struct TimelineWire {
    #[serde(rename = "TimelineEntry")]
    entries: OneOrMany<EntryWire>,
}

#[derive(Deserialize)]
struct EntryWire {
    #[serde(default)]
    identifier: String,
    #[serde(rename = "sectionID")]
    section: Key,
    #[serde(rename = "itemID")]
    item: Key,
    #[serde(rename = "parentItemID", default)]
    parent: Option<Key>,
    #[serde(rename = "rootItemID", default)]
    root: Option<Key>,
    #[serde(rename = "type", default)]
    kind: Option<i64>,
    state: i64,
}

#[derive(Deserialize)]
struct ActivityWire {
    #[serde(rename = "ActivityNotification")]
    notification: ActivityNotificationWire,
}

#[derive(Deserialize)]
struct ActivityNotificationWire {
    event: String,
    uuid: String,
    #[serde(rename = "Activity")]
    activity: ActivityBodyWire,
}

#[derive(Deserialize)]
struct ActivityBodyWire {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "Context", default)]
    context: Option<ContextWire>,
}

#[derive(Deserialize)]
struct ContextWire {
    #[serde(rename = "librarySectionID", default)]
    section: Option<Key>,
    /// Not seen live: an activity about one item is reported to name it.
    #[serde(rename = "ratingKey", default)]
    item: Option<Key>,
}

/// What `frame` says, as far as the code reads it.
pub fn read(frame: &Frame) -> Result<Notice, Unparsed> {
    let kind = EventKind::of(&frame.event);
    let unparsed = |e: serde_json::Error| Unparsed {
        kind: kind.as_str(),
        message: e.to_string(),
    };
    match kind {
        EventKind::Timeline => {
            let wire: TimelineWire = serde_json::from_str(&frame.data).map_err(unparsed)?;
            let entries = match wire.entries {
                OneOrMany::Many(many) => many,
                OneOrMany::One(one) => vec![one],
            };
            Ok(Notice::Timeline(
                entries
                    .into_iter()
                    .map(|e| Entry {
                        identifier: e.identifier,
                        section: e.section.text().parse().unwrap_or(-1),
                        item: e.item.text(),
                        parent: e.parent.map(Key::text),
                        root: e.root.map(Key::text),
                        kind: e.kind,
                        state: e.state,
                    })
                    .collect(),
            ))
        }
        EventKind::Activity => {
            let wire: ActivityWire = serde_json::from_str(&frame.data).map_err(unparsed)?;
            let n = wire.notification;
            let (section, item) = n
                .activity
                .context
                .map_or((None, None), |c| (c.section, c.item));
            Ok(Notice::Activity(Activity {
                event: n.event,
                uuid: n.uuid,
                kind: n.activity.kind,
                section: section.map(Key::text),
                item: item.map(Key::text),
            }))
        }
        other => Ok(Notice::Other(other)),
    }
}

/// A scan under way: its section, once it says; whether an item was
/// added or deleted in it, which changes recently added and people too;
/// and when it last said anything.
#[derive(Debug)]
struct Scan {
    section: Option<String>,
    lists: bool,
    /// An item of it came past [`FOLD_AFTER`]: its server changes as it
    /// ends.
    folded: bool,
    heard: Instant,
}

impl Scan {
    fn new(now: Instant) -> Self {
        Self {
            section: None,
            lists: false,
            folded: false,
            heard: now,
        }
    }

    /// What it held back: its section, and the lists an item done in it
    /// changes; nothing, if no item was done in it. Plex rescans every
    /// section every 20 to 45 minutes, and one that finds nothing changes
    /// nothing.
    fn held(self, server: &str) -> Vec<Tag> {
        if !self.lists {
            return Vec::new();
        }
        let mut tags: Vec<Tag> = self
            .section
            .iter()
            .map(|section| Tag::section(server, section))
            .collect();
        tags.extend([Tag::Recent, Tag::People]);
        if self.folded {
            tags.push(Tag::server(server));
        }
        tags
    }
}

/// The items of the server changed lately: since when, how many, and
/// what of them past [`FOLD_AFTER`] its server's tag does not cover yet.
#[derive(Debug)]
struct Burst {
    began: Instant,
    items: usize,
    /// The server's tag changed in it.
    told: bool,
    /// An item past [`FOLD_AFTER`] came, out of a scan, since the
    /// server's tag changed: it changes again as the burst ends.
    owed: bool,
}

impl Burst {
    fn new(now: Instant) -> Self {
        Self {
            began: now,
            items: 0,
            told: false,
            owed: false,
        }
    }
}

/// One Plex server's events turned into the tags they change. During a
/// scan, an item's own tags change as its event comes; recently added and
/// people change once, as the scan ends, so a large scan does not have
/// each list read again at every item. The section waits for the end too,
/// unless the item is under a show or an artist whose parents are not
/// known. A scan that says nothing for [`SCAN_LOST_AFTER`] is taken as
/// ended.
#[derive(Debug)]
pub struct Follower {
    server: String,
    scans: HashMap<String, Scan>,
    burst: Option<Burst>,
    /// Whether its orphans are asked for ([`Self::looking_up`]), rather
    /// than changing their section.
    looks_up: bool,
    orphans: Vec<Orphan>,
}

impl Follower {
    /// A follower whose orphans change their section at once.
    pub fn new(server: &str) -> Self {
        Self {
            server: server.to_owned(),
            scans: HashMap::new(),
            burst: None,
            looks_up: false,
            orphans: Vec::new(),
        }
    }

    /// A follower whose orphans are left for its caller to look up
    /// ([`Self::take_orphans`]): the caller changes what is under their
    /// parents once found, or their section if not.
    pub fn looking_up(server: &str) -> Self {
        Self {
            looks_up: true,
            ..Self::new(server)
        }
    }

    /// The orphans its events named since last asked, when it is
    /// [`Self::looking_up`].
    pub fn take_orphans(&mut self) -> Vec<Orphan> {
        std::mem::take(&mut self.orphans)
    }

    /// The stream (re)connected: anything may have changed while it was
    /// down, and the scans it followed may have ended unseen; what they
    /// held back changes now.
    pub fn connected(&mut self) -> Vec<Tag> {
        let mut tags = vec![Tag::server(&self.server)];
        for (_, scan) in self.scans.drain() {
            tags.extend(scan.held(&self.server));
        }
        self.burst = None;
        tags
    }

    /// The tags `notice` changes now, an item's parents looked up in
    /// `parents`.
    pub fn follow(&mut self, notice: &Notice, parents: Option<&dyn Parents>) -> Vec<Tag> {
        self.follow_at(notice, Instant::now(), parents)
    }

    /// The tags `notice`, come at `now`, changes: a scan lost by then
    /// changes what it held back first.
    pub fn follow_at(
        &mut self,
        notice: &Notice,
        now: Instant,
        parents: Option<&dyn Parents>,
    ) -> Vec<Tag> {
        let mut tags = self.lost(now);
        tags.extend(self.settle(now));
        match notice {
            Notice::Timeline(entries) => {
                for entry in entries {
                    tags.extend(self.entry(entry, now, parents));
                }
            }
            Notice::Activity(activity) => tags.extend(self.activity(activity, now)),
            Notice::Other(_) => {}
        }
        tags
    }

    /// The scans that said nothing for [`SCAN_LOST_AFTER`] by `now`, let
    /// go, and what they held back.
    fn lost(&mut self, now: Instant) -> Vec<Tag> {
        let server = &self.server;
        self.scans
            .extract_if(|_, scan| now.saturating_duration_since(scan.heard) >= SCAN_LOST_AFTER)
            .flat_map(|(_, scan)| {
                tracing::debug!(server = %server, "a Plex scan said nothing for ten minutes: taken as ended");
                scan.held(server)
            })
            .collect()
    }

    /// The burst ended by `now`: its server, if items past
    /// [`FOLD_AFTER`] came since the server's tag last changed. A ping
    /// comes every ten seconds, so it is not left owed long.
    fn settle(&mut self, now: Instant) -> Vec<Tag> {
        let Some(burst) = &self.burst else {
            return Vec::new();
        };
        if now.saturating_duration_since(burst.began) < BURST {
            return Vec::new();
        }
        let owed = burst.owed;
        self.burst = None;
        if owed {
            vec![Tag::server(&self.server)]
        } else {
            Vec::new()
        }
    }

    /// Whether one more item of the server changing at `now` passes
    /// [`FOLD_AFTER`] in its [`BURST`].
    fn folds(&mut self, now: Instant) -> bool {
        let burst = self.burst.get_or_insert_with(|| Burst::new(now));
        if now.saturating_duration_since(burst.began) >= BURST {
            *burst = Burst::new(now);
        }
        burst.items += 1;
        burst.items > FOLD_AFTER
    }

    /// The tags of an item past [`FOLD_AFTER`], out of a scan: its server,
    /// the first time in the burst; nothing after, its server owed as the
    /// burst ends.
    fn folded(&mut self) -> Vec<Tag> {
        let Some(burst) = &mut self.burst else {
            return Vec::new();
        };
        if burst.told {
            burst.owed = true;
            return Vec::new();
        }
        burst.told = true;
        burst.owed = false;
        vec![Tag::server(&self.server), Tag::Recent, Tag::People]
    }

    fn entry(&mut self, entry: &Entry, now: Instant, parents: Option<&dyn Parents>) -> Vec<Tag> {
        if entry.identifier != LIBRARY || entry.section <= 0 {
            return Vec::new();
        }
        let server = &self.server;
        let mut tags = match entry.state {
            DONE => vec![Tag::item(server, &entry.item)],
            DELETED => vec![
                Tag::item(server, &entry.item),
                Tag::children(server, &entry.item),
            ],
            _ => return Vec::new(),
        };
        let section = entry.section.to_string();
        let mut scanning = false;
        for scan in self.scans.values_mut() {
            if scan.section.as_deref() == Some(section.as_str()) {
                scan.lists = true;
                scan.heard = now;
                scanning = true;
            }
        }
        if self.folds(now) {
            // The whole server covers the item, what is above it and its
            // section: once as the burst passes the fold, or as its scan
            // ends, and nothing is looked up.
            if !scanning {
                return self.folded();
            }
            for scan in self.scans.values_mut() {
                if scan.section.as_deref() == Some(section.as_str()) {
                    scan.folded = true;
                }
            }
            return Vec::new();
        }
        let server = &self.server;
        let named: Vec<&String> = [&entry.parent, &entry.root].into_iter().flatten().collect();
        // Under a show or an artist Plex did not name: looked up in the
        // items kept, else asked for, else its section changes now.
        let mut orphan = false;
        if named.is_empty()
            && let Some(kind) = entry.kind.filter(|kind| CHILD_TYPES.contains(kind))
        {
            match parents.and_then(|p| p.parents(&entry.item, kind)) {
                Some(found) => tags.extend(found.iter().map(|key| Tag::children(server, key))),
                None if self.looks_up => self.orphans.push(Orphan {
                    item: entry.item.clone(),
                    section: section.clone(),
                }),
                None => orphan = true,
            }
        }
        tags.extend(named.into_iter().map(|key| Tag::children(server, key)));
        if !scanning || orphan {
            tags.push(Tag::section(server, &section));
        }
        if !scanning {
            tags.extend([Tag::Recent, Tag::People]);
        }
        tags
    }

    fn activity(&mut self, activity: &Activity, now: Instant) -> Vec<Tag> {
        if activity.kind == SCAN {
            return self.scan(activity, now);
        }
        if activity.event != "ended" {
            return Vec::new();
        }
        let server = &self.server;
        let mut tags = Vec::new();
        if let Some(section) = &activity.section {
            tags.push(Tag::section(server, section));
        }
        if let Some(item) = &activity.item {
            tags.push(Tag::item(server, item));
        }
        tags
    }

    fn scan(&mut self, activity: &Activity, now: Instant) -> Vec<Tag> {
        match activity.event.as_str() {
            "ended" => {
                let mut scan = self
                    .scans
                    .remove(&activity.uuid)
                    .unwrap_or_else(|| Scan::new(now));
                if activity.section.is_some() {
                    scan.section = activity.section.clone();
                }
                scan.held(&self.server)
            }
            _ => {
                if !self.scans.contains_key(&activity.uuid) && self.scans.len() >= SCANS_FOLLOWED {
                    return Vec::new();
                }
                let scan = self
                    .scans
                    .entry(activity.uuid.clone())
                    .or_insert_with(|| Scan::new(now));
                scan.heard = now;
                if activity.section.is_some() {
                    scan.section = activity.section.clone();
                }
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests;
