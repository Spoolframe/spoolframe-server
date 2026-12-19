//! Stand-ins the unit tests and the integration tests (`tests/it`) share:
//! a fake catalog with a fixed tree, and a stand-in ffprobe answering with
//! recorded output. Built for `cfg(test)` and for the `test-support`
//! feature, which only the crate's own dev-dependency turns on; a release
//! build never has it.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use spoolframe_catalog::{
    Catalog, CatalogError, Found, FoundGroup, Image, ItemPage, ItemWithChildren, Page, Reach,
    SearchQuery,
};
use spoolframe_protocol::codec::MAX_FRAME;
use spoolframe_types::{
    Album, Artist, ArtworkId, CalendarDate, CastMember, Episode, Item, Library, LibraryId,
    LibraryKind, Marker, MarkerKind, MediaId, MediaKind, Movie, Namespace, PersonId, PersonRole,
    PlaybackState, SearchKind, Season, Show, Track,
};

/// The RPC request frames read as an `RpcRequest`, by every server in the
/// process: a count only a test run alone can read as its own.
pub static RPC_REQUEST_DECODES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The fake catalog's one image.
pub const POSTER: &str = "/library/metadata/1/thumb/1";

/// The fake catalog's one backdrop, with one face in it. Served, but on
/// no item: nothing but a test asks for it.
pub const BACKDROP: &str = "/library/metadata/1/art/1";

pub fn poster() -> ArtworkId {
    ArtworkId::new(Namespace::Plex, POSTER).unwrap()
}

/// A search for this finds a movie whose title alone is over a frame: a
/// reply that cannot be sent.
pub const A_TITLE_OVER_A_FRAME: &str = "a title over a frame";

/// What finds the show's "heist episodes", episodes 12 and 15: the
/// stand-in for "every heist episode of Brooklyn Nine-Nine" (PX-42).
pub const HEIST: &str = "heist";

