//! Downloads on disk: one directory per stored file,
//! `<dir>/<server>/%files/<kind>/<key>/`, holding `manifest.json`, the
//! media (`media.part` while it arrives, then `media.mp4` or `media.mkv`)
//! and the artwork (`art/*.jpg`). Everything about an entry is in its
//! manifest, so the list needs no server.
//!
//! A file is the device's, not a user's: two profiles that download the
//! same item share one file, each holding it ([`Hold::user`]), each with
//! its own watch state. What is per user (offline watch of deleted
//! downloads, music followed, plays not sent) is under
//! `<dir>/<server>/<user>/`. Files found in the older per-user layout,
//! `<dir>/<server>/<user>/<kind>/<key>/`, are moved by [`Store::open`].
//!
//! Entries are keyed by their item's kind ([`EntryKind`]): films,
//! episodes and tracks. A stored file is
//! kept while anything holds it ([`Hold`]): a film's download is its one
//! hold, while a track may be held by an album, a playlist and the cache
//! of what was kept from listening, and goes only when none is left.
//!
//! A manifest is written whole to a file beside it and renamed over it:
//! a crash leaves the old one or the new one, never half of either. A
//! directory without a manifest is a download that never started, and
//! is not listed; neither is one of a newer version or a kind this build
//! does not know, which is left as it is.
//!
//! A download is removed by renaming its directory to a tombstone beside
//! it (a name starting with [`TOMBSTONE`]) and then deleting that: a
//! reader sees the whole download or none of it, never a manifest
//! without its media. Tombstones are never listed, and one a crash left
//! is deleted at start.

use spoolframe_protocol::EndpointKey;
use spoolframe_protocol::UserId;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use serde::{Deserialize, Serialize};
use spoolframe_protocol::downloads::{DownloadFile, DownloadSource, DownloadTracks, OfflineWatch};
use spoolframe_types::{ArtworkKind, Container, Item, Markers, MediaId, MediaTracks};

use super::{DownloadPhase, LocalWatch};
use crate::storage::files;

/// This layout's version, in each manifest: 2 since files are shared by
/// the device's users.
const VERSION: u32 = 2;
/// The directory of a server's files, beside its users': `dir_name`
/// never makes a name with a `%` not followed by two hex digits.
const FILES: &str = "%files";
const MANIFEST: &str = "manifest.json";
/// The file every client on the directory locks across a change of
/// manifests ([`Store::lock_manifests`]). A name of no server's
/// directory: a file, never listed as one.
const MANIFESTS_LOCK: &str = ".manifests.lock";
const PART: &str = "media.part";
const ART: &str = "art";
/// Offline watch entries of downloads deleted before they were sent,
/// per server and user: sent with the rest on the next sync.
const CARRIED: &str = "watch.json";
/// What a user's music downloads follow on a server.
const MUSIC: &str = "music.json";
/// Plays and likes made with no server, per server and user, not sent
/// yet.
const OFFLINE_PLAYS: &str = "plays.json";
/// This device's download settings, at the top.
const SETTINGS: &str = "settings.json";
/// Tracks being kept as they play, at the top: none is whole, so all are
/// removed at start.
const LISTENING_PARTS: &str = "listening";
/// The start of a removed download's directory name while it is deleted:
/// a key is hex digits, so never a download's own.
const TOMBSTONE: &str = ".gone-";

/// What kind of item an entry stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryKind {
    Film,
    Episode,
    /// A track: downloaded, or kept from listening.
    Track,
    /// A kind a newer build stores: never listed, moved or removed here.
    #[serde(other)]
    Unknown,
}

impl EntryKind {
    /// The kind of `id`'s entry; `None` for one nothing here stores.
    pub fn of(id: &MediaId) -> Option<Self> {
        match id.kind() {
            spoolframe_types::MediaKind::Movie => Some(Self::Film),
            spoolframe_types::MediaKind::Episode => Some(Self::Episode),
            spoolframe_types::MediaKind::Track => Some(Self::Track),
            _ => None,
        }
    }

    /// Its directory under a user's.
    fn dir(self) -> &'static str {
        match self {
            Self::Film => "film",
            Self::Episode => "episode",
            Self::Track => "track",
            Self::Unknown => "unknown",
        }
    }
}

/// What keeps a stored file: `by` what (`download`, the user's download
/// of the item, or `album`, `playlist`, `listening`), and which
/// one when there can be several (an album's id). Plain text, so a build
/// that does not know a newer hold still counts it, and writes it back
/// as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hold {
    pub by: String,
    pub id: Option<String>,
    /// Whose: the user whose download, album or playlist it is. `None`
    /// for the device's own, the cache of what was kept from listening,
    /// which every profile may play.
    #[serde(default)]
    pub user: Option<UserId>,
}

impl Hold {
    /// `user_id`'s download of the item itself.
    pub fn download(user_id: &UserId) -> Self {
        Self {
            by: "download".into(),
            id: None,
            user: Some(user_id.to_owned()),
        }
    }

    /// The cache of tracks kept from listening: the device's.
    pub fn listening() -> Self {
        Self {
            by: LISTENING.into(),
            id: None,
            user: None,
        }
    }

    /// Held for `user_id`, or for the device (every profile).
    pub fn is_for(&self, user_id: &UserId) -> bool {
        self.user.as_ref().is_none_or(|u| u == user_id)
    }

    pub fn is_listening(&self) -> bool {
        self.by == LISTENING
    }
}

const LISTENING: &str = "listening";

/// What every manifest starts with: read first, so one this build cannot
/// read is left alone rather than logged as broken.
#[derive(Deserialize)]
struct Header {
    version: u32,
    kind: EntryKind,
}

/// One stored file, as kept on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub version: u32,
    pub kind: EntryKind,
    pub key: String,
    /// What keeps it; it goes when none is left.
    pub holds: Vec<Hold>,
    /// The server's key.
    pub server: EndpointKey,
    pub user_id: UserId,
    pub username: String,
    pub item: Item,
    /// An episode's show and season, as the server had them.
    pub show: Option<Item>,
    pub season: Option<Item>,
    /// One kept by an older SDK may hold a kind this build does not
    /// know: [`Markers`] leaves it out.
    pub markers: Markers,
    pub artwork: Vec<StoredArtwork>,
    /// The item's tracks, as `Tracks` gave them: what the file's tracks
    /// are labelled with offline.
    pub tracks: MediaTracks,
    pub source: DownloadSource,
    pub chosen: DownloadTracks,
    /// The server's id for the download; `None` until prepared, and once
    /// the server no longer knows it.
    pub id: Option<spoolframe_protocol::DownloadId>,
    pub file: Option<DownloadFile>,
    pub size: Option<u64>,
    /// About how large the file will be, as the server said when it was
    /// prepared.
    #[serde(default)]
    pub expected_size: Option<u64>,
    pub sha256: Option<String>,
    /// How much of `media.part` is known to be on disk (synced).
    pub offset: u64,
    pub phase: DownloadPhase,
    /// Done, its bytes checked against `sha256` only as they were
    /// written: its file is still to be read back from the disk and
    /// checked again (`reread`), once. False when that passed, and for
    /// one done before (its file was read back whole then).
    #[serde(default)]
    pub unverified: bool,
    /// How many times in a row its file, read back, was damaged: the
    /// second time it fails instead of being downloaded again
    /// (`reread`). Cleared when a read back passes.
    #[serde(default)]
    pub rereads_failed: u8,
    /// Each user's watch state of it, by user id.
    #[serde(default)]
    pub watches: BTreeMap<UserId, LocalWatch>,
    /// The one watch state of the older per-user layout, of `user_id`:
    /// read into `watches`.
    #[serde(default, skip_serializing)]
    watch: Option<LocalWatch>,
    /// Why it is not moving, while it waits to try again.
    pub note: Option<String>,
    /// The user asked it to go on (Resume, Retry): the next time the
    /// server is asked about it, a failure of the server's own prepares it
    /// anew, once ([`super::manager::prepare_anew`]).
    #[serde(default)]
    pub asked: bool,
    /// Unix seconds, by this device's clock.
    pub created_at: i64,
    /// Its place among what was started with it, in the same second: an
    /// album's tracks in the album's order. They move in that order.
    #[serde(default)]
    pub place: u32,
    /// A track's album and artist, as the server had them.
    #[serde(default)]
    pub album: Option<Item>,
    #[serde(default)]
    pub artist: Option<Item>,
    /// When a track was last played here, Unix seconds by this device's
    /// clock: the cache lets the least recently played go first.
    #[serde(default)]
    pub last_played_at: Option<i64>,
    /// A film's or an episode's add-ons (`spoolframe:download-addons`),
    /// their paths from its directory. None in one kept before them.
    #[serde(default)]
    pub addons: Vec<super::addons::StoredAddon>,
}

/// Who fetches what is left of `m` once its fetching user no longer
/// holds it and another user does: `None` while its fetcher holds it, or
/// with no user's hold left. A finished one too: its audio add-ons are
/// fetched as its fetcher, now or when added later.
pub(super) fn next_fetcher(m: &Manifest) -> Option<UserId> {
    if m.holds.is_empty() || m.held_by(&m.user_id) {
        return None;
    }
    m.holds.iter().find_map(|h| h.user.clone())
}

/// `m` is fetched as `next`, named `name` here, from now on. The
/// server's downloads are per user: the departed fetcher's ids go, the
/// film's and its add-ons' not here yet. What was under way is prepared
/// anew as `next`; one paused or failed stays so until it is resumed or
/// retried, and one finished stays finished. With no name known for
/// `next` here, none is shown rather than the departed fetcher's.
fn hand_on(m: &mut Manifest, next: UserId, name: Option<String>) {
    use super::{AddonKind, AddonState};
    use spoolframe_protocol::downloads::DownloadState;
    m.user_id = next;
    m.username = name.unwrap_or_default();
    m.id = None;
    if m.phase.is_active() {
        m.phase = DownloadPhase::Preparing {
            server: DownloadState::Waiting,
        };
    }
    for a in m.addons.iter_mut() {
        if a.addon.state == AddonState::Ready {
            continue;
        }
        a.id = None;
        // Only an audio add-on is the manager's to prepare: a subtitle
        // cut off while it came stays as it is, shown as failed, for
        // `add_tracks` to try again.
        if a.addon.kind == AddonKind::Audio
            && matches!(a.addon.state, AddonState::Transferring { .. })
        {
            a.addon.state = AddonState::Preparing {
                server: DownloadState::Waiting,
            };
        }
    }
}

/// What the offline search index holds of an entry may differ between
/// `before` and `after`: finished or not, who holds it, what it is of,
/// and its file. A move of its place, its plays or an add-on's progress
/// changes none of it.
pub(super) fn searchable_changed(before: &Manifest, after: &Manifest) -> bool {
    (before.phase == DownloadPhase::Done) != (after.phase == DownloadPhase::Done)
        || before.holds != after.holds
        || before.item != after.item
        || before.show != after.show
        || before.album != after.album
        || before.artist != after.artist
        || before.file != after.file
}

impl Manifest {
    /// Held by `hold` too, once.
    pub fn add_hold(&mut self, hold: &Hold) {
        if !self.holds.contains(hold) {
            self.holds.push(hold.clone());
        }
    }

    /// Kept from listening only: in the cache, under its cap.
    pub fn cached_only(&self) -> bool {
        !self.holds.is_empty() && self.holds.iter().all(Hold::is_listening)
    }

    /// Under way: the manager moves it, or an audio add-on of it.
    pub fn under_way(&self) -> bool {
        self.phase.is_active() || super::addons::managed(self).is_some()
    }

    /// Held by `user_id`, or for every profile (kept from listening).
    pub fn is_for(&self, user_id: &UserId) -> bool {
        self.holds.iter().any(|h| h.is_for(user_id))
    }

    /// Held by `user_id` themselves: a download of theirs.
    pub fn held_by(&self, user_id: &UserId) -> bool {
        self.holds.iter().any(|h| h.user.as_ref() == Some(user_id))
    }

    /// `user_id`'s watch state of it: none yet for a user who has not
    /// watched it here, or downloaded it (`item` is as another user saw
    /// it).
    pub fn watch_of(&self, user_id: &UserId) -> LocalWatch {
        self.watches.get(user_id).cloned().unwrap_or_default()
    }

    /// `user_id`'s watch state, to change.
    pub fn watch_mut(&mut self, user_id: &UserId) -> &mut LocalWatch {
        self.watches.entry(user_id.clone()).or_default()
    }

    /// A manifest of the older per-user layout: its one watch state is its
    /// user's.
    fn upgrade(&mut self) {
        if let Some(watch) = self.watch.take() {
            self.watches.entry(self.user_id.clone()).or_insert(watch);
        }
        for hold in &mut self.holds {
            if hold.user.is_none() && !hold.is_listening() {
                hold.user = Some(self.user_id.clone());
            }
        }
        self.version = VERSION;
    }
}

/// A picture kept with a download: `file` in its `art` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredArtwork {
    /// The item it is of: the download's, or its show's or season's.
    pub item: MediaId,
    pub kind: ArtworkKind,
    pub file: String,
}

