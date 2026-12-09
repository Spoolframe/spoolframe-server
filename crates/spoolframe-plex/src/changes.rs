//! What changed in Plex, and when (RFC-007): each cached entry is tagged
//! with what it was built from, and this table says when each tag last
//! changed. An entry older than the last change of any of its tags is not
//! used.
//!
//! Time here is a counter, not a clock: [`Changes::stamp`] reads it, and
//! [`Changes::touch`] moves it on and writes the new value against each
//! tag it is given. An answer is stamped as its read **starts**, so a
//! read under way as a change comes is out of date when it is stored,
//! with no generation for the whole cache and no scan of it. Nothing is
//! emptied: an entry found out of date is only not used, and goes as its
//! cache's time or size limit lets it go.
//!
//! Whoever follows the changes ([`Changes::subscribe`]) is told each
//! touch's tags as it is made: the server tells apps what changed from
//! it.
//!
//! The table holds a tag only once it changed. A change older than
//! [`FORGOTTEN_AFTER`] is let go: no cache keeps an entry that long, so
//! nothing stamped before it is still kept.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The longest any cache that follows this table may keep an entry,
/// measured from when its read began: a paired server's kept show or
/// artist walk, and the most `federation.walk_reuse_secs` is held to.
/// Every cache's lifetime must stay within it, as tests in each crate
/// check: an entry kept past [`FORGOTTEN_AFTER`] could outlive the change
/// that made it out of date, and be used again.
pub const LONGEST_KEPT: Duration = Duration::from_secs(6 * 60 * 60);

/// How much longer than [`LONGEST_KEPT`] a change is remembered: a read
/// is stamped before its own clock starts, and the table is pruned only
/// every [`PRUNE_EVERY`].
const MARGIN: Duration = Duration::from_secs(60 * 60);

/// How long a change is remembered: no entry stamped before it is still
/// kept by then. Kept short, as every tag touched stays this long.
pub const FORGOTTEN_AFTER: Duration =
    Duration::from_secs(LONGEST_KEPT.as_secs() + MARGIN.as_secs());

/// How often the changes past [`FORGOTTEN_AFTER`] are looked for.
const PRUNE_EVERY: Duration = Duration::from_secs(10 * 60);

/// The most tags the table remembers. Past it, every item, children and
/// section tag is folded into its server's: an entry tagged with any of
/// them carries its server's tag too, so it stays out of date. No path,
/// a flush loop or a long burst of events, grows the table without
/// bound, and a fold costs the servers' caches once.
pub const MOST_TAGS: usize = 50_000;

/// How many touches wait for a follower that is behind: past it, it is
/// told it missed some, and takes everything as changed.
const TOLD_WAITING: usize = 1024;

/// The tags of one touch, as its followers are told them.
pub type Touched = Arc<[Tag]>;

/// What a cached entry was built from. Each Plex thing names the server
/// it is on: the config's id for it, as the server's ids carry it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Tag {
    /// An item by its rating key: it, its details, its external ids, and
    /// that it was not found.
    Item { server: String, key: String },
    /// What is under an item: a show's seasons and episodes, a season's
    /// episodes, an artist's albums, an album's tracks.
    Children { server: String, key: String },
    /// A library section, by its key: its pages, walks and filter values.
    Section { server: String, key: String },
    /// Recently added, across every server.
    Recent,
    /// A person's items, across every server.
    People,
    /// Everything read from one server.
    Server(String),
}

/// The kinds of [`Tag`], as the metrics name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagKind {
    Item,
    Children,
    Section,
    Recent,
    People,
    Server,
}