/// One library holding one movie, `plex:movie:1`.
#[derive(Debug)]
pub struct FakeCatalog {
    /// The movie's file, once a test writes it.
    media: PathBuf,
    /// What the catalog answers for keys items had before it was rebuilt.
    old_keys: Mutex<HashMap<MediaId, OldKey>>,
    /// Each `item` and `external_ids` call: the method and the id.
    calls: Mutex<Vec<(&'static str, MediaId)>>,
    /// Of those, the ones made in a read that takes no stale reply
    /// ([`crate::catalog::replies::fresh_only`]).
    fresh_calls: Mutex<Vec<(&'static str, MediaId)>>,
    /// Items taken out of the library: not found any more.
    removed: Mutex<Vec<MediaId>>,
    /// Items the library has not gained yet: not found, and not among
    /// their parent's children, until [`FakeCatalog::gain`].
    ungained: Mutex<Vec<MediaId>>,
    /// Items given a new key (a rebuild): the old key, and the new one.
    rekeyed: Mutex<Vec<(MediaId, MediaId)>>,
    /// Items still in the library whose file cannot be read.
    unreadable: Mutex<Vec<MediaId>>,
    /// Whether its music is a library of its own (PX-43): the artist,
    /// albums and tracks are items either way.
    music: Mutex<bool>,
    /// Whether its films, episodes and tracks have posters (PX-53).
    posters: Mutex<bool>,
    /// What its images say they are, when they are not images.
    bogus: Mutex<Option<String>>,
    /// Whether it cannot fetch an image, as a PMS that fails one.
    failing_images: Mutex<bool>,
    /// How many images it was asked for.
    artwork_asks: std::sync::atomic::AtomicUsize,
    /// Agents' ids an item has besides its `test://` one (PX-02:
    /// `imdb://tt…`).
    more_ids: Mutex<HashMap<MediaId, Vec<spoolframe_types::ExternalId>>>,
    /// Top-level items Movies lists after its film ([`FakeCatalog::list_too`]).
    listed_too: Mutex<Vec<Item>>,
    /// What a listing says of an item beyond its default facts
    /// ([`FakeCatalog::set_listed_facts`]).
    listed_facts: Mutex<HashMap<MediaId, spoolframe_catalog::Facts>>,
    /// Items moved to another library than their kind's.
    moved: Mutex<HashMap<MediaId, LibraryId>>,
    /// Whether it answers `items_with_files`, as a PMS does
    /// ([`FakeCatalog::answer_many`]).
    many: Mutex<bool>,
    /// What `item` and `recently_added` pass before they answer.
    gate: Mutex<Option<Arc<Gate>>>,
    /// What `recently_added` answers, when a test sets it; the movie
    /// otherwise.
    newest: Mutex<Option<Vec<Item>>>,
    /// Paired servers' items whose server is offline to this one
    /// ([`FakeCatalog::offline`]).
    offline: Mutex<Vec<MediaId>>,
    /// Whether a dial of an offline item's server never ends
    /// ([`FakeCatalog::stall_dials`]).
    stalled_dials: std::sync::atomic::AtomicBool,
}

/// Holds the catalog calls that pass it until `opens_at` are in flight
/// at once, and counts the most there were. Calls made together open it;
/// calls made one after another never do, so the first waits
/// [`Gate::WAIT`] and opens it for good. No answer depends on how long
/// anything took.
#[derive(Debug)]
pub struct Gate {
    opens_at: usize,
    in_flight: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
    open: tokio::sync::watch::Sender<bool>,
}

impl Gate {
    /// How long a call waits for the others before the gate opens anyway:
    /// only calls made one after another wait it, and only once.
    const WAIT: Duration = Duration::from_secs(5);

    pub fn new(opens_at: usize) -> Arc<Self> {
        Arc::new(Self {
            opens_at,
            in_flight: Default::default(),
            most: Default::default(),
            open: tokio::sync::watch::channel(false).0,
        })
    }

    /// The most calls that were in flight at once.
    pub fn most(&self) -> usize {
        self.most.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn pass(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.in_flight.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(now, SeqCst);
        if now >= self.opens_at {
            self.open.send_replace(true);
        }
        let mut open = self.open.subscribe();
        if tokio::time::timeout(Self::WAIT, open.wait_for(|o| *o))
            .await
            .is_err()
        {
            self.open.send_replace(true);
        }
        self.in_flight.fetch_sub(1, SeqCst);
    }
}

/// What a key holds after the catalog gave its item a new one. A key the
/// fake knows nothing of is not found.
#[derive(Debug, Clone)]
pub enum OldKey {
    /// Another item of the same kind, with these external ids.
    AnotherItem(Vec<spoolframe_types::ExternalId>),
    /// An item of another kind: `PlexCatalog` cannot read it as `item`,
    /// and has no `external_ids` for it.
    AnotherKind,
    /// The key is another catalog's.
    Foreign,
    /// The catalog cannot be asked.
    Unreachable,
}

impl FakeCatalog {
    /// The fake tree, with the movie's file at `media` (written or not)
    /// and each episode's next to it.
    pub fn new(media: PathBuf) -> Self {
        Self {
            media,
            old_keys: Mutex::default(),
            calls: Mutex::default(),
            fresh_calls: Mutex::default(),
            removed: Mutex::default(),
            ungained: Mutex::default(),
            rekeyed: Mutex::default(),
            unreadable: Mutex::default(),
            music: Mutex::default(),
            posters: Mutex::default(),
            bogus: Mutex::default(),
            failing_images: Mutex::default(),
            artwork_asks: std::sync::atomic::AtomicUsize::default(),
            more_ids: Mutex::default(),
            listed_too: Mutex::default(),
            listed_facts: Mutex::default(),
            moved: Mutex::default(),
            many: Mutex::default(),
            gate: Mutex::default(),
            newest: Mutex::default(),
            offline: Mutex::default(),
            stalled_dials: Default::default(),
        }
    }

    /// `recently_added` answers `items` from now on.
    pub fn set_newest(&self, items: Vec<Item>) {
        *self.newest.lock() = Some(items);
    }

    /// Hold each `item` and `recently_added` call at `gate` from now on.
    pub fn hold(&self, gate: Arc<Gate>) {
        *self.gate.lock() = Some(gate);
    }

    async fn pass_gate(&self) {
        let gate = self.gate.lock().clone();
        if let Some(gate) = gate {
            gate.pass().await;
        }
    }

    /// List `items` at the top of Movies too, after its film: a library
    /// that holds shows or artists as well, for a sync walk.
    pub fn list_too(&self, items: Vec<Item>) {
        *self.listed_too.lock() = items;
    }

    /// Item `id`'s listing says `facts` from now on.
    pub fn set_listed_facts(&self, id: &MediaId, facts: spoolframe_catalog::Facts) {
        self.listed_facts.lock().insert(id.clone(), facts);
    }

    /// Answer `items_with_files` from now on, as `item` answers each,
    /// every file readable: a PMS's batch. Without, every id is left to
    /// be asked alone.
    pub fn answer_many(&self) {
        *self.many.lock() = true;
    }

    /// Move item `id` to `library`, as an admin moves a file between a
    /// PMS's sections: the library it is in from now.
    pub fn move_to(&self, id: &MediaId, library: LibraryId) {
        self.moved.lock().insert(id.clone(), library);
    }

    /// Give item `id` these agents' ids too (`imdb://tt0078748`).
    pub fn give_ids(&self, id: &MediaId, ids: &[&str]) {
        self.more_ids
            .lock()
            .insert(id.clone(), ids.iter().map(|s| (*s).into()).collect());
    }

    fn ids_of(&self, item: &Item) -> Vec<spoolframe_types::ExternalId> {
        let mut ids = external_ids(item);
        if let Some(more) = self.more_ids.lock().get(item.id()) {
            ids.extend(more.iter().cloned());
        }
        ids
    }

    /// Give each film, episode and track a poster, as a PMS does: a
    /// film's own, an episode's season's, a track's album's, each at
    /// [`poster_of`] and served as a picture of its own colour
    /// ([`poster_color`]). Without, items have none (PX-53).
    pub fn show_posters(&self) {
        *self.posters.lock() = true;
    }

    /// Serve every image as a page of HTML that says it is
    /// `content_type`: what a paired server's cache refuses (L7).
    pub fn bogus_images(&self, content_type: &str) {
        *self.bogus.lock() = Some(content_type.to_owned());
    }

    /// Fail every image from now, as a PMS that cannot fetch one (a
    /// redirect it is not followed to): a backend error.
    pub fn fail_images(&self) {
        *self.failing_images.lock() = true;
    }

    /// How many images it was asked for, failed or not.
    pub fn artwork_asks(&self) -> usize {
        self.artwork_asks.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Serve its music as a second library, `plex:library:2`, holding
    /// [`artist`]: what makes Liked and All listed (PX-43).
    pub fn serve_music(&self) {
        *self.music.lock() = true;
    }

    /// Start without `id`, as a library that gains it later does: it is
    /// neither found nor its parent's child until [`FakeCatalog::gain`].
    pub fn not_yet(&self, id: &MediaId) {
        self.ungained.lock().push(id.clone());
    }

    /// The library gains `id`, held back by [`FakeCatalog::not_yet`].
    pub fn gain(&self, id: &MediaId) {
        self.ungained.lock().retain(|u| u != id);
    }

    /// Take `id` out of the library: it is not found from now on, under
    /// any key.
    pub fn remove(&self, id: &MediaId) {
        self.removed.lock().push(id.clone());
    }

    /// Whether `id` was moved ([`FakeCatalog::move_to`]) to a library
    /// the request this runs in may not see: not served it, nor found
    /// for it by its external ids, as a view without that section.
    fn hidden_here(&self, id: &MediaId) -> bool {
        use crate::catalog::scope::{Seen, seen_now};
        match seen_now() {
            Seen::Everything => false,
            Seen::Nothing => true,
            Seen::Without(hidden) => self
                .moved
                .lock()
                .get(id)
                .is_some_and(|library| hidden.contains(library)),
        }
    }

    /// Whether image `id` is of an item ([`poster_of`] its key) moved to
    /// a library the request this runs in may not see: not served, as a
    /// Plex view without that section authorizes it.
    fn artwork_hidden_here(&self, id: &ArtworkId) -> bool {
        let Some(key) = id
            .key()
            .strip_prefix("/library/metadata/")
            .and_then(|rest| rest.split('/').next())
        else {
            return false;
        };
        let moved: Vec<MediaId> = self
            .moved
            .lock()
            .keys()
            .filter(|item| item.key() == key)
            .cloned()
            .collect();
        moved.iter().any(|item| self.hidden_here(item))
    }

    /// Give `id` the key `key`, as a rebuilt library does: the old key is
    /// not found, the new one holds the item, and its external ids find
    /// it there.
    pub fn rekey(&self, id: &MediaId, key: &str) -> MediaId {
        let new = MediaId::new(id.namespace(), id.kind(), key).unwrap();
        self.rekeyed.lock().push((id.clone(), new.clone()));
        new
    }

    /// Make `id`, a paired server's copy, one whose server is offline to
    /// this one: [`Catalog::item_kept`] and [`Catalog::item_to_play`] say
    /// so, and the latter, a dial of that server for the play, is a call
    /// counted as `item_to_play` ([`FakeCatalog::take_calls`]).
    pub fn offline(&self, id: &MediaId) {
        self.offline.lock().push(id.clone());
    }

    /// Make each dial of an offline item's server never end: only its
    /// caller's wait ends it.
    pub fn stall_dials(&self) {
        self.stalled_dials
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make `id`'s file unreadable: a drive offline, a file moved. The item
    /// stays in the library.
    pub fn unreadable(&self, id: &MediaId) {
        self.unreadable.lock().push(id.clone());
    }

    /// What the fake's tree has under `id` now, with its children: none
    /// for a removed item or a key given away, the item for its new key.
    fn current(&self, id: &MediaId) -> Option<(Item, Vec<Item>)> {
        // A paired server's copy ([`FED_ORIGIN`]) of an item of the tree,
        // as the composite's cache would serve it (P8-03).
        if let Some((origin, remote)) = id.remote() {
            if origin.as_str() != FED_ORIGIN || self.removed.lock().contains(id) {
                return None;
            }
            return self
                .current(&remote)
                .map(|(item, children)| (with_id(item, id), children));
        }
        if self.removed.lock().contains(id)
            || self.ungained.lock().contains(id)
            || self.rekeyed.lock().iter().any(|(old, _)| old == id)
        {
            return None;
        }
        let ungained = self.ungained.lock().clone();
        let gained = |(item, mut children): (Item, Vec<Item>)| {
            children.retain(|c| !ungained.contains(c.id()));
            (item, children)
        };
        let old = self
            .rekeyed
            .lock()
            .iter()
            .find(|(_, new)| new == id)
            .map(|(old, _)| old.clone());
        match old {
            Some(old) => tree()
                .into_iter()
                .find(|(item, _)| *item.id() == old)
                .map(|(item, children)| (with_id(item, id), children))
                .map(gained),
            None => tree()
                .into_iter()
                .find(|(item, _)| item.id() == id)
                .map(gained),
        }
    }

    pub fn set_old_key(&self, id: &MediaId, holds: OldKey) {
        self.old_keys.lock().insert(id.clone(), holds);
    }

    pub fn forget_old_key(&self, id: &MediaId) {
        self.old_keys.lock().remove(id);
    }

    /// The `item`, `details`, `external_ids` and `media_path` calls since
    /// the last time, by method.
    pub fn take_calls(&self, id: &MediaId) -> Vec<&'static str> {
        let mut calls = self.calls.lock();
        let about = calls.iter().filter(|(_, i)| i == id).map(|(m, _)| *m);
        let about = about.collect();
        calls.clear();
        about
    }

    /// Every `item`, `details`, `external_ids` and `media_path` call
    /// since the last time, with the id it was about.
    pub fn take_every_call(&self) -> Vec<(&'static str, MediaId)> {
        std::mem::take(&mut *self.calls.lock())
    }

    /// How many episodes or tracks a show or an artist has now, as a
    /// PMS's listing says (`leafCount`): one gained or removed changes
    /// it. `None` for a film.
    fn leaves_under(&self, id: &MediaId) -> Option<u32> {
        fn count(fake: &FakeCatalog, id: &MediaId) -> u32 {
            match fake.current(id) {
                Some((Item::Episode(_) | Item::Track(_), _)) => 1,
                Some((_, children)) => children.iter().map(|c| count(fake, c.id())).sum(),
                None => 0,
            }
        }
        matches!(id.kind(), MediaKind::Show | MediaKind::Artist).then(|| count(self, id))
    }

    fn called(&self, method: &'static str, id: &MediaId) {
        self.calls.lock().push((method, id.clone()));
        if crate::catalog::replies::fresh_only_now() {
            self.fresh_calls.lock().push((method, id.clone()));
        }
    }

    /// The calls made fresh only since the last time
    /// ([`crate::catalog::replies::fresh_only`]).
    pub fn take_fresh_calls(&self) -> Vec<(&'static str, MediaId)> {
        std::mem::take(&mut *self.fresh_calls.lock())
    }

    fn old_key(&self, id: &MediaId) -> Option<OldKey> {
        self.old_keys.lock().get(id).cloned()
    }

    fn unreachable() -> CatalogError {
        CatalogError::Unreachable {
            url: "http://fake".into(),
            call: "GET /library/metadata".into(),
            source: "connection refused".into(),
        }
    }
}

/// The external ids of an item of the fake's tree; a paired server's
/// copy has its own's.
fn external_ids(item: &Item) -> Vec<spoolframe_types::ExternalId> {
    let first = movie();
    let of = if item.id() == second_copy().id() {
        &first
    } else {
        item
    };
    let key = match of.id().remote() {
        Some((_, remote)) => remote.key().to_owned(),
        None => of.id().key().to_owned(),
    };
    vec![format!("test://{key}").into()]
}

/// The paired server whose copies of the tree's items the fake serves
/// (P8-03): `fed:` ids of any other origin are not found.
pub const FED_ORIGIN: &str = "aaaaaaaaaaaaaaaa";

/// The film as the paired server [`FED_ORIGIN`] shares it: the same title,
/// its external ids the film's own.
pub fn fed_copy() -> Item {
    with_id(
        movie(),
        &MediaId::federated(&FED_ORIGIN.parse().unwrap(), movie().id()),
    )
}

/// `item` under the key of `id`.
fn with_id(item: Item, id: &MediaId) -> Item {
    let id = id.clone();
    match item {
        Item::Movie(m) => Item::Movie(Movie { id, ..m }),
        Item::Show(s) => Item::Show(Show { id, ..s }),
        Item::Season(s) => Item::Season(Season { id, ..s }),
        Item::Episode(e) => Item::Episode(Episode { id, ..e }),
        Item::Artist(a) => Item::Artist(Artist { id, ..a }),
        Item::Album(a) => Item::Album(Album { id, ..a }),
        Item::Track(t) => Item::Track(Track { id, ..t }),
    }
}

pub fn movie() -> Item {
    Item::Movie(Movie {
        merge: Default::default(),
        id: MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
        title: "Alien".into(),
        year: Some(1979),
        release_date: CalendarDate::new(1979, 5, 25),
        summary: None,
        content_rating: None,
        duration: Some(Duration::from_secs(7020)),
        cast: vec![
            CastMember {
                id: PersonId::new(Namespace::Plex, "actor-13434").unwrap(),
                name: "Sigourney Weaver".into(),
                role: PersonRole::Actor,
                character: Some("Ripley".into()),
                photo: None,
            },
            CastMember {
                id: PersonId::new(Namespace::Plex, "director-20469").unwrap(),
                name: "Ridley Scott".into(),
                role: PersonRole::Director,
                character: None,
                photo: None,
            },
        ],
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

/// The same film in a second library, `plex:movie:2`: its own key, and
/// the first copy's external ids.
pub fn second_copy() -> Item {
    Item::Movie(Movie {
        merge: Default::default(),
        id: MediaId::new(Namespace::Plex, MediaKind::Movie, "2").unwrap(),
        title: "Alien (4K)".into(),
        year: Some(1979),
        release_date: None,
        summary: None,
        content_rating: None,
        duration: Some(Duration::from_secs(7020)),
        cast: Vec::new(),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

fn media(kind: MediaKind, key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, kind, key).unwrap()
}

/// A show, `plex:show:10`: specials (season 0, episode 21), season 1
/// (episodes 12 and 13) and season 2 (episode 15).
pub fn show() -> Item {
    Item::Show(Show {
        merge: Default::default(),
        id: media(MediaKind::Show, "10"),
        title: "The Expanse".into(),
        year: Some(2015),
        summary: None,
        content_rating: None,
        season_count: None,
        genres: Vec::new(),
        last_aired: CalendarDate::new(2022, 4, 8),
        cast: Vec::new(),
        artwork: Vec::new(),
    })
}

fn season(key: &str, number: u32) -> Item {
    Item::Season(Season {
        id: media(MediaKind::Season, key),
        show_id: media(MediaKind::Show, "10"),
        show_title: Some("The Expanse".into()),
        season: number,
        title: format!("Season {number}"),
        artwork: Vec::new(),
    })
}

/// Episode `key`: number `episode` of season `season` (`season_key`).
pub fn episode(key: &str, season_key: &str, season: u32, episode: u32) -> Item {
    Item::Episode(Episode {
        merge: Default::default(),
        id: media(MediaKind::Episode, key),
        show_id: media(MediaKind::Show, "10"),
        show_title: Some("The Expanse".into()),
        season_id: media(MediaKind::Season, season_key),
        season,
        episode,
        title: format!("S{season}E{episode}"),
        summary: None,
        content_rating: None,
        year: Some(2015),
        air_date: CalendarDate::new(2015, 11, 23),
        duration: Some(Duration::from_secs(2640)),
        cast: Vec::new(),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

/// An artist, `plex:artist:30`, with two albums: `plex:album:31`
/// (2001: tracks 33 and 32, listed in that order, numbered 1 and 2) and
/// `plex:album:34` (1997: track 35).
pub fn artist() -> Item {
    Item::Artist(Artist {
        merge: Default::default(),
        id: media(MediaKind::Artist, "30"),
        name: "Daft Punk".into(),
        summary: None,
        artwork: Vec::new(),
    })
}

pub fn album(key: &str) -> Item {
    let (title, year) = if key == "31" {
        ("Discovery", 2001)
    } else {
        ("Homework", 1997)
    };
    Item::Album(Album {
        merge: Default::default(),
        id: media(MediaKind::Album, key),
        artist_id: media(MediaKind::Artist, "30"),
        artist_name: Some("Daft Punk".into()),
        title: title.into(),
        year: Some(year),
        track_count: None,
        artwork: Vec::new(),
    })
}

/// Track `key`, number `number` of album `album`.
pub fn track(key: &str, album: &str, number: u32) -> Item {
    Item::Track(Track {
        merge: Default::default(),
        id: media(MediaKind::Track, key),
        album_id: media(MediaKind::Album, album),
        artist_id: media(MediaKind::Artist, "30"),
        artist_name: Some("Daft Punk".into()),
        album_title: None,
        title: format!("Track {key}"),
        track: Some(number),
        disc: Some(1),
        album_track_count: None,
        codec: None,
        bit_depth: None,
        sample_rate: None,
        duration: Some(Duration::from_secs(240)),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

/// The markers of episode 15, the only item that has any: an intro, and
/// credits that run to the end, starting after the point P1-14's rule
/// calls the episode watched at (39:00 of its 44:00).
pub fn markers() -> Vec<Marker> {
    vec![
        Marker {
            kind: MarkerKind::Intro,
            start: std::time::Duration::from_millis(30_000),
            end: std::time::Duration::from_millis(90_000),
            to_end: false,
        },
        Marker {
            kind: MarkerKind::Credits,
            start: std::time::Duration::from_millis(2_400_000),
            end: std::time::Duration::from_millis(2_640_001),
            to_end: true,
        },
    ]
}

/// Every item the fake catalog has, with its children.
fn tree() -> Vec<(Item, Vec<Item>)> {
    vec![
        (movie(), Vec::new()),
        (second_copy(), Vec::new()),
        (
            show(),
            vec![season("20", 0), season("11", 1), season("14", 2)],
        ),
        (season("20", 0), vec![episode("21", "20", 0, 1)]),
        (
            season("11", 1),
            vec![episode("12", "11", 1, 1), episode("13", "11", 1, 2)],
        ),
        (season("14", 2), vec![episode("15", "14", 2, 1)]),
        (episode("21", "20", 0, 1), Vec::new()),
        (episode("12", "11", 1, 1), Vec::new()),
        (episode("13", "11", 1, 2), Vec::new()),
        (episode("15", "14", 2, 1), Vec::new()),
        (artist(), vec![album("31"), album("34")]),
        (
            album("31"),
            vec![track("33", "31", 2), track("32", "31", 1)],
        ),
        (album("34"), vec![track("35", "34", 1)]),
        (track("32", "31", 1), Vec::new()),
        (track("33", "31", 2), Vec::new()),
        (track("35", "34", 1), Vec::new()),
    ]
}

pub fn library() -> Library {
    Library {
        id: LibraryId::new(Namespace::Plex, "1").unwrap(),
        title: "Movies".into(),
        kind: LibraryKind::Movies,
        server: None,
        sources: Vec::new(),
    }
}

/// The music library [`FakeCatalog::serve_music`] adds.
pub fn music_library() -> Library {
    Library {
        id: LibraryId::new(Namespace::Plex, "2").unwrap(),
        title: "Music".into(),
        kind: LibraryKind::Music,
        server: None,
        sources: Vec::new(),
    }
}

#[async_trait]
impl Catalog for FakeCatalog {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        if *self.music.lock() {
            return Ok(vec![library(), music_library()]);
        }
        Ok(vec![library()])
    }

    /// Movies' film, or Music's artist: as a listing has them, with
    /// their posters while there are any, and not once removed.
    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        let listed = if library.key() == "2" && *self.music.lock() {
            artist()
        } else if library.key() == "1" {
            movie()
        } else {
            return Err(CatalogError::NotFound(library.to_string()));
        };
        let mut listed: Vec<Item> = self
            .current(listed.id())
            .map(|(item, _)| item)
            .into_iter()
            .collect();
        if library.key() == "1" {
            listed.extend(self.listed_too.lock().iter().cloned());
        }
        if *self.posters.lock() {
            listed.iter_mut().for_each(with_poster);
        }
        let total = listed.len() as u32;
        let items = if page.offset == 0 && page.limit > 0 {
            listed
        } else {
            Vec::new()
        };
        Ok(ItemPage::whole(items, total))
    }

    /// [`Catalog::items`], with what [`FakeCatalog::set_listed_facts`]
    /// gave each item's listing.
    async fn items_with_facts(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(ItemPage, Vec<spoolframe_catalog::Facts>), CatalogError> {
        let page = self.items(library, page).await?;
        let listed = self.listed_facts.lock().clone();
        let facts = page
            .items
            .iter()
            .map(|item| {
                listed
                    .get(item.id())
                    .cloned()
                    .unwrap_or_else(|| spoolframe_catalog::Facts {
                        leaves: self.leaves_under(item.id()),
                        ..spoolframe_catalog::Facts::default()
                    })
            })
            .collect();
        Ok((page, facts))
    }

    /// Movies is sorted by title or by when the user last watched it, and
    /// filtered by their watch state, which the server applies, as it
    /// does Plex's; Music only by title.
    async fn browsing(
        &self,
        library: &Library,
    ) -> Result<spoolframe_catalog::Browsing, CatalogError> {
        use spoolframe_types::{FilterPart, SortKey};
        if library.id.key() != "1" {
            return Ok(spoolframe_catalog::Browsing::plain());
        }
        Ok(spoolframe_catalog::Browsing {
            sorts: vec![SortKey::Title, SortKey::LastPlayed],
            filters: vec![FilterPart::Watched],
            dynamic_ranges: Vec::new(),
            watch: spoolframe_catalog::WatchParts::ByServer,
        })
    }

    async fn item_kept(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        let found = self.item(id).await?;
        if self.offline.lock().contains(id) {
            return Ok((found, Reach::Offline));
        }
        Ok((found, Reach::Here))
    }

    async fn item_to_play(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        if self.offline.lock().contains(id) {
            self.called("item_to_play", id);
            if self.stalled_dials.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        }
        self.item_kept(id).await
    }

    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        self.called("item", id);
        self.pass_gate().await;
        match self.old_key(id) {
            Some(OldKey::AnotherItem(external_ids)) => {
                let Item::Movie(movie) = movie() else {
                    unreachable!()
                };
                return Ok(ItemWithChildren {
                    item: Item::Movie(Movie {
                        id: id.clone(),
                        title: "Aliens".into(),
                        content_rating: None,
                        // As Plex lists an item's stable ids with it.
                        merge: spoolframe_types::MergeFacts {
                            external_ids: external_ids.clone(),
                            ..movie.merge
                        },
                        ..movie
                    }),
                    children: Vec::new(),
                    external_ids,
                    markers: Vec::new(),
                });
            }
            Some(OldKey::AnotherKind) => {
                return Err(CatalogError::Backend {
                    url: "http://fake".into(),
                    call: "GET /library/metadata".into(),
                    item: Some(id.to_string()),
                    message: format!("the PMS returned another kind, not {id}"),
                });
            }
            Some(OldKey::Foreign) => return Err(CatalogError::ForeignId(id.to_string())),
            Some(OldKey::Unreachable) => return Err(Self::unreachable()),
            None => {}
        }
        if self.hidden_here(id) {
            return Err(CatalogError::NotServed(id.to_string()));
        }
        let posters = *self.posters.lock();
        self.current(id)
            .map(|(mut item, children)| {
                if posters {
                    with_poster(&mut item);
                }
                let markers = if id.key() == "15" {
                    markers()
                } else {
                    Vec::new()
                };
                ItemWithChildren {
                    external_ids: self.ids_of(&item),
                    item,
                    children,
                    markers,
                }
            })
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))
    }

    /// A film's record says every genre and its range, beyond its
    /// listing: Horror and Science Fiction, in HDR.
    async fn details(
        &self,
        id: &MediaId,
    ) -> Result<(Vec<spoolframe_types::ExternalId>, spoolframe_catalog::Facts), CatalogError> {
        self.called("details", id);
        if self.old_key(id).is_some() {
            return Ok((
                self.external_ids(id).await?,
                spoolframe_catalog::Facts::default(),
            ));
        }
        let (item, _) = self
            .current(id)
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))?;
        let facts = match item {
            Item::Movie(_) => spoolframe_catalog::Facts {
                genres: vec!["Horror".into(), "Science Fiction".into()],
                dynamic_range: Some(spoolframe_types::DynamicRange::Hdr),
                ..spoolframe_catalog::Facts::default()
            },
            _ => spoolframe_catalog::Facts::default(),
        };
        Ok((self.ids_of(&item), facts))
    }

    async fn external_ids(
        &self,
        id: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        self.called("external_ids", id);
        match self.old_key(id) {
            Some(OldKey::AnotherItem(external_ids)) => return Ok(external_ids),
            Some(OldKey::AnotherKind) => return Err(CatalogError::NotFound(id.to_string())),
            Some(OldKey::Foreign) => return Err(CatalogError::ForeignId(id.to_string())),
            Some(OldKey::Unreachable) => return Err(Self::unreachable()),
            None => {}
        }
        self.current(id)
            .map(|(item, _)| self.ids_of(&item))
            .ok_or_else(|| CatalogError::NotFound(id.to_string()))
    }

    async fn items_with_files(
        &self,
        ids: &[MediaId],
    ) -> HashMap<MediaId, spoolframe_catalog::ItemFile> {
        if !*self.many.lock() {
            return HashMap::new();
        }
        let mut found = HashMap::new();
        for id in ids {
            if let Ok(item) = self.item(id).await {
                let item = item.item;
                found.insert(
                    id.clone(),
                    spoolframe_catalog::ItemFile {
                        item,
                        readable: true,
                    },
                );
            }
        }
        found
    }

    /// An item of the tree with one of `ids`, under its key now.
    async fn find_external(
        &self,
        kind: MediaKind,
        ids: &[spoolframe_types::ExternalId],
    ) -> Result<Option<MediaId>, CatalogError> {
        let rekeyed = self.rekeyed.lock().clone();
        for (item, _) in tree() {
            if item.id().kind() != kind || !external_ids(&item).iter().any(|i| ids.contains(i)) {
                continue;
            }
            let now = rekeyed
                .iter()
                .find(|(old, _)| old == item.id())
                .map_or_else(|| item.id().clone(), |(_, new)| new.clone());
            if self.current(&now).is_some() && !self.hidden_here(&now) {
                return Ok(Some(now));
            }
        }
        Ok(None)
    }

    /// The films in Movies, the music in Music while it is served; the
    /// show is in no library. An item moved is in the library it was
    /// moved to.
    async fn library_of(&self, id: &MediaId) -> Result<Option<LibraryId>, CatalogError> {
        // As the live catalog does, it asks whose read this is: one that
        // names no one panics here too.
        if crate::catalog::scope::seen_now() == crate::catalog::scope::Seen::Nothing {
            return Err(CatalogError::NotSetUp);
        }
        if self.current(id).is_none() {
            return Err(CatalogError::NotFound(id.to_string()));
        }
        if let Some(moved) = self.moved.lock().get(id) {
            return Ok(Some(moved.clone()));
        }
        Ok(match id.kind() {
            MediaKind::Movie => Some(library().id),
            MediaKind::Artist | MediaKind::Album | MediaKind::Track if *self.music.lock() => {
                Some(music_library().id)
            }
            _ => None,
        })
    }

    /// The movie, for a part of "alien" or for [`A_TITLE_OVER_A_FRAME`];
    /// two episodes for [`HEIST`]; nothing else.
    async fn search(&self, query: &SearchQuery) -> Result<Found, CatalogError> {
        let text = query.text.to_lowercase();
        let found = if text == A_TITLE_OVER_A_FRAME {
            let Item::Movie(movie) = movie() else {
                unreachable!()
            };
            vec![Item::Movie(Movie {
                title: "a".repeat(MAX_FRAME as usize),
                content_rating: None,
                ..movie
            })]
        } else if "alien".contains(&text) && !text.is_empty() {
            vec![movie()]
        } else {
            Vec::new()
        };
        let episodes = if text == HEIST {
            vec![episode("12", "11", 1, 1), episode("15", "14", 2, 1)]
        } else {
            Vec::new()
        };
        let groups = query
            .kinds
            .iter()
            .map(|&kind| match kind {
                SearchKind::Movies => FoundGroup {
                    total: found.len() as u32,
                    items: found.clone(),
                    ..FoundGroup::empty(kind)
                },
                SearchKind::Episodes => FoundGroup {
                    total: episodes.len() as u32,
                    items: episodes.clone(),
                    ..FoundGroup::empty(kind)
                },
                _ => FoundGroup::empty(kind),
            })
            .collect();
        Ok(Found::of(groups))
    }

    /// The fake knows no people.
    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        Err(CatalogError::NotFound(id.to_string()))
    }

    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        self.called("media_path", id);
        // A paired server's copy has no file here, as the cache's has none.
        if id.namespace() == Namespace::Federated {
            return Err(CatalogError::NotServed(id.to_string()));
        }
        if self.removed.lock().contains(id) || self.rekeyed.lock().iter().any(|(old, _)| old == id)
        {
            return Err(CatalogError::NotFound(id.to_string()));
        }
        if self.unreadable.lock().contains(id) {
            return Err(CatalogError::MediaFileUnavailable(Box::new(
                spoolframe_catalog::UnavailableFile {
                    id: id.clone(),
                    reported: PathBuf::from("/media/offline"),
                    mapping: None,
                    local: PathBuf::from("/media/offline"),
                    reason: "no such file".into(),
                },
            )));
        }
        let path = if id == movie().id() {
            self.media.clone()
        } else {
            episode_media(&self.media, id)
        };
        if path.exists() {
            Ok(path)
        } else {
            Err(CatalogError::NotFound(id.to_string()))
        }
    }

    async fn recently_added(&self, _limit: u32) -> Result<Vec<Item>, CatalogError> {
        self.pass_gate().await;
        Ok(self.newest.lock().clone().unwrap_or_else(|| vec![movie()]))
    }

    /// A 400×200 PNG at the movie's poster path; nothing else.
    async fn authorize_artwork(
        &self,
        _id: &spoolframe_types::ArtworkId,
    ) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        self.artwork_asks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.artwork_hidden_here(id) {
            return Err(CatalogError::NotServed(id.to_string()));
        }
        if *self.failing_images.lock() {
            return Err(CatalogError::Backend {
                url: "the fake PMS".into(),
                call: format!("GET {}", id.key()),
                item: Some(id.to_string()),
                message: "unexpected HTTP 302 Found".into(),
            });
        }
        if let Some(content_type) = self.bogus.lock().clone() {
            return Ok(Image {
                bytes: b"<!doctype html><script>alert(1)</script>".to_vec(),
                content_type,
            });
        }
        if id.key() == BACKDROP {
            return Ok(Image {
                bytes: include_bytes!("../../spoolframe-server/tests/fixtures/astronaut-16x9.jpg")
                    .to_vec(),
                content_type: "image/jpeg".into(),
            });
        }
        let color = match (*self.posters.lock(), poster_color(id)) {
            (true, Some(color)) => color,
            _ if id.key() == POSTER => [10, 120, 200],
            _ => return Err(CatalogError::NotFound(id.to_string())),
        };
        let img = image::RgbImage::from_pixel(400, 200, image::Rgb(color));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        Ok(Image {
            bytes: out.into_inner(),
            content_type: "image/png".into(),
        })
    }
}

/// The poster of the item keyed `key`, with [`FakeCatalog::show_posters`].
pub fn poster_of(key: &str) -> ArtworkId {
    ArtworkId::new(Namespace::Plex, format!("/library/metadata/{key}/thumb/9")).unwrap()
}

/// The colour of a poster [`poster_of`] names: one of its own per key.
pub fn poster_color(id: &ArtworkId) -> Option<[u8; 3]> {
    let key: u32 = id
        .key()
        .strip_prefix("/library/metadata/")?
        .strip_suffix("/thumb/9")?
        .parse()
        .ok()?;
    let k = (key % 251) as u8;
    Some([k.wrapping_mul(37), k.wrapping_mul(91), k.wrapping_mul(53)])
}

/// `item` with its poster, as [`FakeCatalog::show_posters`] gives one.
fn with_poster(item: &mut Item) {
    let (artwork, key) = match item {
        Item::Movie(m) => (&mut m.artwork, m.id.key().to_owned()),
        Item::Episode(e) => (&mut e.artwork, e.season_id.key().to_owned()),
        Item::Track(t) => (&mut t.artwork, t.album_id.key().to_owned()),
        Item::Album(a) => (&mut a.artwork, a.id.key().to_owned()),
        _ => return,
    };
    artwork.push(spoolframe_types::Artwork {
        id: poster_of(&key),
        kind: spoolframe_types::ArtworkKind::Poster,
    });
}

/// Where an episode's file goes, next to the movie's. The stand-in ffprobe
/// describes it as Brooklyn Nine-Nine S07E01 (P1-20's fixture).
pub fn episode_media(movie: &Path, id: &MediaId) -> PathBuf {
    movie.with_file_name(format!("episode-{}.b99.mkv", id.key()))
}

/// Write episode `key`'s file next to the movie at `movie`; the stand-in
/// ffprobe describes it as B99 S07E01.
pub fn write_episode(movie: &Path, key: &str) {
    let id = MediaId::new(Namespace::Plex, MediaKind::Episode, key).unwrap();
    let path = episode_media(movie, &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"stand-in").unwrap();
}

/// A stand-in ffprobe in `dir/bin` answering with recorded output: the
/// SRT for `.srt` files, B99 S07E01 for an episode's file, and `fixture`
/// (a file in spoolframe-media's fixtures) for anything else.
pub fn fake_ffprobe(dir: &Path, fixture: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../spoolframe-media/tests/fixtures");
    let script = dir.join("bin").join("ffprobe");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    write_script(
        &script,
        &format!(
            "#!/bin/sh\nfor path; do :; done\ncase \"$path\" in *.srt) cat '{}' ;; *.b99.mkv) cat '{}' ;; *) cat '{}' ;; esac\n",
            fixtures.join("external-srt.json").display(),
            fixtures.join("b99-s07e01.json").display(),
            fixtures.join(fixture).display(),
        ),
    );
    script
}

/// Writes an executable script. The text goes to a plain file first and
/// `install` makes the script from it, so this process never holds the
/// script open for writing: a child another test forks at that moment
/// would inherit the handle, and running the script would then fail with
/// "Text file busy" (ETXTBSY).
pub fn write_script(path: &Path, text: &str) {
    let source = path.with_extension("txt");
    std::fs::write(&source, text).unwrap();
    let status = std::process::Command::new("install")
        .args(["-m", "755"])
        .arg(&source)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "install {} failed", path.display());
}

/// Marks the copy of a test that [`alone`] runs.
pub const ALONE: &str = "SPOOLFRAME_TEST_ALONE";

/// Run `test`, a test of `module` (its `module_path!()`), again in a
/// process where no other test runs, and assert it passed there. `true`
/// in that copy, which runs the body; `false` here.
///
/// For a test that reads the log through a subscriber of its own:
/// tracing decides once per call site, for every thread, whether a line
/// there is wanted at all. While that subscriber is the only one, a call
/// site another test's thread reaches first is asked of that thread's
/// subscriber, which is none, and stays off for this thread too.
pub fn alone(module: &str, test: &str) -> bool {
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let (_, module) = module.split_once("::").expect("a module of the crate");
    let test = format!("{module}::{test}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{test} alone:\n{log}");
    assert!(log.contains("1 passed"), "{test} did not run:\n{log}");
    false
}

/// What the log gets, as text: a `MakeWriter` for a test's subscriber.
#[derive(Clone, Default)]
pub struct Captured(pub Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}