/// The key of a download: the same for the same server, kind, item,
/// source and tracks, whoever asks, so starting one twice, or as another
/// profile, finds the first. Order and repeats of chosen tracks do not
/// count, as on the server.
pub(crate) fn key_of(
    server: &str,
    kind: EntryKind,
    id: &MediaId,
    source: &DownloadSource,
    tracks: &DownloadTracks,
) -> String {
    let tracks = tracks.normalized();
    key_hash(&[
        "download:2",
        server,
        kind.dir(),
        &id.to_string(),
        &serde_json::to_string(source).expect("a source serializes"),
        &serde_json::to_string(&tracks).expect("tracks serialize"),
    ])
}

/// A key made of `parts`: their BLAKE3, each part ended by a 0 byte, as
/// 32 hex digits.
pub(crate) fn key_hash(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex()[..32].to_owned()
}

/// The key of the file of track `id` kept from listening: one per track
/// and device, whatever was streamed and whoever played it.
pub(crate) fn kept_key(server: &str, id: &MediaId) -> String {
    key_hash(&["listening:2", server, &id.to_string()])
}

/// A user id as a directory name: every byte but ASCII letters, digits,
/// `.`, `_` and `-` as `%XX`, so `local:<uuid>` is one name on every
/// file system and no id is another's.
fn dir_name(id: &str) -> String {
    let mut name = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    // `.` and `..` are not names of their own.
    if name.chars().all(|c| c == '.') {
        name = name.replace('.', "%2E");
    }
    name
}

/// The extension of a finished file of `kind` in `container`.
pub(crate) fn extension(kind: EntryKind, container: Container) -> &'static str {
    match (kind, container) {
        (EntryKind::Track, Container::Mp4) => "m4a",
        (EntryKind::Track, Container::Flac) => "flac",
        (EntryKind::Track, Container::Mp3) => "mp3",
        (EntryKind::Track, Container::Ogg) => "ogg",
        (EntryKind::Track, _) => "mka",
        (_, Container::Mp4) => "mp4",
        _ => "mkv",
    }
}

/// The downloads directory.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    root: PathBuf,
    /// The downloads under way, as `(created_at, place, key)`: read from the
    /// disk at first use, then kept by each write and removal here, so
    /// the manager need not read every manifest to find the next.
    active: Arc<Mutex<Running>>,
    /// Held across a [`Store::rescan`]: one at a time.
    rescanning: Arc<Mutex<()>>,
    /// How many of every profile's downloads are under way, as `active`
    /// last held: sent on each change of it.
    running: Arc<tokio::sync::watch::Sender<usize>>,
    /// Where each item's downloads are, by the item's id and, for an
    /// episode, its show's: read from the disk at first use, then kept
    /// by each write and removal here, so finding one item's downloads
    /// reads only theirs. Read again when another process adds or removes
    /// a download (its [`Index::stamp`] moved).
    items: Arc<Mutex<Option<Index>>>,
    /// Told of each finished entry written and each entry removed: the
    /// offline search index follows them ([`super::local_db`]).
    observer: Arc<Observer>,
    /// This store's own directory of tracks being kept as they play,
    /// named at first use ([`Store::listening_parts`]).
    listening: Arc<tokio::sync::OnceCell<PathBuf>>,
}

/// [`Store::lock_manifests`]'s lock, held until dropped.
#[derive(Debug)]
#[must_use = "the lock is let go of when this is dropped"]
pub(crate) struct ManifestsLock(
    #[expect(dead_code, reason = "held for its lock")] Option<std::fs::File>,
);

/// What is told of an entry written finished, or removed.
#[derive(Default)]
pub(crate) struct Observer(std::sync::OnceLock<Observe>);

type Observe = Box<dyn Fn(&Manifest) + Send + Sync>;

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observer").finish_non_exhaustive()
    }
}

/// [`Items`], with what tells that the disk moved under it.
#[derive(Debug)]
struct Index {
    items: Items,
    /// The listing directories' modification times when it was read:
    /// the root, each server's files directory and each kind's under it.
    /// Adding or removing a download (here or in another process: an iOS
    /// background session, a share extension, Android's WorkManager)
    /// moves its kind directory's, so one that differs is read again.
    stamp: Stamp,
    /// Download directories that had no manifest to read then: one being
    /// made, whose manifest comes after its directory. One that has it
    /// now is read again.
    unread: Vec<PathBuf>,
}

/// Each listing directory and its modification time, in path order.
type Stamp = Vec<(PathBuf, Option<std::time::SystemTime>)>;

/// A download under way, as `(created_at, place, key)`.
type Entry = (i64, u32, String);

/// Downloads by `(created_at, place, key)`: oldest first.
type Active = BTreeSet<Entry>;

/// [`Store::active`]'s state.
#[derive(Debug, Default)]
struct Running {
    /// The downloads under way; `None` until first read.
    set: Option<Active>,
    /// While a [`Store::rescan`] reads the disk with the lock let go: each
    /// download noted under way or not meanwhile, laid over what it read.
    noted: Option<Vec<(bool, Entry)>>,
}