impl TagKind {
    pub const ALL: [Self; 6] = [
        Self::Item,
        Self::Children,
        Self::Section,
        Self::Recent,
        Self::People,
        Self::Server,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Children => "children",
            Self::Section => "section",
            Self::Recent => "recent",
            Self::People => "people",
            Self::Server => "server",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

impl Tag {
    pub fn item(server: &str, key: &str) -> Self {
        Self::Item {
            server: server.to_owned(),
            key: key.to_owned(),
        }
    }

    pub fn children(server: &str, key: &str) -> Self {
        Self::Children {
            server: server.to_owned(),
            key: key.to_owned(),
        }
    }

    pub fn section(server: &str, key: &str) -> Self {
        Self::Section {
            server: server.to_owned(),
            key: key.to_owned(),
        }
    }

    pub fn server(server: &str) -> Self {
        Self::Server(server.to_owned())
    }

    pub fn kind(&self) -> TagKind {
        match self {
            Self::Item { .. } => TagKind::Item,
            Self::Children { .. } => TagKind::Children,
            Self::Section { .. } => TagKind::Section,
            Self::Recent => TagKind::Recent,
            Self::People => TagKind::People,
            Self::Server(_) => TagKind::Server,
        }
    }
}

/// When a read started, on the table's counter. The default is before
/// any change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp(u64);

/// A cached value, and when its read began: on the clock, for its age,
/// and on the table's counter, for what changed since. Each cache keeps
/// these in its own storage.
#[derive(Debug, Clone)]
pub struct Stamped<V> {
    pub at: Instant,
    pub stamp: Stamp,
    pub value: V,
}

impl<V> Stamped<V> {
    pub fn new(at: Instant, stamp: Stamp, value: V) -> Self {
        Self { at, stamp, value }
    }

    /// Whether it may be used now: younger than `max_age`, and none of
    /// `tags` changed since its read began.
    pub fn usable(&self, changes: &Changes, tags: &[Tag], max_age: Duration) -> bool {
        self.usable_at(changes, tags, Instant::now(), max_age)
    }

    /// [`Self::usable`], as if it were `now`: for a cache on a clock of
    /// its own.
    pub fn usable_at(
        &self,
        changes: &Changes,
        tags: &[Tag],
        now: Instant,
        max_age: Duration,
    ) -> bool {
        now.saturating_duration_since(self.at) < max_age && changes.fresh(self.stamp, tags)
    }
}

struct Table {
    /// The counter: moved on by each touch.
    now: u64,
    /// Each tag's last change, and when it was, for letting it go.
    changed: HashMap<Tag, (u64, Instant)>,
    pruned: Instant,
}

/// When each tag last changed: one table for every cache, shared by every
/// Plex catalog of the server and the caches above them.
pub struct Changes {
    table: Mutex<Table>,
    /// The table's counter, mirrored, so a stamp takes no lock. Written
    /// under the lock, after the tags it stands for.
    now: AtomicU64,
    /// Entries found out of date, by the kind of the tag that made them so.
    stale: [AtomicU64; TagKind::ALL.len()],
    /// Each touch's tags, for whoever follows them.
    told: tokio::sync::broadcast::Sender<Touched>,
    /// The servers whose event stream is up now: only their changes are
    /// told as they happen.
    following: Mutex<HashSet<String>>,
}

impl Default for Changes {
    fn default() -> Self {
        Self {
            table: Mutex::new(Table {
                now: 0,
                changed: HashMap::new(),
                pruned: Instant::now(),
            }),
            now: AtomicU64::new(0),
            stale: Default::default(),
            told: tokio::sync::broadcast::Sender::new(TOLD_WAITING),
            following: Mutex::default(),
        }
    }
}

impl std::fmt::Debug for Changes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Changes")
            .field("tags", &self.lock().changed.len())
            .finish()
    }
}

impl Changes {
    /// A table of its own, for a catalog nothing tells of changes.
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// A poisoned lock still holds a whole table: each change is written
    /// at once.
    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Now, for a read that starts now.
    pub fn stamp(&self) -> Stamp {
        Stamp(self.now.load(Ordering::Acquire))
    }

    /// Whether nothing at all changed since `stamp`: then no entry
    /// stamped so is out of date, whatever its tags.
    pub fn quiet_since(&self, stamp: Stamp) -> bool {
        self.now.load(Ordering::Acquire) == stamp.0
    }

    /// `tags` changed now: an entry tagged with any of them and stamped
    /// before now is not used again. Its followers are told, after the
    /// table: a read they start then is of what is new.
    pub fn touch(&self, tags: impl IntoIterator<Item = Tag>) {
        let tags: Touched = tags.into_iter().collect();
        let at = Instant::now();
        {
            let mut table = self.lock();
            table.now += 1;
            let now = table.now;
            for tag in tags.iter() {
                table.changed.insert(tag.clone(), (now, at));
            }
            if table.changed.len() > MOST_TAGS {
                fold(&mut table.changed, now, at);
            }
            self.now.store(now, Ordering::Release);
            if at.saturating_duration_since(table.pruned) >= PRUNE_EVERY {
                table.pruned = at;
                table.changed.retain(|_, (_, changed)| {
                    at.saturating_duration_since(*changed) < FORGOTTEN_AFTER
                });
            }
        }
        // Nobody following is nobody to tell.
        let _ = self.told.send(tags);
    }