/// The directories of the downloads of each item, and of each show's
/// episodes. Tracks are not listed.
type Items = HashMap<MediaId, BTreeSet<PathBuf>>;

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            active: Arc::default(),
            rescanning: Arc::default(),
            running: Arc::new(tokio::sync::watch::Sender::new(0)),
            items: Arc::default(),
            observer: Arc::default(),
            listening: Arc::default(),
        }
    }

    /// Tell `observe` of each finished entry written and each removed,
    /// after it is on the disk. Set once.
    pub fn observe(&self, observe: impl Fn(&Manifest) + Send + Sync + 'static) {
        let _ = self.observer.0.set(Box::new(observe));
    }

    fn told(&self, m: &Manifest) {
        if let Some(observe) = self.observer.0.get() {
            observe(m);
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Move the files of the older per-user layout, under
    /// `<server>/<user>/<kind>/<key>/`, to where they are now, under the
    /// key they have now: a file two users both had becomes one, held by
    /// both, with each one's watch state. Run before anything else reads
    /// the directory; one that cannot be moved is left where it was, and
    /// logged.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (Shared::open), or on a test's thread (Shared::new)"
    )]
    pub fn migrate(&self) {
        self.rescan();
        for server in read_dir(&self.root) {
            for user in user_dirs(&server) {
                for kind in read_dir(&user) {
                    if !kind
                        .file_name()
                        .is_some_and(|n| ["film", "episode", "track"].iter().any(|k| n == *k))
                    {
                        continue;
                    }
                    for old in read_dir(&kind) {
                        if let Err(e) = self.migrate_one(&old) {
                            tracing::warn!(path = %old.display(), error = %e, "a 0.14.0 download cannot be moved; left where it was");
                        }
                    }
                    let _ = std::fs::remove_dir(&kind);
                }
            }
        }
    }

    /// Delete the tombstones a removal left when it was cut short (a
    /// crash, a failed delete). One another process is deleting now goes
    /// either way. Blocking, and as long as the files take to delete:
    /// run after the store opens, never in the way of it.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (Downloads, at open)"
    )]
    pub fn sweep(&self) {
        for server in read_dir(&self.root) {
            for kind in read_dir(&server.join(FILES)) {
                for dir in std::fs::read_dir(&kind).into_iter().flatten().flatten() {
                    if is_tombstone(&dir.path())
                        && let Err(e) = std::fs::remove_dir_all(dir.path())
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::warn!(path = %dir.path().display(), error = %e, "a removed download's files cannot be deleted; tried again at the next start");
                    }
                }
            }
        }
    }

    /// Forget what was read of the directory: the next read reads it
    /// again, whole. For a download another process wrote, which the
    /// index finds by itself too ([`Index::stamp`]), and the downloads
    /// under way, which it does not.
    pub fn rescan(&self) {
        *self.items.lock() = None;
        let _one = self.rescanning.lock();
        {
            let mut running = self.active.lock();
            if running.set.is_none() {
                // The first read, as the store opens (`migrate` rescans
                // first), under the lock: the downloads under way are
                // never read from the disk by another caller (the
                // manager's task, the running count an app's UI thread
                // reads), as they are never found unread.
                self.change_held(&mut running, |_| ());
                return;
            }
            running.noted = Some(Vec::new());
        }
        // Read again with the lock let go: a whole directory's read never
        // holds up the manager's pick of its next download or the app's
        // running count. A write meanwhile still notes itself in the set
        // as it was, and in `noted`, which is laid over what was read: it
        // may have come before or after its manifest was read, and is the
        // newer either way.
        let mut read: Active = self
            .scan()
            .into_iter()
            .filter(Manifest::under_way)
            .map(|m| (m.created_at, m.place, m.key))
            .collect();
        #[cfg(test)]
        tests::rescan_read::run(&self.root);
        let mut running = self.active.lock();
        for (under_way, entry) in running.noted.take().unwrap_or_default() {
            if under_way {
                read.insert(entry);
            } else {
                read.remove(&entry);
            }
        }
        running.set = Some(read);
        self.change_held(&mut running, |_| ());
    }

    /// The listing directories as they are now ([`Index::stamp`]).
    #[expect(
        clippy::disallowed_methods,
        reason = "called only by of_item: on the offline-db thread (Local::reindex), or a sync call of the app's (Downloads::list_of)"
    )]
    fn stamp(&self) -> Stamp {
        let mut dirs = vec![self.root.clone()];
        for server in read_dir(&self.root) {
            let files = server.join(FILES);
            dirs.extend(read_dir(&files));
            dirs.push(files);
        }
        dirs.sort();
        dirs.into_iter()
            .map(|dir| {
                let modified = std::fs::metadata(&dir).and_then(|m| m.modified()).ok();
                (dir, modified)
            })
            .collect()
    }

    /// Every download's directory, with its manifest when it can be read.
    fn downloads(&self) -> Vec<(PathBuf, Option<Manifest>)> {
        let mut found = Vec::new();
        for server in read_dir(&self.root) {
            for kind in read_dir(&server.join(FILES)) {
                for key in read_dir(&kind).into_iter().filter(|d| !is_tombstone(d)) {
                    let path = key.join(MANIFEST);
                    let m = match read_manifest(&path) {
                        Ok(m) => m,
                        Err(e) => {
                            tracing::warn!(path = %path.display(), error = %e, "a download's manifest cannot be read; left out");
                            None
                        }
                    };
                    found.push((key, m));
                }
            }
        }
        found
    }

    /// Move one file of the older per-user layout from `old`.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only by migrate, inside spawn_blocking (Shared::open)"
    )]
    fn migrate_one(&self, old: &Path) -> std::io::Result<()> {
        let Some(mut m) = read_manifest(&old.join(MANIFEST))? else {
            return Ok(());
        };
        let id = m.item.id().clone();
        // 0.14.0's key of a track kept from listening.
        let kept = m.key
            == key_hash(&[
                "listening:1",
                &m.server.to_string(),
                m.user_id.as_str(),
                &id.to_string(),
            ]);
        m.key = if kept {
            kept_key(&m.server.to_string(), &id)
        } else {
            key_of(&m.server.to_string(), m.kind, &id, &m.source, &m.chosen)
        };
        let to = self.dir(&m);
        // Each step leaves a state the next start migrates on from: the
        // manifest written at `old` names the new key before anything is
        // moved (read there, its key is its directory's again: `fits`),
        // so `to` only ever holds a manifest of its own key; and `to` is
        // never deleted in place, only moved aside whole to a tombstone
        // (swept at the next start) and replaced by one rename.
        match read_manifest(&to.join(MANIFEST))? {
            None => {
                write_json(&old.join(MANIFEST), &m)?;
                std::fs::create_dir_all(to.parent().expect("a file's directory has a parent"))?;
                std::fs::rename(old, &to)?;
                self.write(&m)
            }
            Some(there) => {
                // The same file twice: the one further along stays, held
                // by both, and the other goes. The merge is written to
                // the directory that stays before the other is deleted:
                // cut short between, the next start merges the two again,
                // and no profile's holds or watch are lost.
                let keep_old = further(&m, &there);
                let (mut kept, other) = if keep_old { (m, there) } else { (there, m) };
                for hold in &other.holds {
                    kept.add_hold(hold);
                }
                for (user_id, watch) in other.watches {
                    kept.watches.entry(user_id).or_insert(watch);
                }
                kept.last_played_at = kept.last_played_at.max(other.last_played_at);
                if keep_old {
                    write_json(&old.join(MANIFEST), &kept)?;
                    let aside = tombstone(&to);
                    std::fs::rename(&to, &aside)?;
                    std::fs::rename(old, &to)?;
                    if let Err(e) = std::fs::remove_dir_all(&aside) {
                        tracing::warn!(path = %aside.display(), error = %e, "a merged download's other copy cannot be deleted; tried again at the next start");
                    }
                    self.write(&kept)
                } else {
                    self.write(&kept)?;
                    std::fs::remove_dir_all(old)
                }
            }
        }
    }

    /// Hold off every other client on this directory (another process:
    /// an iOS share extension or background session, Android's
    /// WorkManager) from changing a manifest until it is dropped. Each
    /// client's read, change and write of manifests takes it
    /// ([`super::Shared::writing`]), so a compare before a rename
    /// ([`Store::replace_if`]) has no window another client's write lands
    /// in. An advisory lock on a file of its own: a manifest is replaced
    /// by renames, which a lock on it would not outlive. Blocking until
    /// the other client is done; released by the OS if that client dies.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (Shared::writing and Shared::update)"
    )]
    pub fn lock_manifests(&self) -> std::io::Result<ManifestsLock> {
        std::fs::create_dir_all(&self.root)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(MANIFESTS_LOCK))?;
        match file.lock() {
            Ok(()) => Ok(ManifestsLock(Some(file))),
            // A file system with no locks (some FUSE mounts): as before
            // there was one, each write still compared or written whole.
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                tracing::debug!(error = %e, "the downloads directory cannot be locked; manifests are changed unlocked");
                Ok(ManifestsLock(None))
            }
            Err(e) => Err(e),
        }
    }

    /// Where `server`'s downloads for `user_id` are.
    pub fn user_dir(&self, server: &str, user_id: &UserId) -> PathBuf {
        self.root
            .join(dir_name(server))
            .join(dir_name(user_id.as_str()))
    }

    /// Where `server`'s files are.
    fn files_dir(&self, server: &str) -> PathBuf {
        self.root.join(dir_name(server)).join(FILES)
    }

    /// Where download `m` is.
    pub fn dir(&self, m: &Manifest) -> PathBuf {
        self.files_dir(&m.server.to_string())
            .join(m.kind.dir())
            .join(&m.key)
    }

    pub fn part(&self, m: &Manifest) -> PathBuf {
        self.dir(m).join(PART)
    }

    /// The finished file, once the container is known.
    pub fn media(&self, m: &Manifest) -> Option<PathBuf> {
        let container = m.file.as_ref()?.container;
        Some(
            self.dir(m)
                .join(format!("media.{}", extension(m.kind, container))),
        )
    }

    pub fn art_dir(&self, m: &Manifest) -> PathBuf {
        self.dir(m).join(ART)
    }

    /// Write `m`, whole or not at all.
    pub fn write(&self, m: &Manifest) -> std::io::Result<()> {
        self.write_with(m, true)
    }

    /// New download `m`, written where there is none yet. One there
    /// already (another profile started it at once, here or in another
    /// process on the same downloads) stays, held by `m`'s users as well
    /// and with their watch: it is not written over, and no one's hold is
    /// lost. One that cannot be read, or is a newer build's, is an error,
    /// not written over. With it, the id of `m`'s server download when
    /// that is not the one kept: no one fetches it.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (Shared::commit_new, through writing)"
    )]
    pub fn commit_new(
        &self,
        m: Manifest,
    ) -> std::io::Result<(Manifest, Option<spoolframe_protocol::DownloadId>)> {
        let path = self.dir(&m).join(MANIFEST);
        // Each try fails only on another writer's change meanwhile.
        for _ in 0..16 {
            let there = match std::fs::read(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
                Ok(bytes) => match decode_manifest(&path, &bytes)? {
                    Some(there) => Some((bytes, there)),
                    None => {
                        return Err(std::io::Error::other(
                            "a newer build's download is there; it is not written over",
                        ));
                    }
                },
            };
            let Some((bytes, mut there)) = there else {
                let json = serde_json::to_vec_pretty(&m).map_err(std::io::Error::other)?;
                if files::write_new(&path, &json)? {
                    self.wrote(&m, true);
                    return Ok((m, None));
                }
                continue;
            };
            for hold in &m.holds {
                there.add_hold(hold);
            }
            for (user_id, watch) in &m.watches {
                there
                    .watches
                    .entry(user_id.clone())
                    .or_insert_with(|| watch.clone());
            }
            let json = serde_json::to_vec_pretty(&there).map_err(std::io::Error::other)?;
            if files::replace_if(&path, &bytes, &json)? {
                self.wrote(&there, true);
                let unused = m.id.clone().filter(|id| there.id.as_ref() != Some(id));
                return Ok((there, unused));
            }
        }
        Err(std::io::Error::other(
            "the download kept changing under its start",
        ))
    }

    /// `m`'s manifest as it is on the disk now, with its bytes: for a
    /// change written only if no one changed it since
    /// ([`Store::replace_if`]). `None` when it is gone.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (reread)"
    )]
    pub fn read_with_bytes(&self, m: &Manifest) -> std::io::Result<Option<(Vec<u8>, Manifest)>> {
        let path = self.dir(m).join(MANIFEST);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(decode_manifest(&path, &bytes)?.map(|m| (bytes, m)))
    }

    /// Write `m` only if its manifest is still `before` on the disk:
    /// `false`, and nothing written, when another writer (another client
    /// on the same directory) changed or removed it since. Its directory
    /// is never made again. The observer is told whenever something it is
    /// found by changed, a download that is no longer done too (one read
    /// back damaged): the offline search drops it.
    pub fn replace_if(
        &self,
        before: &[u8],
        m: &Manifest,
        searchable: bool,
    ) -> std::io::Result<bool> {
        let json = serde_json::to_vec_pretty(m).map_err(std::io::Error::other)?;
        let replaced = files::replace_existing_if(&self.dir(m).join(MANIFEST), before, &json)?;
        if replaced {
            self.wrote(m, false);
            if searchable {
                self.told(m);
            }
        }
        Ok(replaced)
    }

    /// [`Store::write`], telling the observer of a finished entry only
    /// when `searchable`: something it is found by may have changed
    /// ([`searchable_changed`]).
    pub fn write_with(&self, m: &Manifest, searchable: bool) -> std::io::Result<()> {
        write_json(&self.dir(m).join(MANIFEST), m)?;
        self.wrote(m, searchable);
        Ok(())
    }

    /// What follows a write of `m`: the downloads under way, the index,
    /// and the observer told.
    fn wrote(&self, m: &Manifest, searchable: bool) {
        self.note(m, m.under_way());
        self.list(m, true);
        if searchable && m.phase == DownloadPhase::Done {
            self.told(m);
        }
    }

    /// The keys of the downloads under way, oldest first.
    pub fn active(&self) -> Vec<String> {
        self.change_active(|active| active.iter().map(|(_, _, key)| key.clone()).collect())
    }

    /// How many downloads are under way, every profile's, and each
    /// change of that from now.
    pub fn running(&self) -> tokio::sync::watch::Receiver<usize> {
        self.running.subscribe()
    }

    /// Look at or change the downloads under way, then send their count
    /// ([`Store::running`]) if it moved. They are read from the disk if
    /// not held, while the lock is held: a write meanwhile notes itself
    /// after this, not before. Held from the store's opening on
    /// ([`Store::rescan`]), so the disk is read only there.
    fn change_active<T>(&self, change: impl FnOnce(&mut Active) -> T) -> T {
        let mut active = self.active.lock();
        self.change_held(&mut active, change)
    }

    /// [`Store::change_active`], its lock held already.
    fn change_held<T>(&self, running: &mut Running, change: impl FnOnce(&mut Active) -> T) -> T {
        let active = running.set.get_or_insert_with(|| {
            self.scan()
                .into_iter()
                .filter(Manifest::under_way)
                .map(|m| (m.created_at, m.place, m.key))
                .collect()
        });
        let answer = change(active);
        let count = active.len();
        self.running.send_if_modified(|sent| {
            let moved = *sent != count;
            *sent = count;
            moved
        });
        answer
    }

    /// Download `key` was found not under way: changed or removed by
    /// another process using this directory, it is let go of unless the
    /// disk says it is under way.
    pub fn recheck(&self, key: &str) {
        // Read while the lock is held: a write meanwhile notes itself
        // after this.
        self.change_active(|active| {
            if !self.find(key).is_some_and(|m| m.under_way()) {
                active.retain(|(_, _, k)| k != key);
            }
        });
    }

    /// The ids `m` is listed under in [`Items`].
    fn listed_as(m: &Manifest) -> Vec<MediaId> {
        if m.kind == EntryKind::Track {
            return Vec::new();
        }
        let mut ids = vec![m.item.id().clone()];
        if let Item::Episode(e) = &m.item {
            ids.push(e.show_id.clone());
        }
        ids
    }

    /// The downloads of item `id` and, for a show, of its episodes;
    /// tracks are not among them.
    #[expect(
        clippy::disallowed_methods,
        reason = "on the offline-db thread (Local::reindex), or a sync call of the app's (Downloads::list_of)"
    )]
    pub fn of_item(&self, id: &MediaId) -> Vec<Manifest> {
        let dirs: Vec<PathBuf> = {
            let mut index = self.items.lock();
            // Taken before the read: a change during it moves the stamp
            // after this, and the next call reads again.
            let stamp = self.stamp();
            let current = index.as_ref().is_some_and(|i| {
                i.stamp == stamp && !i.unread.iter().any(|d| d.join(MANIFEST).exists())
            });
            if !current {
                let mut items = Items::new();
                let mut unread = Vec::new();
                for (dir, m) in self.downloads() {
                    match m {
                        Some(m) => {
                            for id in Self::listed_as(&m) {
                                items.entry(id).or_default().insert(dir.clone());
                            }
                        }
                        // Not one being made: a newer build's, or one
                        // that can't be read, which reading again won't
                        // change.
                        None if dir.join(MANIFEST).exists() => {}
                        None => unread.push(dir),
                    }
                }
                *index = Some(Index {
                    items,
                    stamp,
                    unread,
                });
            }
            let items = &index.as_ref().expect("read above").items;
            items.get(id).into_iter().flatten().cloned().collect()
        };
        dirs.iter()
            .filter_map(|dir| read_manifest(&dir.join(MANIFEST)).ok().flatten())
            .collect()
    }

    /// `m` is on the disk, or no longer: [`Items`] kept in step.
    fn list(&self, m: &Manifest, there: bool) {
        if let Some(index) = self.items.lock().as_mut() {
            for id in Self::listed_as(m) {
                let dirs = index.items.entry(id).or_default();
                if there {
                    dirs.insert(self.dir(m));
                } else {
                    dirs.remove(&self.dir(m));
                }
            }
        }
    }

    /// `m` is under way, or no longer. Read from the disk first if not
    /// held, so the count sent ([`Store::running`]) is every change.
    fn note(&self, m: &Manifest, under_way: bool) {
        let entry = (m.created_at, m.place, m.key.clone());
        let mut running = self.active.lock();
        if let Some(noted) = &mut running.noted {
            noted.push((under_way, entry.clone()));
        }
        self.change_held(&mut running, |active| {
            if under_way {
                active.insert(entry);
            } else {
                active.remove(&entry);
            }
        });
    }

    /// A new manifest for these.
    #[allow(clippy::too_many_arguments)]
    pub fn manifest(
        kind: EntryKind,
        key: String,
        server: EndpointKey,
        user_id: UserId,
        username: String,
        item: Item,
        tracks: MediaTracks,
        source: DownloadSource,
        chosen: DownloadTracks,
        watch: LocalWatch,
        created_at: i64,
    ) -> Manifest {
        Manifest {
            version: VERSION,
            kind,
            key,
            holds: vec![Hold::download(&user_id)],
            watches: BTreeMap::from([(user_id.clone(), watch)]),
            watch: None,
            server,
            user_id,
            username,
            item,
            show: None,
            season: None,
            markers: Markers::default(),
            artwork: Vec::new(),
            tracks,
            source,
            chosen,
            id: None,
            file: None,
            size: None,
            expected_size: None,
            sha256: None,
            offset: 0,
            phase: DownloadPhase::Preparing {
                server: spoolframe_protocol::downloads::DownloadState::Waiting,
            },
            unverified: false,
            rereads_failed: 0,
            note: None,
            asked: false,
            created_at,
            place: 0,
            album: None,
            artist: None,
            last_played_at: None,
            addons: Vec::new(),
        }
    }

    /// Every download, oldest first. One whose manifest cannot be read is
    /// left out, and said so in the log.
    pub fn scan(&self) -> Vec<Manifest> {
        let mut found: Vec<Manifest> = self
            .downloads()
            .into_iter()
            .filter_map(|(_, m)| m)
            .collect();
        found.sort_by(|a, b| (a.created_at, a.place, &a.key).cmp(&(b.created_at, b.place, &b.key)));
        found
    }

    /// Download `key`, if there is one.
    pub fn find(&self, key: &str) -> Option<Manifest> {
        // A key is a hash: never a path of its own.
        if !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        for server in read_dir(&self.root) {
            for kind in read_dir(&server.join(FILES)) {
                if let Ok(Some(m)) = read_manifest(&kind.join(key).join(MANIFEST)) {
                    return Some(m);
                }
            }
        }
        None
    }

    /// `server`'s track `key`, if there is one: read from where it would
    /// be, with no other directory looked in.
    pub fn find_track(&self, server: &str, key: &str) -> Option<Manifest> {
        if !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let path = self
            .files_dir(server)
            .join(EntryKind::Track.dir())
            .join(key)
            .join(MANIFEST);
        read_manifest(&path).ok().flatten()
    }

    /// Let go of `hold` on download `m` as it is on disk now, read again
    /// from where `m` is: whether it was taken off the disk, and what it
    /// is now. `None` when it is gone already. A manifest there that
    /// cannot be read (broken, or a newer build's) is an error, not gone:
    /// its file and other holds may still be there.
    /// `names` are the usernames of users known here, by id: the next
    /// fetcher's, if it is handed on ([`Store::release_naming`]).
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (downloads/mod.rs, music.rs)"
    )]
    pub fn release_now(
        &self,
        m: &Manifest,
        hold: &Hold,
        names: &HashMap<String, String>,
    ) -> std::io::Result<Option<(bool, Manifest)>> {
        let path = self.dir(m).join(MANIFEST);
        let Some(mut now) = read_manifest(&path)? else {
            if path.exists() {
                return Err(std::io::Error::other(format!(
                    "{} is a newer build's; left as it is",
                    path.display()
                )));
            }
            return Ok(None);
        };
        let gone = self.release_naming(&mut now, hold, names)?;
        Ok(Some((gone, now)))
    }

    /// Let go of `hold` on `m`: with nothing left holding it, it is taken
    /// off the disk ([`Store::remove`]) and this is true; else the
    /// manifest is written with the holds left.
    #[cfg(test)]
    pub fn release(&self, m: &mut Manifest, hold: &Hold) -> std::io::Result<bool> {
        self.release_naming(m, hold, &HashMap::new())
    }

    /// [`Store::release`], the next fetcher, if it is handed on, named
    /// from `names` (usernames by user id).
    pub fn release_naming(
        &self,
        m: &mut Manifest,
        hold: &Hold,
        names: &HashMap<String, String>,
    ) -> std::io::Result<bool> {
        m.holds.retain(|h| h != hold);
        // The user whose session fetches it let go, and others hold it
        // still: one of them fetches what is left, from the start of
        // their own preparation (the server's download is per user).
        if let Some(next) = next_fetcher(m) {
            let name = names.get(next.as_str()).cloned();
            hand_on(m, next, name);
        }
        if m.holds.is_empty() {
            self.remove(m)?;
            Ok(true)
        } else {
            self.write(m)?;
            Ok(false)
        }
    }

    /// Take download `m` off the disk. Its offline watch entry, if not
    /// sent yet, is kept for the next sync.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (release_now; manager's transferring and finish, through writing)"
    )]
    pub fn remove(&self, m: &Manifest) -> std::io::Result<()> {
        for (user_id, watch) in &m.watches {
            if watch.pending
                && let Some(entry) = watch.entry(&m.item)
            {
                // A queue that cannot be read stops the removal: written
                // over, it would be lost.
                let mut carried = self.carried(&m.server.to_string(), user_id)?;
                carry(&mut carried, entry);
                self.set_carried(&m.server.to_string(), user_id, &carried)?;
            }
        }
        // Out of sight in one step, then deleted: `remove_dir_all` alone
        // takes the files one at a time, and a reader meanwhile would see
        // a manifest whose media is gone, or media with no manifest.
        let dir = self.dir(m);
        let tomb = tombstone(&dir);
        match std::fs::rename(&dir, &tomb) {
            Ok(()) => {
                if let Err(e) = std::fs::remove_dir_all(&tomb) {
                    tracing::warn!(path = %tomb.display(), error = %e, "a removed download's files cannot be deleted; tried again at the next start");
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {}
        }
        self.note(m, false);
        self.list(m, false);
        self.told(m);
        Ok(())
    }

    /// The offline watch entries of deleted downloads not sent yet: none
    /// with no file. One that cannot be decoded is set aside
    /// ([`read_json_to_change`]); one that cannot be read is an error, so
    /// that a change is not made on an empty queue and written over it.
    pub fn carried(&self, server: &str, user_id: &UserId) -> std::io::Result<Vec<OfflineWatch>> {
        read_json_to_change(&self.user_dir(server, user_id).join(CARRIED))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (Store::remove's callers; manager::sync, through writing)"
    )]
    pub fn set_carried(
        &self,
        server: &str,
        user_id: &UserId,
        entries: &[OfflineWatch],
    ) -> std::io::Result<()> {
        let path = self.user_dir(server, user_id).join(CARRIED);
        if entries.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        write_json_compact(&path, &entries)
    }

    /// The servers and users with offline watch entries of deleted
    /// downloads.
    #[expect(
        clippy::disallowed_methods,
        reason = "inside spawn_blocking (manager::run, refresh_all), or a sync call of the app's (needs_refresh, refresh_hint)"
    )]
    pub fn carried_users(&self) -> Vec<(EndpointKey, UserId)> {
        let mut users = Vec::new();
        for m in self.scan() {
            for (user_id, watch) in &m.watches {
                if watch.pending {
                    users.push((m.server, user_id.clone()));
                }
            }
        }
        for server in read_dir(&self.root) {
            for user in user_dirs(&server) {
                let Ok(bytes) = std::fs::read(user.join(CARRIED)) else {
                    continue;
                };
                // The names are encoded: the ids are in the entries'
                // download dirs, or the carried file's own siblings.
                if let Ok(entries) = serde_json::from_slice::<Vec<OfflineWatch>>(&bytes)
                    && !entries.is_empty()
                    && let (Some(s), Some(u)) = (
                        server.file_name().and_then(|n| n.to_str()),
                        user.file_name().and_then(|n| n.to_str()),
                    )
                    && let (Some(s), Some(u)) = (
                        undo_dir_name(s).and_then(|s| s.parse::<EndpointKey>().ok()),
                        undo_dir_name(u),
                    )
                {
                    users.push((s, UserId::from(u)));
                }
            }
        }
        users.sort();
        users.dedup();
        users
    }

    /// What `server`'s `user_id`'s music downloads follow.
    pub fn music_path(&self, server: &str, user_id: &UserId) -> PathBuf {
        self.user_dir(server, user_id).join(MUSIC)
    }

    /// `server`'s `user_id`'s plays and likes not sent yet.
    pub fn offline_plays_path(&self, server: &str, user_id: &UserId) -> PathBuf {
        self.user_dir(server, user_id).join(OFFLINE_PLAYS)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.root.join(SETTINGS)
    }

    /// Where this store writes tracks being kept as they play: a
    /// directory of its own under [`LISTENING_PARTS`], named at the first
    /// call and kept by this process from every sweep's
    /// ([`Store::sweep_listening`]). Each call (each track started) makes
    /// it again if it is gone and touches it, so another client on the
    /// same downloads (an app's background process, an extension)
    /// sweeping at its start finds it fresh and leaves it be.
    pub async fn listening_parts(&self) -> std::io::Result<PathBuf> {
        let root = self.root.join(LISTENING_PARTS);
        let dir = self
            .listening
            .get_or_init(|| async move { claim_parts(&root) })
            .await
            .clone();
        let touched = dir.clone();
        match tokio::task::spawn_blocking(move || touch_parts(&touched)).await {
            Ok(touched) => touched?,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => return Err(std::io::Error::other(e)),
        }
        Ok(dir)
    }

    /// Remove the parts of tracks that were being kept as they played
    /// when their client stopped: none is whole, and a part is not gone
    /// on with. A client's directory untouched for [`STALE_PARTS`] is a
    /// client's gone; a younger one may be a client's still open (another
    /// process's), and is left, as is every one this process named. Parts
    /// an older SDK wrote straight into [`LISTENING_PARTS`] go too.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (manager::run)"
    )]
    pub fn sweep_listening(&self) -> std::io::Result<()> {
        let root = self.root.join(LISTENING_PARTS);
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            if let Err(e) = sweep_parts(&entry) {
                tracing::warn!(path = %entry.path().display(), error = %e, "tracks part kept from listening not removed");
            }
        }
        Ok(())
    }

    /// The servers and users with a file `name` (music, plays) of their
    /// own.
    #[expect(
        clippy::disallowed_methods,
        reason = "on a blocking thread: inside spawn_blocking (the downloads' on_disk and writing), on the offline-db thread, or a sync call of the app's (Downloads::list and the like)"
    )]
    pub fn users_with(&self, name: &str) -> Vec<(EndpointKey, UserId)> {
        let mut users = Vec::new();
        for server in read_dir(&self.root) {
            for user in user_dirs(&server) {
                if user.join(name).exists()
                    && let (Some(s), Some(u)) = (
                        server.file_name().and_then(|n| n.to_str()),
                        user.file_name().and_then(|n| n.to_str()),
                    )
                    && let (Some(s), Some(u)) = (
                        undo_dir_name(s).and_then(|s| s.parse::<EndpointKey>().ok()),
                        undo_dir_name(u),
                    )
                {
                    users.push((s, UserId::from(u)));
                }
            }
        }
        users
    }

    /// The bytes every download takes on disk.
    pub fn used(&self) -> u64 {
        // Every entry, files too: `read_dir` gives directories alone.
        #[expect(
            clippy::disallowed_methods,
            reason = "called only by used, from Downloads::space, a sync call of the app's"
        )]
        fn walk(dir: &Path) -> u64 {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return 0;
            };
            entries
                .filter_map(Result::ok)
                .map(|e| match e.metadata() {
                    Ok(meta) if meta.is_dir() => walk(&e.path()),
                    Ok(meta) => meta.len(),
                    Err(_) => 0,
                })
                .sum()
        }
        walk(&self.root)
    }
}

pub(crate) const MUSIC_FILE: &str = MUSIC;
pub(crate) const OFFLINE_PLAYS_FILE: &str = OFFLINE_PLAYS;

/// The JSON at `path`; the default if there is none, or it cannot be
/// read (said so in the log).
#[expect(
    clippy::disallowed_methods,
    reason = "on a blocking thread: inside spawn_blocking (the downloads' on_disk and writing), on the offline-db thread, or a sync call of the app's (Downloads::list and the like)"
)]
pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            tracing::warn!(path = %path.display(), error = %e, "a downloads file cannot be read; started over");
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// The JSON at `path`, read to be changed and written back: the default
/// when there is no file. One that cannot be decoded is moved aside, to
/// `<name>.unreadable-<unix seconds>-<pid>-<n>` beside it, and read as the default:
/// what is written next does not destroy it, and it is not in the way of
/// every later change. Any other error reading it is returned: a change
/// made on the default would write over what is there (a queue of
/// offline changes not sent yet) when it is only unreadable for now.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (the downloads' writing; Store::remove's callers)"
)]
pub(crate) fn read_json_to_change<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> std::io::Result<T> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(value),
        Err(e) => {
            // Its own name to this process and this setting aside: two in
            // one second (two processes, or a queue set aside again) do
            // not write over each other.
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut aside = path.as_os_str().to_owned();
            aside.push(format!(
                ".unreadable-{}-{}-{n}",
                super::now(),
                std::process::id()
            ));
            let aside = PathBuf::from(aside);
            std::fs::rename(path, &aside)?;
            tracing::warn!(path = %path.display(), aside = %aside.display(), error = %e, "a downloads file cannot be decoded; set aside and started over");
            Ok(T::default())
        }
    }
}

/// How long a client's directory of listening parts must have gone
/// untouched to be swept: a client touches it at each track it starts
/// ([`Store::listening_parts`]), and its parts' times move at each write,
/// so this is a day of a client open with nothing played, or a track
/// paused for a day. Such a part swept fails its next write, and the
/// track is not kept: nothing else is lost.
const STALE_PARTS: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The directories of listening parts this process named
/// ([`claim_parts`]): never swept by it, however long untouched.
static CLAIMED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// One entry of the listening parts' directory, swept
/// ([`Store::sweep_listening`]).
#[expect(
    clippy::disallowed_methods,
    reason = "called only by sweep_listening, inside spawn_blocking"
)]
fn sweep_parts(entry: &std::fs::DirEntry) -> std::io::Result<()> {
    let path = entry.path();
    if !entry.file_type()?.is_dir() {
        return std::fs::remove_file(&path);
    }
    if CLAIMED.lock().contains(&path) {
        return Ok(());
    }
    // The newest of the directory's time and its parts': a part being
    // written moves its own time, not its directory's.
    let mut newest = entry.metadata()?.modified()?;
    for part in std::fs::read_dir(&path)?.flatten() {
        if let Ok(modified) = part.metadata().and_then(|m| m.modified()) {
            newest = newest.max(modified);
        }
    }
    if newest.elapsed().is_ok_and(|age| age > STALE_PARTS) {
        std::fs::remove_dir_all(&path)
    } else {
        Ok(())
    }
}

/// A name for this client's own directory of listening parts, under
/// `root`: the process's id and a random nonce, kept from this process's
/// sweeps ([`CLAIMED`]). Made by [`touch_parts`].
fn claim_parts(root: &Path) -> PathBuf {
    let mut nonce = [0u8; 8];
    // With no randomness the counter alone still tells this process's
    // stores apart.
    let _ = getrandom::fill(&mut nonce);
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = root.join(format!(
        "{}-{:016x}-{n}",
        std::process::id(),
        u64::from_le_bytes(nonce)
    ));
    CLAIMED.lock().insert(dir.clone());
    dir
}