    /// Whether server `server`'s event stream is up now, so its changes
    /// are told as they happen: a cache may keep its entries longer than
    /// it would with no word of them only while this holds (RFC-007:
    /// while a stream is down, today's limits).
    pub fn following(&self, server: &str) -> bool {
        self.following
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(server)
    }

    /// Server `server`'s event stream is up, or not.
    pub fn set_following(&self, server: &str, up: bool) {
        let mut following = self
            .following
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if up {
            following.insert(server.to_owned());
        } else {
            following.remove(server);
        }
    }

    /// Each touch's tags from now on, as it is made. One that falls more
    /// than [`TOLD_WAITING`] behind is told how many it missed.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Touched> {
        self.told.subscribe()
    }

    /// Whether an entry stamped `stamp` and tagged `tags` may be used: none
    /// of its tags changed since. One that may not is counted by the kind
    /// of the first tag that changed.
    pub fn fresh(&self, stamp: Stamp, tags: &[Tag]) -> bool {
        match self.changed(stamp, tags) {
            None => true,
            Some(kind) => {
                self.stale[kind.index()].fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Whether a read under way, begun at the stamp it is given, may be
    /// joined by a caller after `tags`: none of them changed since it
    /// began. Not counted: no cached entry was found out of date.
    pub fn joins<'a>(&'a self, tags: &'a [Tag]) -> impl Fn(&Stamp) -> bool + 'a {
        move |began| self.changed(*began, tags).is_none()
    }

    /// The kind of the first of `tags` that changed since `stamp`.
    fn changed(&self, stamp: Stamp, tags: &[Tag]) -> Option<TagKind> {
        if self.quiet_since(stamp) {
            return None;
        }
        let table = self.lock();
        tags.iter()
            .find(|tag| table.changed.get(tag).is_some_and(|(at, _)| *at > stamp.0))
            .map(Tag::kind)
    }

    /// Entries found out of date so far, by tag kind, in
    /// [`TagKind::ALL`]'s order.
    pub fn stale_counts(&self) -> [(TagKind, u64); TagKind::ALL.len()] {
        TagKind::ALL.map(|kind| (kind, self.stale[kind.index()].load(Ordering::Relaxed)))
    }

    /// How many tags are remembered now.
    pub fn len(&self) -> usize {
        self.lock().changed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Let go changes as if `at` were now: a test's way to a day later.
    #[cfg(test)]
    fn prune_at(&self, at: Instant) {
        let mut table = self.lock();
        table
            .changed
            .retain(|_, (_, changed)| at.saturating_duration_since(*changed) < FORGOTTEN_AFTER);
    }
}

/// `changed`'s item, children and section tags let go, each server they
/// named changed at `now` instead: what any of them made out of date, its
/// server's tag still does, as `now` is no earlier than any of them.
fn fold(changed: &mut HashMap<Tag, (u64, Instant)>, now: u64, at: Instant) {
    let mut servers = Vec::new();
    changed.retain(|tag, _| match tag {
        Tag::Item { server, .. } | Tag::Children { server, .. } | Tag::Section { server, .. } => {
            if !servers.contains(server) {
                servers.push(server.clone());
            }
            false
        }
        Tag::Recent | Tag::People | Tag::Server(_) => true,
    });
    for server in servers {
        changed.insert(Tag::Server(server), (now, at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_stamped_before_a_change_of_its_tag_is_out_of_date() {
        let changes = Changes::default();
        let tags = [Tag::item("1", "12"), Tag::server("1")];
        let before = changes.stamp();
        assert!(changes.fresh(before, &tags));
        changes.touch([Tag::item("1", "12")]);
        assert!(!changes.fresh(before, &tags));
        assert!(
            changes.fresh(changes.stamp(), &tags),
            "read after the change"
        );
    }

    #[test]
    fn a_change_of_another_tag_leaves_an_entry_alone() {
        let changes = Changes::default();
        let before = changes.stamp();
        changes.touch([
            Tag::item("1", "13"),
            Tag::item("2", "12"),
            Tag::section("1", "4"),
            Tag::server("2"),
        ]);
        assert!(changes.fresh(before, &[Tag::item("1", "12"), Tag::server("1")]));
    }

    #[test]
    fn out_of_date_entries_are_counted_by_the_kind_of_tag() {
        let changes = Changes::default();
        let before = changes.stamp();
        changes.touch([Tag::section("1", "2"), Tag::Recent]);
        assert!(!changes.fresh(before, &[Tag::section("1", "2")]));
        assert!(!changes.fresh(before, &[Tag::Recent]));
        assert!(!changes.fresh(before, &[Tag::Recent]));
        let counts: HashMap<_, _> = changes.stale_counts().into_iter().collect();
        assert_eq!(counts[&TagKind::Section], 1);
        assert_eq!(counts[&TagKind::Recent], 2);
        assert_eq!(counts[&TagKind::Item], 0);
    }

    /// Every lifetime of this crate's caches is within [`LONGEST_KEPT`],
    /// which a change outlives.
    #[test]
    fn no_cache_keeps_an_entry_past_what_a_change_is_remembered() {
        for kept in [
            crate::kept::KEPT_FOR,
            crate::browse::KNOWN_FOR,
            crate::browse::VALUES_KEPT_FOR,
        ] {
            assert!(kept <= LONGEST_KEPT, "{kept:?}");
        }
        assert!(LONGEST_KEPT + PRUNE_EVERY < FORGOTTEN_AFTER);
    }

    /// A flight's joins check finds no cached entry out of date: it is
    /// not counted as one.
    #[test]
    fn a_joins_check_is_not_counted_as_out_of_date() {
        let changes = Changes::default();
        let before = changes.stamp();
        let tags = [Tag::item("1", "12")];
        changes.touch(tags.clone());
        assert!(!changes.joins(&tags)(&before));
        assert!(changes.joins(&tags)(&changes.stamp()));
        let counts: HashMap<_, _> = changes.stale_counts().into_iter().collect();
        assert_eq!(counts[&TagKind::Item], 0);
    }

    #[test]
    fn a_stamped_value_is_usable_within_its_age_until_its_tags_change() {
        let changes = Changes::default();
        let at = Instant::now();
        let kept = Stamped::new(at, changes.stamp(), ());
        let tags = [Tag::item("1", "12")];
        let age = Duration::from_secs(60);
        assert!(kept.usable_at(&changes, &tags, at, age));
        assert!(
            !kept.usable_at(&changes, &tags, at + age, age),
            "past its age"
        );
        changes.touch([Tag::item("1", "13")]);
        assert!(kept.usable_at(&changes, &tags, at, age), "another tag");
        changes.touch(tags.clone());
        assert!(!kept.usable_at(&changes, &tags, at, age));
    }

    /// A follower is told each touch's tags, in order; one made before it
    /// followed, not.
    #[test]
    fn a_follower_is_told_each_touch_s_tags() {
        let changes = Changes::default();
        changes.touch([Tag::Recent]);
        let mut told = changes.subscribe();
        changes.touch([Tag::item("1", "12"), Tag::children("1", "12")]);
        changes.touch([Tag::server("1")]);
        assert_eq!(
            &*told.try_recv().unwrap(),
            [Tag::item("1", "12"), Tag::children("1", "12")]
        );
        assert_eq!(&*told.try_recv().unwrap(), [Tag::server("1")]);
        assert!(told.try_recv().is_err());
    }

    /// Past [`MOST_TAGS`], the table folds into each server's tag: it
    /// stays small, and an entry made out of date by a tag let go stays
    /// so; another server's entries stay usable.
    #[test]
    fn past_the_most_tags_the_table_folds_into_each_server() {
        let changes = Changes::default();
        let early = changes.stamp();
        changes.touch([Tag::item("1", "0")]);
        let other = changes.stamp();
        for key in 1..=MOST_TAGS {
            changes.touch([Tag::item("1", &key.to_string())]);
        }
        assert!(changes.len() <= MOST_TAGS, "{}", changes.len());
        assert!(!changes.fresh(early, &[Tag::item("1", "0"), Tag::server("1")]));
        assert!(changes.fresh(other, &[Tag::item("2", "0"), Tag::server("2")]));
        assert!(changes.fresh(changes.stamp(), &[Tag::item("1", "0"), Tag::server("1")]));
    }

    #[test]
    fn a_change_is_forgotten_past_the_longest_kept() {
        let changes = Changes::default();
        changes.touch([Tag::item("1", "12")]);
        changes.prune_at(Instant::now() + FORGOTTEN_AFTER - Duration::from_secs(1));
        assert_eq!(changes.len(), 1);
        changes.prune_at(Instant::now() + FORGOTTEN_AFTER);
        assert!(changes.is_empty());
    }
}