/// Make `dir` if it is not there (swept by another client, after a day
/// untouched), and move its time to now: a sweep finds it in use.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (Store::listening_parts)"
)]
fn touch_parts(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // A name made and removed moves the directory's time on every
    // platform, with no handle on the directory itself.
    let mark = dir.join(".touched");
    std::fs::File::create(&mark)?;
    std::fs::remove_file(&mark)
}

/// `entry`, of a download being removed, joins the offline watch entries
/// carried for the next sync: in place of one of the same item, unless
/// that one is newer (another copy of the item, another quality, removed
/// before with a later watch). Of the same second, the one removed last
/// stays.
fn carry(carried: &mut Vec<OfflineWatch>, entry: OfflineWatch) {
    match carried.iter_mut().find(|c| c.id == entry.id) {
        Some(kept) if kept.at > entry.at => {}
        Some(kept) => *kept = entry,
        None => carried.push(entry),
    }
}

/// Write `value` to `path` as JSON, whole or not at all, and kept
/// ([`files::write`]).
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (the downloads' on_disk and writing; Store::write's callers)"
)]
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    files::write(
        path,
        &serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?,
    )
}

/// [`write_json`] on one line, with no spaces.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by set_carried, inside spawn_blocking"
)]
fn write_json_compact<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    files::write(
        path,
        &serde_json::to_vec(value).map_err(std::io::Error::other)?,
    )
}

/// [`dir_name`] undone; `None` for a name it would not make.
fn undo_dir_name(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `a` is further along than `b`: finished, or with more on disk.
fn further(a: &Manifest, b: &Manifest) -> bool {
    let done = |m: &Manifest| matches!(m.phase, DownloadPhase::Done);
    (done(a), a.offset) > (done(b), b.offset)
}

/// A name beside download directory `dir` for it to be deleted under
/// ([`TOMBSTONE`]): its own to this process and this removal.
fn tombstone(dir: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let key = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!("{TOMBSTONE}{key}-{}-{n}", std::process::id()))
}

fn is_tombstone(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(TOMBSTONE))
}

/// A server's users' directories: every one but its files'.
fn user_dirs(server: &Path) -> Vec<PathBuf> {
    read_dir(server)
        .into_iter()
        .filter(|d| d.file_name().is_none_or(|n| n != FILES))
        .collect()
}

/// The directories in `dir`; none if it cannot be read.
#[expect(
    clippy::disallowed_methods,
    reason = "on a blocking thread: inside spawn_blocking (the downloads' on_disk and writing), on the offline-db thread, or a sync call of the app's (Downloads::list and the like)"
)]
fn read_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// The manifest at `path`; `None` if there is none, or it is one this
/// build does not read (a newer version, an unknown kind).
#[expect(
    clippy::disallowed_methods,
    reason = "on a blocking thread: inside spawn_blocking (the downloads' on_disk and writing), on the offline-db thread, or a sync call of the app's (Downloads::list and the like)"
)]
fn read_manifest(path: &Path) -> std::io::Result<Option<Manifest>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    decode_manifest(path, &bytes)
}

/// [`read_manifest`] of `bytes`, read from `path`.
fn decode_manifest(path: &Path, bytes: &[u8]) -> std::io::Result<Option<Manifest>> {
    // Read whole at once; the header alone only when that fails, to tell
    // a newer build's entry from a broken one.
    let (version, kind, read) = match serde_json::from_slice::<Manifest>(bytes) {
        Ok(m) => (m.version, m.kind, Ok(m)),
        Err(e) => {
            let header: Header = serde_json::from_slice(bytes).map_err(std::io::Error::other)?;
            (header.version, header.kind, Err(e))
        }
    };
    if version > VERSION || kind == EntryKind::Unknown {
        tracing::debug!(path = %path.display(), version, "an entry of a newer build; left as it is");
        return Ok(None);
    }
    let mut m = read.map_err(std::io::Error::other)?;
    if !fits(&mut m, path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "the manifest names another place than its own (key {:?}, kind {:?}, server {:?})",
                m.key, m.kind, m.server
            ),
        ));
    }
    if m.version < VERSION {
        m.upgrade();
    }
    Ok(Some(m))
}

/// `m`, read from `path`, is the manifest of the directory it is in: its
/// kind is the one above it, and its server the one above that's parent
/// (`<server>/%files/` now, `<server>/<user>/` in 0.14.0's layout); and
/// the directory's name is a key (a hash, all hex). Every write goes to
/// where the manifest itself says ([`Store::dir`]), so one copied,
/// restored or damaged to name another kind or server would write over
/// another download's manifest; it is not read. One whose key alone is
/// not its directory's name takes that name as its key: a migration cut
/// short wrote it so ([`Store::migrate_one`]), and its writes then go to
/// its own directory and nowhere else.
fn fits(m: &mut Manifest, path: &Path) -> bool {
    fn name(dir: Option<&Path>) -> Option<&str> {
        dir.and_then(Path::file_name).and_then(|n| n.to_str())
    }
    let key = path.parent();
    let kind = key.and_then(Path::parent);
    let server = kind.and_then(Path::parent).and_then(Path::parent);
    let Some(key) = name(key).filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return false;
    };
    if name(kind) != Some(m.kind.dir())
        || name(server) != Some(dir_name(&m.server.to_string()).as_str())
    {
        return false;
    }
    if m.key != key {
        tracing::info!(path = %path.display(), key = m.key, "a manifest under another key than its directory's takes the directory's");
        key.clone_into(&mut m.key);
    }
    true
}

/// `path`'s SHA-256, as 64 hex digits, read on a blocking thread: a film
/// is gigabytes.
pub(crate) async fn sha256_file(path: &Path) -> std::io::Result<String> {
    let path = path.to_path_buf();
    match tokio::task::spawn_blocking(move || sha256_of(&path)).await {
        Ok(sum) => sum,
        // A panic in it is this caller's, as on_disk's are.
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

/// `path`'s SHA-256, as 64 hex digits.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (sha256_file)"
)]
fn sha256_of(path: &Path) -> std::io::Result<String> {
    use sha2::Digest as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    hash_read(&mut file, &mut hasher, u64::MAX, || true)?;
    Ok(hex(&hasher.finalize()))
}

/// How far a [`hash_read`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HashRead {
    /// The bytes hashed.
    pub read: u64,
    /// The reader ran out: it was hashed to its end.
    pub at_end: bool,
}

/// What `reader` gives, hashed into `hasher`: at most `limit` bytes, a
/// MiB at a time, each only while `go_on` says so. The one SHA-256 file
/// reader of the downloads: a whole file, the part a transfer kept, a
/// step of a done file read back. Blocking: on the blocking pool only.
pub(super) fn hash_read(
    reader: &mut impl std::io::Read,
    hasher: &mut sha2::Sha256,
    limit: u64,
    mut go_on: impl FnMut() -> bool,
) -> std::io::Result<HashRead> {
    use sha2::Digest as _;
    let mut buf = vec![0u8; 1 << 20];
    let mut read = 0u64;
    while read < limit && go_on() {
        let want = usize::try_from(limit - read).map_or(buf.len(), |left| left.min(buf.len()));
        let n = match reader.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Ok(HashRead { read, at_end: true });
        }
        hasher.update(&buf[..n]);
        read += n as u64;
    }
    Ok(HashRead {
        read,
        at_end: false,
    })
}

/// A digest as lowercase hex digits, as the server gives a SHA-256.
pub(super) fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
pub(crate) mod tests {
    /// The server the downloads here are of, as its key's text.
    pub(crate) fn sk() -> String {
        crate::test_fixtures::key_of("server-key").to_string()
    }
    use super::*;
    use spoolframe_types::{MediaKind, Movie, Namespace, PlaybackState};

    fn movie() -> Item {
        Item::Movie(Movie {
            merge: Default::default(),
            id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
            title: "Alien".into(),
            year: Some(1979),
            release_date: None,
            summary: None,
            content_rating: None,
            duration: None,
            cast: Vec::new(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    pub(crate) fn manifest(key: &str, created_at: i64) -> Manifest {
        Store::manifest(
            EntryKind::Film,
            key.into(),
            crate::test_fixtures::key_of("server-key"),
            "local:0f3a".into(),
            "alice".into(),
            movie(),
            MediaTracks::default(),
            DownloadSource::Original,
            DownloadTracks::All,
            LocalWatch::default(),
            created_at,
        )
    }

    fn store(test: &str) -> Store {
        let dir =
            std::env::temp_dir().join(format!("sf-sdk-downloads-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::new(dir)
    }

    fn id() -> MediaId {
        MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap()
    }

    /// An item's downloads, from the index: one written after it was
    /// read is found, and one removed is not.
    #[test]
    fn an_item_s_downloads_are_found_as_they_are_written_and_removed() {
        let store = store("of-item");
        let first = manifest("aa", 1);
        store.write(&first).unwrap();
        assert_eq!(keys(store.of_item(&id())), ["aa"]);
        store.write(&manifest("bb", 2)).unwrap();
        store.remove(&first).unwrap();
        let other = MediaId::new(Namespace::Plex, MediaKind::Movie, "2").unwrap();
        assert_eq!(
            (keys(store.of_item(&id())), keys(store.of_item(&other))),
            (vec!["bb".to_owned()], Vec::new())
        );
    }

    /// The entries of `store`'s film directory, by name.
    fn film_dir_names(store: &Store) -> Vec<String> {
        let films = store.files_dir(sk().as_str()).join(EntryKind::Film.dir());
        let mut names: Vec<String> = std::fs::read_dir(films)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A removal goes in one step: a download whose files cannot be
    /// deleted yet is gone whole all the same, never seen half removed,
    /// and its files go at the next start.
    #[cfg(unix)]
    #[test]
    fn a_download_is_removed_whole_and_what_is_left_goes_at_the_next_start() {
        use std::os::unix::fs::PermissionsExt;
        let store = store("removed-whole");
        let mut m = manifest("aa", 1);
        m.phase = DownloadPhase::Done;
        store.write(&m).unwrap();
        std::fs::write(store.dir(&m).join("media.mp4"), b"film").unwrap();
        // Its files cannot be deleted: nothing in it can be unlinked.
        let read_only = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(store.dir(&m), read_only).unwrap();
        let removed = store.remove(&m);
        let seen = (store.scan().len(), store.find("aa").is_some());
        let left = film_dir_names(&store);
        for name in &left {
            let path = store
                .files_dir(sk().as_str())
                .join(EntryKind::Film.dir())
                .join(name);
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let restarted = Store::new(store.root().to_path_buf());
        restarted.migrate();
        restarted.sweep();
        assert_eq!(
            (removed.is_ok(), seen, film_dir_names(&store)),
            (true, (0, false), Vec::<String>::new()),
            "left before the restart: {left:?}"
        );
    }

    /// A removal a crash cut short leaves its tombstone: it is not a
    /// download, and goes at the next start.
    #[test]
    fn a_removal_cut_short_is_not_listed_and_goes_at_the_next_start() {
        let store = store("cut-short");
        let m = manifest("aa", 1);
        store.write(&m).unwrap();
        let tomb = store.dir(&m).with_file_name(".gone-aa-1-0");
        std::fs::rename(store.dir(&m), &tomb).unwrap();
        store.rescan();
        let listed = (store.scan().len(), store.of_item(&id()).len());
        let restarted = Store::new(store.root().to_path_buf());
        restarted.migrate();
        restarted.sweep();
        assert_eq!((listed, tomb.exists()), ((0, 0), false));
    }

    /// Another process writes into the same directory (an iOS background
    /// session, a share extension, Android's WorkManager): its download
    /// of an item this one has read is found, with no rescan.
    #[test]
    fn another_process_s_download_of_an_item_is_found() {
        let here = store("other-process");
        here.write(&manifest("aa", 1)).unwrap();
        assert_eq!(keys(here.of_item(&id())), ["aa"]);
        let there = Store::new(here.root().to_owned());
        there.write(&manifest("bb", 2)).unwrap();
        let mut found = keys(here.of_item(&id()));
        found.sort();
        assert_eq!(found, ["aa", "bb"]);
    }

    /// A download read while its directory was there but its manifest not
    /// yet is found once the manifest is, though the listing didn't move.
    #[test]
    fn a_download_whose_manifest_came_after_its_directory_is_found() {
        let here = store("manifest-after");
        here.write(&manifest("aa", 1)).unwrap();
        let late = manifest("bb", 2);
        std::fs::create_dir_all(here.dir(&late)).unwrap();
        assert_eq!(keys(here.of_item(&id())), ["aa"]);
        let there = Store::new(here.root().to_owned());
        there.write(&late).unwrap();
        let mut found = keys(here.of_item(&id()));
        found.sort();
        assert_eq!(found, ["aa", "bb"]);
    }

    /// A rescan finds a download under way that another process started.
    #[test]
    fn a_rescan_finds_another_process_s_download_under_way() {
        let here = store("rescan");
        assert!(here.active().is_empty());
        let there = Store::new(here.root().to_owned());
        there.write(&manifest("aa", 1)).unwrap();
        here.rescan();
        assert_eq!(here.active(), ["aa"]);
    }

    fn keys(found: Vec<Manifest>) -> Vec<String> {
        found.into_iter().map(|m| m.key).collect()
    }

    #[test]
    fn the_same_request_has_the_same_key_whatever_the_order_of_its_tracks() {
        let chosen = |audio: Vec<u32>| DownloadTracks::Chosen {
            audio,
            subtitles: vec![2],
        };
        let key = |tracks| {
            key_of(
                "s",
                EntryKind::Film,
                &id(),
                &DownloadSource::Original,
                &tracks,
            )
        };
        assert_eq!(key(chosen(vec![1, 0])), key(chosen(vec![0, 1, 1])));
        assert_ne!(key(chosen(vec![0])), key(chosen(vec![0, 1])));
        assert_ne!(key(chosen(vec![0])), key(DownloadTracks::All));
    }

    #[test]
    fn another_server_kind_or_source_has_another_key() {
        let all = DownloadTracks::All;
        let original = DownloadSource::Original;
        let film = EntryKind::Film;
        let base = key_of("s", film, &id(), &original, &all);
        assert_ne!(base, key_of("t", film, &id(), &original, &all));
        assert_ne!(
            base,
            key_of("s", EntryKind::Episode, &id(), &original, &all)
        );
        let mobile = DownloadSource::Profile {
            name: "Mobile".into(),
        };
        assert_ne!(base, key_of("s", film, &id(), &mobile, &all));
        assert_eq!(base.len(), 32);
    }

    /// A key names a directory already on disk: the same inputs give the
    /// same bytes, build after build.
    #[test]
    fn a_download_s_key_does_not_change() {
        let key = key_of(
            "s",
            EntryKind::Film,
            &id(),
            &DownloadSource::Original,
            &DownloadTracks::All,
        );
        assert_eq!(key, "ab616441e5cf44e6d44aea3cbbe01e32");
        let track = MediaId::new(Namespace::Plex, MediaKind::Track, "32").unwrap();
        assert_eq!(kept_key("s", &track), "5846f3e3807adad07ba3f7df6d6aeadc");
    }

    /// A track kept from listening and the same track downloaded are two
    /// entries; each music container has the extension players expect.
    #[test]
    fn a_kept_track_has_a_key_of_its_own_and_music_its_own_extensions() {
        let track = MediaId::new(Namespace::Plex, MediaKind::Track, "32").unwrap();
        let downloaded = key_of(
            "s",
            EntryKind::Track,
            &track,
            &DownloadSource::Original,
            &DownloadTracks::All,
        );
        assert_ne!(kept_key("s", &track), downloaded);
        assert_ne!(kept_key("s", &track), kept_key("t", &track));
        assert_eq!(
            [
                Container::Mp4,
                Container::Flac,
                Container::Mp3,
                Container::Ogg,
                Container::Matroska
            ]
            .map(|c| extension(EntryKind::Track, c)),
            ["m4a", "flac", "mp3", "ogg", "mka"]
        );
        assert_eq!(extension(EntryKind::Film, Container::Mp4), "mp4");
    }

    /// A file is the server's on this device, not a user's: beside the
    /// users' directories, under a name none of theirs can have.
    #[test]
    fn a_download_lives_under_its_server_s_files() {
        let store = store("layout");
        let m = manifest("ab12", 1);
        assert_eq!(
            store.dir(&m),
            store
                .root()
                .join(sk().as_str())
                .join("%files")
                .join("film")
                .join("ab12")
        );
        assert_eq!(
            store.user_dir(
                sk().as_str(),
                &spoolframe_protocol::UserId::from("local:0f3a")
            ),
            store.root().join(sk().as_str()).join("local%3A0f3a")
        );
        assert_ne!(dir_name("%files"), FILES);
        assert_eq!(undo_dir_name("local%3A0f3a").as_deref(), Some("local:0f3a"));
        assert_eq!(dir_name(".."), "%2E%2E");
    }

    #[test]
    fn a_manifest_written_reads_back_and_a_half_written_one_is_not_listed() {
        let store = store("manifest");
        let m = manifest("ab12", 1);
        store.write(&m).unwrap();
        assert_eq!(store.find("ab12"), Some(m.clone()));
        // Pretty, as builds before wrote it.
        let written = std::fs::read(store.dir(&m).join(MANIFEST)).unwrap();
        assert_eq!(written, serde_json::to_vec_pretty(&m).unwrap());
        // A crash while writing the next leaves its new file beside it:
        // the last one whole is what is read.
        std::fs::write(
            store.dir(&m).join(format!("{MANIFEST}.new")),
            b"{\"version\":",
        )
        .unwrap();
        assert_eq!(store.scan(), vec![m.clone()]);
        // A directory with no manifest is a download that never started.
        std::fs::create_dir_all(store.files_dir(sk().as_str()).join("film").join("cd34")).unwrap();
        assert_eq!(store.scan(), vec![m]);
    }

    #[test]
    fn downloads_are_listed_oldest_first() {
        let store = store("order");
        store.write(&manifest("bb", 20)).unwrap();
        store.write(&manifest("aa", 10)).unwrap();
        let keys: Vec<String> = store.scan().into_iter().map(|m| m.key).collect();
        assert_eq!(keys, ["aa", "bb"]);
    }

    /// An album's tracks, started in the same second, move in the album's
    /// order, not their keys'.
    #[test]
    fn what_was_started_together_moves_in_its_own_order() {
        let store = store("place");
        let mut first = manifest("ff", 10);
        let mut second = manifest("aa", 10);
        (first.place, second.place) = (0, 1);
        store.write(&second).unwrap();
        store.write(&first).unwrap();
        assert_eq!(store.active(), ["ff", "aa"]);
        let fresh = Store::new(store.root().to_path_buf());
        assert_eq!(fresh.active(), ["ff", "aa"]);
        let keys: Vec<String> = store.scan().into_iter().map(|m| m.key).collect();
        assert_eq!(keys, ["ff", "aa"]);
    }

    /// What is under way is kept as each download is written and removed,
    /// and is what a fresh read of the disk finds.
    #[test]
    fn the_downloads_under_way_follow_each_write() {
        let store = store("active");
        store.write(&manifest("bb", 20)).unwrap();
        assert_eq!(store.active(), ["bb"]);
        let older = manifest("aa", 10);
        store.write(&older).unwrap();
        let mut done = manifest("cc", 5);
        store.write(&done).unwrap();
        assert_eq!(store.active(), ["cc", "aa", "bb"]);
        done.phase = DownloadPhase::Done;
        store.write(&done).unwrap();
        store.remove(&older).unwrap();
        assert_eq!(store.active(), ["bb"]);
        let other = Store::new(store.root().to_path_buf());
        assert_eq!(other.active(), ["bb"]);
        // Another process finished it.
        store.recheck("bb");
        assert_eq!(store.active(), ["bb"]);
        let mut bb = manifest("bb", 20);
        bb.phase = DownloadPhase::Done;
        other.write(&bb).unwrap();
        store.recheck("bb");
        assert!(store.active().is_empty());
    }

    /// What a test runs in [`Store::rescan`] after its read of the disk,
    /// before it takes the lock again.
    pub(crate) mod rescan_read {
        use std::path::{Path, PathBuf};
        use std::sync::Mutex;

        type Hook = Box<dyn FnOnce() + Send>;

        static HOOKS: Mutex<Vec<(PathBuf, Hook)>> = Mutex::new(Vec::new());

        /// Run `hook` once, at the next rescan of the store at `root`.
        pub(crate) fn set(root: PathBuf, hook: impl FnOnce() + Send + 'static) {
            HOOKS.lock().unwrap().push((root, Box::new(hook)));
        }

        pub(in super::super) fn run(root: &Path) {
            let hook = {
                let mut hooks = HOOKS.lock().unwrap();
                let at = hooks.iter().position(|(r, _)| r == root);
                at.map(|at| hooks.remove(at).1)
            };
            if let Some(hook) = hook {
                hook();
            }
        }
    }

    /// Codex P3-4 (0.22 final): a rescan reads the directory without
    /// holding the downloads under way, so the manager's pick of the next
    /// one (and the app's running count) is answered while it reads; a
    /// download written meanwhile is kept, though the read missed it.
    #[test]
    fn a_rescan_holds_no_one_up_while_it_reads_and_keeps_a_write_made_then() {
        use std::sync::mpsc;
        let store = store("rescan");
        store.write(&manifest("aa", 10)).unwrap();
        assert_eq!(store.active(), ["aa"]);
        let (said, heard) = mpsc::channel();
        let writer: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::default();
        let answered: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
        let (other, slot, told) = (store.clone(), writer.clone(), answered.clone());
        rescan_read::set(store.root().to_path_buf(), move || {
            *slot.lock() = Some(std::thread::spawn(move || {
                let keys = other.active();
                other.write(&manifest("bb", 20)).unwrap();
                let _ = said.send(keys);
            }));
            // Answered while the rescan is between its read and its
            // write-back, or not within the bound.
            *told.lock() = heard.recv_timeout(std::time::Duration::from_secs(10)).ok();
        });
        store.rescan();
        let waiting = writer.lock().take();
        waiting.unwrap().join().unwrap();
        let answered = answered.lock().take();
        assert_eq!(
            (answered, store.active()),
            (
                Some(vec!["aa".to_owned()]),
                vec!["aa".to_owned(), "bb".to_owned()]
            )
        );
    }

    #[test]
    fn a_key_that_is_not_a_hash_finds_nothing() {
        let store = store("find");
        store.write(&manifest("ab12", 1)).unwrap();
        assert_eq!(store.find("../ab12"), None);
        assert_eq!(store.find("ab12").map(|m| m.key), Some("ab12".into()));
    }

    /// A file held twice (PX-51: an album and a playlist) stays when one
    /// lets go, and goes with the last.
    #[test]
    fn a_file_goes_only_when_nothing_holds_it() {
        let store = store("holds");
        let album = Hold {
            by: "album".into(),
            id: Some("plex:album:3".into()),
            user: Some("local:0f3a".into()),
        };
        let mut m = manifest("ab12", 1);
        m.add_hold(&album);
        m.add_hold(&album);
        assert_eq!(
            m.holds,
            [
                Hold::download(&spoolframe_protocol::UserId::from("local:0f3a")),
                album.clone()
            ]
        );
        store.write(&m).unwrap();
        assert!(
            !store
                .release(
                    &mut m,
                    &Hold::download(&spoolframe_protocol::UserId::from("local:0f3a"))
                )
                .unwrap()
        );
        assert_eq!(
            store.find("ab12").map(|m| m.holds),
            Some(vec![album.clone()])
        );
        assert!(store.release(&mut m, &album).unwrap());
        assert_eq!(store.find("ab12"), None);
        assert!(!store.dir(&m).exists());
    }

    /// A track is read from its own directory: the same one `find`
    /// finds, and none of another server's.
    #[test]
    fn a_track_is_found_where_it_is() {
        let store = store("track");
        let mut m = manifest("ab12", 1);
        m.kind = EntryKind::Track;
        store.write(&m).unwrap();
        assert_eq!(store.find_track(sk().as_str(), "ab12"), store.find("ab12"));
        assert!(store.find("ab12").is_some());
        assert_eq!(store.find_track("other", "ab12"), None);
        assert_eq!(store.find_track(sk().as_str(), "../ab12"), None);
    }

    /// The user fetching a file lets go of it while another still holds
    /// it: the other fetches it, prepared again as theirs.
    #[test]
    fn a_file_another_user_holds_is_handed_to_them() {
        let store = store("handoff");
        let mut m = manifest("ab12", 1);
        m.id = Some("alice's download".into());
        m.phase = DownloadPhase::Transferring;
        m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(
            "local:bob",
        )));
        store.write(&m).unwrap();
        assert!(
            !store
                .release(
                    &mut m,
                    &Hold::download(&spoolframe_protocol::UserId::from("local:0f3a"))
                )
                .unwrap()
        );
        let m = store.find("ab12").unwrap();
        assert_eq!(m.user_id, "local:bob");
        assert_eq!(m.id, None);
        assert!(matches!(m.phase, DownloadPhase::Preparing { .. }));
    }

    /// A finished file stays as it is when its fetcher lets go, not
    /// fetched again; the next holder fetches its add-ons from now on.
    #[test]
    fn a_finished_file_is_not_fetched_again_for_another_user() {
        let store = store("handoff-done");
        let mut m = manifest("ab12", 1);
        m.phase = DownloadPhase::Done;
        m.add_hold(&Hold::download(&spoolframe_protocol::UserId::from(
            "local:bob",
        )));
        store.write(&m).unwrap();
        assert!(
            !store
                .release(
                    &mut m,
                    &Hold::download(&spoolframe_protocol::UserId::from("local:0f3a"))
                )
                .unwrap()
        );
        let m = store.find("ab12").unwrap();
        assert_eq!(
            (m.phase, m.user_id.as_str()),
            (DownloadPhase::Done, "local:bob")
        );
    }

    /// Who may see a file: whoever holds it, and every profile for one
    /// kept from listening.
    #[test]
    fn a_file_is_each_holder_s_and_a_kept_one_everyone_s() {
        let mut m = manifest("ab12", 1);
        assert!(m.is_for(&spoolframe_protocol::UserId::from("local:0f3a")));
        assert!(!m.is_for(&spoolframe_protocol::UserId::from("local:bob")));
        m.add_hold(&Hold::listening());
        assert!(m.is_for(&spoolframe_protocol::UserId::from("local:bob")));
        assert!(!m.held_by(&spoolframe_protocol::UserId::from("local:bob")));
    }

    /// 0.14.0's layout: each user's files under their directory. Moved
    /// under the new keys, the same film twice becomes one file held by
    /// both with each one's watch state, a kept track moves, and what is
    /// the user's own (their music, the watch of deleted downloads) stays.
    #[test]
    fn the_per_user_layout_of_0_14_0_is_moved_and_merged() {
        let store = store("migrate");
        let old = |user: &str, kind: &str, key: &str| {
            store
                .user_dir(sk().as_str(), &spoolframe_protocol::UserId::from(user))
                .join(kind)
                .join(key)
        };
        let write_old = |user: &str, m: serde_json::Value, done: bool| {
            let dir = old(
                user,
                m["kind"].as_str().unwrap(),
                m["key"].as_str().unwrap(),
            );
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(MANIFEST), m.to_string()).unwrap();
            if done {
                std::fs::write(dir.join("media.mkv"), user).unwrap();
            }
        };
        // As 0.14.0 wrote them: version 1, one `watch`, holds with no user.
        let v1 = |user: &str, key: &str, position: u64, done: bool| {
            let mut m = serde_json::to_value(manifest(key, 1)).unwrap();
            m["version"] = 1.into();
            m["user_id"] = user.into();
            m["holds"] = serde_json::json!([{"by": "download", "id": null}]);
            m.as_object_mut().unwrap().remove("watches");
            m["watch"] = serde_json::to_value(LocalWatch {
                position: Some(std::time::Duration::from_millis(position)),
                watched: None,
                at: spoolframe_types::serde_time::unix_seconds::from_wire(5),
                pending: true,
            })
            .unwrap();
            if done {
                m["phase"] = serde_json::to_value(DownloadPhase::Done).unwrap();
                m["file"] = serde_json::json!(null);
            }
            m
        };
        write_old("local:0f3a", v1("local:0f3a", "aaaa", 10, true), true);
        write_old("local:bob", v1("local:bob", "bbbb", 20, false), false);
        let track = MediaId::new(Namespace::Plex, MediaKind::Track, "32").unwrap();
        let old_kept = key_hash(&[
            "listening:1",
            sk().as_str(),
            "local:bob",
            &track.to_string(),
        ]);
        let mut kept = v1("local:bob", &old_kept, 0, true);
        kept["kind"] = "track".into();
        kept["item"]["id"] = serde_json::to_value(&track).unwrap();
        kept["holds"] = serde_json::json!([{"by": "listening", "id": null}]);
        write_old("local:bob", kept, true);
        let music = store.music_path(
            sk().as_str(),
            &spoolframe_protocol::UserId::from("local:bob"),
        );
        std::fs::write(&music, "{}").unwrap();

        store.migrate();

        let key = key_of(
            sk().as_str(),
            EntryKind::Film,
            &id(),
            &DownloadSource::Original,
            &DownloadTracks::All,
        );
        let films: Vec<Manifest> = store
            .scan()
            .into_iter()
            .filter(|m| m.kind == EntryKind::Film)
            .collect();
        assert_eq!(films.len(), 1);
        let film = &films[0];
        assert_eq!(film.key, key);
        assert_eq!(film.version, VERSION);
        assert_eq!(
            film.holds,
            [
                Hold::download(&spoolframe_protocol::UserId::from("local:0f3a")),
                Hold::download(&spoolframe_protocol::UserId::from("local:bob"))
            ]
        );
        assert_eq!(
            film.watch_of(&spoolframe_protocol::UserId::from("local:0f3a"))
                .position,
            Some(std::time::Duration::from_millis(10))
        );
        assert_eq!(
            film.watch_of(&spoolframe_protocol::UserId::from("local:bob"))
                .position,
            Some(std::time::Duration::from_millis(20))
        );
        // The finished one stayed, with its file.
        assert_eq!(film.phase, DownloadPhase::Done);
        assert_eq!(
            std::fs::read_to_string(store.dir(film).join("media.mkv")).unwrap(),
            "local:0f3a"
        );
        let moved = store
            .find_track(sk().as_str(), &kept_key(sk().as_str(), &track))
            .expect("the kept track moved");
        assert!(moved.cached_only());
        assert!(moved.is_for(&spoolframe_protocol::UserId::from("local:0f3a")));
        assert!(!old("local:0f3a", "film", "aaaa").exists());
        assert!(
            !store
                .user_dir(
                    sk().as_str(),
                    &spoolframe_protocol::UserId::from("local:bob")
                )
                .join("film")
                .exists()
        );
        assert!(
            !store
                .user_dir(
                    sk().as_str(),
                    &spoolframe_protocol::UserId::from("local:bob")
                )
                .join("track")
                .exists()
        );
        assert!(music.exists());
        // Run again: nothing more to do.
        store.migrate();
        assert_eq!(store.scan().len(), 2);
    }

    /// A manifest written before a failure had a cause still loads: its
    /// failure's cause is `other`.
    #[test]
    fn a_failure_kept_before_causes_loads_as_other() {
        let store = store("old-failure");
        let m = manifest("ab12", 1);
        let mut json = serde_json::to_value(&m).unwrap();
        json["phase"] = serde_json::json!({"type": "failed", "reason": "the conversion failed"});
        let path = store.dir(&m).join(MANIFEST);
        std::fs::create_dir_all(store.dir(&m)).unwrap();
        std::fs::write(&path, json.to_string()).unwrap();
        assert_eq!(
            store.find("ab12").map(|m| m.phase),
            Some(DownloadPhase::Failed {
                reason: "the conversion failed".into(),
                cause: spoolframe_protocol::downloads::DownloadFailure::Other,
            })
        );
    }

    /// A manifest written before the expected size was kept still loads,
    /// with none.
    #[test]
    fn a_manifest_without_an_expected_size_loads_with_none() {
        let store = store("old-expected");
        let mut m = manifest("ab12", 1);
        m.expected_size = Some(5);
        let mut json = serde_json::to_value(&m).unwrap();
        json.as_object_mut().unwrap().remove("expected_size");
        std::fs::create_dir_all(store.dir(&m)).unwrap();
        std::fs::write(store.dir(&m).join(MANIFEST), json.to_string()).unwrap();
        assert_eq!(store.find("ab12").map(|m| m.expected_size), Some(None));
    }

    /// A manifest kept before add-ons, with no `addons`, is read with
    /// none, at the same version.
    #[test]
    fn a_manifest_kept_before_add_ons_reads_with_none() {
        let store = store("before-addons");
        let mut m = manifest("ab12", 1);
        m.addons.push(super::super::addons::StoredAddon {
            addon: super::super::DownloadAddon {
                kind: super::super::AddonKind::Subtitle,
                place: 0,
                path: Some("addons/sub-0.vtt".into()),
                format: super::super::AddonFormat::WebVtt,
                language: None,
                state: super::super::AddonState::Ready,
                received: 0,
                size: None,
            },
            id: None,
            sha256: None,
        });
        store.write(&m).unwrap();
        assert_eq!(store.find("ab12").map(|m| m.addons.len()), Some(1));
        let path = store.dir(&m).join(MANIFEST);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("addons");
        std::fs::write(&path, json.to_string()).unwrap();
        let read = store.find("ab12").expect("still read");
        assert_eq!((read.addons.len(), read.version), (0, VERSION));
    }

    /// A newer build's entry (a kind this one does not know, or a later
    /// layout) is not listed, and its directory is left as it is.
    #[test]
    fn an_entry_of_a_newer_build_is_left_alone() {
        let store = store("newer");
        let m = manifest("ab12", 1);
        store.write(&m).unwrap();
        let path = store.dir(&m).join(MANIFEST);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json["version"] = (VERSION + 1).into();
        std::fs::write(&path, json.to_string()).unwrap();
        let photo = store.files_dir(sk().as_str()).join("photo").join("cd34");
        std::fs::create_dir_all(&photo).unwrap();
        std::fs::write(
            photo.join(MANIFEST),
            r#"{"version":1,"kind":"photo","whatever":true}"#,
        )
        .unwrap();
        assert!(store.scan().is_empty());
        assert_eq!(store.find("cd34"), None);
        assert!(path.exists() && photo.join(MANIFEST).exists());
    }

    /// A newer build's manifest this one cannot read whole is left alone;
    /// one of this build's that cannot be read is broken.
    #[test]
    fn a_manifest_this_build_cannot_read_is_newer_or_broken() {
        let store = store("unreadable");
        std::fs::create_dir_all(store.root()).unwrap();
        let path = store.root().join(MANIFEST);
        std::fs::write(&path, r#"{"version":3,"kind":"film","holds":"new"}"#).unwrap();
        assert!(matches!(read_manifest(&path), Ok(None)));
        std::fs::write(&path, r#"{"version":2,"kind":"film","holds":"new"}"#).unwrap();
        assert!(read_manifest(&path).is_err());
        std::fs::write(&path, b"{").unwrap();
        assert!(read_manifest(&path).is_err());
    }

    #[test]
    fn a_deleted_download_s_unsent_watch_is_kept_for_the_next_sync() {
        let store = store("carried");
        let mut m = manifest("ab12", 1);
        *m.watch_mut(&spoolframe_protocol::UserId::from("local:0f3a")) = LocalWatch {
            position: Some(std::time::Duration::from_millis(90_000)),
            watched: None,
            at: spoolframe_types::serde_time::unix_seconds::from_wire(1_700_000_000),
            pending: true,
        };
        store.write(&m).unwrap();
        store.remove(&m).unwrap();
        assert!(store.scan().is_empty());
        // On one line, as builds before wrote it.
        let written = std::fs::read(
            store
                .user_dir(
                    sk().as_str(),
                    &spoolframe_protocol::UserId::from("local:0f3a"),
                )
                .join(CARRIED),
        )
        .unwrap();
        assert_eq!(
            written,
            serde_json::to_vec(
                &store
                    .carried(
                        sk().as_str(),
                        &spoolframe_protocol::UserId::from("local:0f3a")
                    )
                    .unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            store
                .carried(
                    sk().as_str(),
                    &spoolframe_protocol::UserId::from("local:0f3a")
                )
                .unwrap(),
            vec![OfflineWatch {
                id: id(),
                position_ms: Some(90_000),
                watched: None,
                at: 1_700_000_000,
            }]
        );
        assert_eq!(
            store.carried_users(),
            vec![(
                crate::test_fixtures::key_of("server-key"),
                "local:0f3a".into()
            )]
        );
        // A sent one is not kept.
        let mut sent = manifest("cd34", 2);
        sent.watch_mut(&spoolframe_protocol::UserId::from("local:0f3a"))
            .pending = false;
        sent.watch_mut(&spoolframe_protocol::UserId::from("local:0f3a"))
            .position = Some(std::time::Duration::from_millis(5));
        store.write(&sent).unwrap();
        store.remove(&sent).unwrap();
        assert_eq!(
            store
                .carried(
                    sk().as_str(),
                    &spoolframe_protocol::UserId::from("local:0f3a")
                )
                .unwrap()
                .len(),
            1
        );
    }

    fn pending_at(m: &mut Manifest, ms: u64, at: i64) {
        *m.watch_mut(&spoolframe_protocol::UserId::from("local:0f3a")) = LocalWatch {
            position: Some(std::time::Duration::from_millis(ms)),
            watched: None,
            at: spoolframe_types::serde_time::unix_seconds::from_wire(at),
            pending: true,
        };
    }

    /// Two copies of one film (two qualities), each watched here and not
    /// sent: removing the one watched earlier last keeps the later watch
    /// for the next sync.
    #[test]
    fn removing_an_older_copy_last_keeps_the_newer_unsent_watch() {
        let store = store("carried-newer");
        let (mut newer, mut older) = (manifest("ab12", 1), manifest("cd34", 2));
        pending_at(&mut newer, 200_000, 1_700_000_200);
        pending_at(&mut older, 100_000, 1_700_000_100);
        for m in [&newer, &older] {
            store.write(m).unwrap();
            store.remove(m).unwrap();
        }
        let carried = store
            .carried(
                sk().as_str(),
                &spoolframe_protocol::UserId::from("local:0f3a"),
            )
            .unwrap();
        assert_eq!(
            carried.iter().map(|c| c.position_ms).collect::<Vec<_>>(),
            [Some(200_000)]
        );
    }

    /// A queue of unsent watch entries that cannot be read now (here, a
    /// link that loops: an error other than not being there) is not read
    /// as empty and written over: the removal fails, and the queue and the
    /// download are as they were.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_unsent_queue_stops_a_removal_rather_than_lose_it() {
        let store = store("carried-unreadable");
        let mut m = manifest("ab12", 1);
        pending_at(&mut m, 90_000, 1_700_000_000);
        store.write(&m).unwrap();
        let user = store.user_dir(
            sk().as_str(),
            &spoolframe_protocol::UserId::from("local:0f3a"),
        );
        std::fs::create_dir_all(&user).unwrap();
        std::os::unix::fs::symlink(CARRIED, user.join(CARRIED)).unwrap();
        let removed = store.remove(&m);
        let queue = std::fs::symlink_metadata(user.join(CARRIED)).unwrap();
        assert_eq!(
            (
                removed.is_err(),
                queue.file_type().is_symlink(),
                store.find("ab12").is_some()
            ),
            (true, true, true)
        );
    }

    /// One that cannot be decoded is set aside, not written over, and the
    /// queue starts again with the entry.
    #[test]
    fn an_undecodable_unsent_queue_is_set_aside() {
        let store = store("carried-undecodable");
        let mut m = manifest("ab12", 1);
        pending_at(&mut m, 90_000, 1_700_000_000);
        store.write(&m).unwrap();
        let user = store.user_dir(
            sk().as_str(),
            &spoolframe_protocol::UserId::from("local:0f3a"),
        );
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join(CARRIED), b"{not json").unwrap();
        store.remove(&m).unwrap();
        let aside: Vec<Vec<u8>> = std::fs::read_dir(&user)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains(".unreadable-"))
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        assert_eq!(
            (
                aside,
                store
                    .carried(
                        sk().as_str(),
                        &spoolframe_protocol::UserId::from("local:0f3a")
                    )
                    .unwrap()
                    .len()
            ),
            (vec![b"{not json".to_vec()], 1)
        );
    }

    /// Two queues set aside in one second are both kept, under names of
    /// their own.
    #[test]
    fn two_set_asides_in_one_second_keep_both() {
        let store = store("set-aside-twice");
        let path = store
            .user_dir(
                sk().as_str(),
                &spoolframe_protocol::UserId::from("local:0f3a"),
            )
            .join(CARRIED);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for bad in [&b"{one"[..], b"{two"] {
            std::fs::write(&path, bad).unwrap();
            let read: Vec<OfflineWatch> = read_json_to_change(&path).unwrap();
            assert!(read.is_empty());
        }
        let mut aside: Vec<Vec<u8>> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains(".unreadable-"))
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        aside.sort();
        assert_eq!(aside, [b"{one".to_vec(), b"{two".to_vec()]);
    }

    /// A manifest whose key, kind or server is not its directory's is not
    /// read: every write goes where the manifest says, which would be
    /// another download's directory, or a path outside the downloads.
    #[test]
    fn a_manifest_naming_another_place_is_not_read() {
        let store = store("misplaced");
        let m = manifest("ab12", 1);
        store.write(&m).unwrap();
        let path = store.dir(&m).join(MANIFEST);
        let read = |field: &str, value: &str| {
            let mut json = serde_json::to_value(&m).unwrap();
            json[field] = value.into();
            std::fs::write(&path, json.to_string()).unwrap();
            store.find("ab12").map(|m| m.key)
        };
        assert_eq!(
            [
                read("kind", "episode"),
                read("server", "another-server"),
                read("key", "ab12"),
            ],
            [None, None, Some("ab12".to_owned())]
        );
    }

    /// A new download where another's manifest is there and cannot be
    /// read, or is a newer build's, is an error, and that manifest is not
    /// written over: its holds and unsent watches are not lost.
    #[test]
    fn a_new_download_does_not_write_over_a_manifest_it_cannot_read() {
        let store = store("commit-unreadable");
        let m = manifest("ab12", 1);
        let path = store.dir(&m).join(MANIFEST);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut newer = serde_json::to_value(&m).unwrap();
        newer["version"] = (VERSION + 1).into();
        let newer = newer.to_string();
        let tried = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let committed = store.commit_new(m.clone()).is_ok();
            (committed, std::fs::read(&path).unwrap() == bytes)
        };
        assert_eq!(
            [tried(b"{not json"), tried(newer.as_bytes())],
            [(false, true), (false, true)]
        );
    }

    /// A new download started by two profiles at once: the one written
    /// first stays, held by both, and the server download the second
    /// prepared is named, for the server to be told to let it go.
    #[test]
    fn a_second_start_of_one_download_names_its_unused_server_download() {
        let store = store("commit-twice");
        let mut first = manifest("ab12", 1);
        first.id = Some("dl-1".into());
        first.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
            "local:0f3a",
        ))];
        store.commit_new(first).unwrap();
        let mut second = manifest("ab12", 2);
        second.id = Some("dl-2".into());
        second.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
            "local:bob",
        ))];
        let (kept, unused) = store.commit_new(second).unwrap();
        assert_eq!(
            (kept.id, kept.holds.len(), unused),
            (Some("dl-1".into()), 2, Some("dl-2".into()))
        );
    }

    /// A manifest whose key alone is not its directory's name (another
    /// key, or a path) takes the directory's name as its key: its writes
    /// go there and nowhere else.
    #[test]
    fn a_manifest_under_another_key_takes_its_directory_s() {
        let store = store("adopted");
        let m = manifest("ab12", 1);
        store.write(&m).unwrap();
        let path = store.dir(&m).join(MANIFEST);
        let read = |key: &str| {
            let mut json = serde_json::to_value(&m).unwrap();
            json["key"] = key.into();
            std::fs::write(&path, json.to_string()).unwrap();
            store.find("ab12").map(|m| m.key)
        };
        assert_eq!(
            [read("cd34"), read("/tmp/elsewhere")],
            [Some("ab12".to_owned()), Some("ab12".to_owned())]
        );
    }

    /// The key 0.14.0's film `m` has now, and its directory then.
    fn migrated(store: &Store, m: &Manifest) -> (String, PathBuf) {
        let key = key_of(
            sk().as_str(),
            EntryKind::Film,
            &id(),
            &DownloadSource::Original,
            &DownloadTracks::All,
        );
        let old = store
            .user_dir(sk().as_str(), &m.user_id)
            .join("film")
            .join(&m.key);
        (key, old)
    }

    /// A migration cut short after its rename, before 0.20.3 wrote the
    /// new key: the old key in the new place. The download is found
    /// under the new key, not hidden for ever.
    #[test]
    fn a_migration_cut_short_after_its_rename_is_found() {
        let store = store("migrate-cut-renamed");
        let mut m = manifest("bbbb", 1);
        let (key, _) = migrated(&store, &m);
        let to = store.files_dir(sk().as_str()).join("film").join(&key);
        std::fs::create_dir_all(&to).unwrap();
        m.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
            "local:0f3a",
        ))];
        std::fs::write(to.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        store.migrate();
        assert_eq!(
            store.find(&key).map(|m| (m.key, m.holds)),
            Some((key, m.holds))
        );
    }

    /// A migration cut short with the new key written at the old place,
    /// before the rename: the next start moves it on.
    #[test]
    fn a_migration_cut_short_before_its_rename_moves_on() {
        let store = store("migrate-cut-written");
        let mut m = manifest("bbbb", 1);
        let (key, old) = migrated(&store, &m);
        m.key.clone_from(&key);
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        store.migrate();
        assert_eq!(
            (store.find(&key).map(|m| m.key), old.exists()),
            (Some(key), false)
        );
    }

    /// A merge cut short with the other copy moved aside and the merged
    /// one not yet moved in: the next start moves it in, with both
    /// profiles' holds, and the copy aside is swept.
    #[test]
    fn a_merge_cut_short_between_its_renames_keeps_both_holds() {
        let store = store("migrate-cut-merge");
        let mut m = manifest("bbbb", 1);
        let (key, old) = migrated(&store, &m);
        m.key.clone_from(&key);
        m.holds = vec![
            Hold::download(&spoolframe_protocol::UserId::from("local:0f3a")),
            Hold::download(&spoolframe_protocol::UserId::from("local:bob")),
        ];
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(MANIFEST), serde_json::to_vec(&m).unwrap()).unwrap();
        let aside = tombstone(&store.files_dir(sk().as_str()).join("film").join(&key));
        std::fs::create_dir_all(&aside).unwrap();
        store.migrate();
        store.sweep();
        assert_eq!(
            (store.find(&key).map(|m| m.holds), aside.exists()),
            (Some(m.holds), false)
        );
    }

    /// Two 0.14.0 entries of one file merge into the one further along;
    /// when that write fails, the other is not deleted first: its holds
    /// and watch are still there to merge at the next start.
    #[test]
    #[cfg(unix)]
    fn a_merge_that_cannot_be_written_deletes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let store = store("migrate-unwritable");
        // Bob's 0.14.0 entry, not finished.
        let mut old = manifest("bbbb", 1);
        old.user_id = "local:bob".into();
        old.holds = vec![Hold::download(&spoolframe_protocol::UserId::from(
            "local:bob",
        ))];
        let old_dir = store
            .user_dir(
                sk().as_str(),
                &spoolframe_protocol::UserId::from("local:bob"),
            )
            .join("film")
            .join("bbbb");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join(MANIFEST), serde_json::to_vec(&old).unwrap()).unwrap();
        // Alice's, at the new layout already, finished: further along.
        let mut there = manifest(
            &key_of(
                sk().as_str(),
                EntryKind::Film,
                &id(),
                &DownloadSource::Original,
                &DownloadTracks::All,
            ),
            1,
        );
        there.phase = DownloadPhase::Done;
        store.write(&there).unwrap();
        let to = store.dir(&there);
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Where permissions do not stop a write (root), there is no
        // failure to see.
        let writable = std::fs::write(to.join("probe"), b"").is_ok();
        store.migrate();
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            return;
        }
        assert_eq!(
            read_manifest(&old_dir.join(MANIFEST))
                .unwrap()
                .map(|m| m.holds),
            Some(vec![Hold::download(&spoolframe_protocol::UserId::from(
                "local:bob"
            ))])
        );
    }

    /// Set `path`'s time, and its entries', to `age` ago.
    fn age(path: &Path, age: std::time::Duration) {
        let then = std::time::SystemTime::now() - age;
        for entry in std::fs::read_dir(path).unwrap() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_modified(then).unwrap();
        }
        std::fs::File::open(path)
            .unwrap()
            .set_modified(then)
            .unwrap();
    }

    /// Another client's directory of listening parts (another process's,
    /// its lock of an older SDK there and free) written to an hour ago is
    /// a client's still open, and a sweep leaves it; one untouched for
    /// two days, and an older SDK's loose parts, go.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_sweep_leaves_a_live_client_s_parts_and_takes_a_stale_one_s() {
        let mine = store("listening-sweep");
        let root = mine.root().join(LISTENING_PARTS);
        let live = root.join("1-live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join(".lock"), b"").unwrap();
        std::fs::write(live.join("track.part"), b"live").unwrap();
        age(&live, std::time::Duration::from_secs(60 * 60));
        let stale = root.join("2-stale");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("track.part"), b"gone").unwrap();
        age(&stale, 2 * STALE_PARTS);
        let loose = root.join("old.part");
        std::fs::write(&loose, b"old").unwrap();
        mine.sweep_listening().unwrap();
        assert_eq!(
            (
                live.join("track.part").exists(),
                stale.exists(),
                loose.exists()
            ),
            (true, false, false)
        );
    }

    /// This process's own directory is never swept by it, however long
    /// untouched (a track paused for days); one another client swept is
    /// made again at the next track.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_process_never_sweeps_its_own_listening_parts() {
        let mine = store("listening-own");
        let parts = mine.listening_parts().await.unwrap();
        std::fs::write(parts.join("track.part"), b"paused").unwrap();
        age(&parts, 2 * STALE_PARTS);
        Store::new(mine.root().to_path_buf())
            .sweep_listening()
            .unwrap();
        let kept = parts.join("track.part").exists();
        std::fs::remove_dir_all(&parts).unwrap();
        let again = mine.listening_parts().await.unwrap();
        assert_eq!((kept, again == parts, again.is_dir()), (true, true, true));
    }

    /// What the downloads take is every file's bytes, however deep.
    #[test]
    fn the_space_used_counts_every_file() {
        let store = store("used");
        let m = manifest("ab12", 1);
        store.write(&m).unwrap();
        let manifest_len = std::fs::metadata(store.dir(&m).join(MANIFEST))
            .unwrap()
            .len();
        std::fs::write(store.dir(&m).join("media.mkv"), vec![0u8; 1000]).unwrap();
        assert_eq!(store.used(), manifest_len + 1000);
    }

    #[tokio::test]
    async fn a_file_s_sha256_is_its_hex_digest() {
        let store = store("sha");
        std::fs::create_dir_all(store.root()).unwrap();
        let path = store.root().join("f");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).await.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
