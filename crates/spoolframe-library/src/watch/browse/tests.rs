//! A library sorted and filtered by the user's watch state, over a
//! catalog that leaves it to the server (as Plex does): the walk, the
//! filter and order by each user's own state, the pages, and the walk
//! kept and forgotten.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use spoolframe_catalog::{
    Browsing, Catalog, CatalogError, Found, Image, ItemPage, ItemQuery, ItemWithChildren, Listed,
    Page, SearchQuery, WatchParts,
};
use spoolframe_media::Prober;
use spoolframe_media::sandbox::Tool;
use spoolframe_types::{
    ArtworkId, FilterPart, Item, ItemFilter, ItemSort, Library, LibraryId, LibraryKind, MediaId,
    MediaKind, Movie, Namespace, PersonId, PlaybackState, Show, SortKey, WatchedState,
};

use super::super::{Watch, WatchRules};
use super::*;
use crate::principal::Principal;
use crate::store::Store;
use crate::store::watch::WatchUpdate;

/// A movie: its key, title, genre and year.
const FILMS: &[(&str, &str, &str, u16)] = &[
    ("1", "Alien", "Science Fiction", 1979),
    ("2", "Brazil", "Comedy", 1985),
    ("3", "Clue", "Comedy", 1985),
    ("4", "Dune", "Science Fiction", 2021),
    ("5", "Heat", "Drama", 1995),
    ("6", "Up", "Comedy", 2009),
];

/// A show: its key, title and how many episodes it has.
const SHOWS: &[(&str, &str, u32)] = &[
    ("10", "Andor", 3),
    ("20", "Bluey", 2),
    ("30", "Chernobyl", 1),
];

/// A catalog of one movie library (`plex:1`) and one TV library
/// (`plex:3`), sorted by title or year and filtered by genre in memory,
/// that leaves the watch state to the server.
#[derive(Default)]
struct Shelf {
    walks: AtomicUsize,
    /// While true, a walk, counted, waits: one under way, for a test.
    held: tokio::sync::watch::Sender<bool>,
}

fn movie_id(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Movie, key).unwrap()
}

fn show_id(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Show, key).unwrap()
}

fn episode_id(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key).unwrap()
}

fn movies() -> Library {
    Library {
        id: LibraryId::new(Namespace::Plex, "1").unwrap(),
        title: "Movies".into(),
        kind: LibraryKind::Movies,
        server: None,
        sources: Vec::new(),
    }
}

fn tv() -> Library {
    Library {
        id: LibraryId::new(Namespace::Plex, "3").unwrap(),
        title: "TV".into(),
        kind: LibraryKind::Shows,
        server: None,
        sources: Vec::new(),
    }
}

fn film(key: &str) -> Item {
    let (_, title, _, year) = FILMS.iter().find(|f| f.0 == key).unwrap();
    Item::Movie(Movie {
        merge: Default::default(),
        id: movie_id(key),
        title: (*title).into(),
        year: Some(*year),
        release_date: None,
        summary: None,
        content_rating: None,
        duration: None,
        cast: Vec::new(),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    })
}

fn series(key: &str) -> Item {
    let (_, title, _) = SHOWS.iter().find(|s| s.0 == key).unwrap();
    Item::Show(Show {
        merge: Default::default(),
        id: show_id(key),
        title: (*title).into(),
        year: None,
        summary: None,
        content_rating: None,
        season_count: None,
        genres: Vec::new(),
        last_aired: None,
        cast: Vec::new(),
        artwork: Vec::new(),
    })
}

impl Shelf {
    /// `query`'s items of `library`, in its order; panics at a watch
    /// state, which a catalog that leaves it to the server is never asked.
    fn listed(&self, library: &LibraryId, query: &ItemQuery) -> Vec<Listed> {
        assert!(
            !query.needs_viewer(),
            "asked for the watch state: {query:?}"
        );
        if library.key() == "3" {
            return SHOWS
                .iter()
                .map(|(key, _, leaves)| Listed {
                    id: show_id(key),
                    leaves: Some(*leaves),
                    sort: None,
                })
                .collect();
        }
        let mut films: Vec<_> = FILMS
            .iter()
            .filter(|(_, _, genre, _)| {
                query.filter.genres.is_empty()
                    || query
                        .filter
                        .genres
                        .iter()
                        .any(|g| g.eq_ignore_ascii_case(genre))
            })
            .collect();
        match query.sort.key {
            SortKey::Title => films.sort_by_key(|f| f.1),
            SortKey::Released => films.sort_by_key(|f| (f.3, f.1)),
            other => panic!("the shelf does not sort by {other:?}"),
        }
        if query.sort.descending {
            films.reverse();
        }
        films
            .into_iter()
            .map(|(key, ..)| Listed {
                id: movie_id(key),
                leaves: None,
                sort: None,
            })
            .collect()
    }
}

#[async_trait]
impl Catalog for Shelf {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        Ok(vec![movies(), tv()])
    }

    /// The plain order, as Plex lists a section without a sort: by key,
    /// not by title, so a test tells the two apart.
    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        let all: Vec<Item> = if library.key() == "3" {
            SHOWS.iter().map(|s| series(s.0)).collect()
        } else {
            FILMS.iter().rev().map(|f| film(f.0)).collect()
        };
        let total = all.len() as u32;
        Ok(ItemPage {
            items: all
                .into_iter()
                .skip(page.offset as usize)
                .take(page.limit as usize)
                .collect(),
            total,
            left_out: Vec::new(),
        })
    }

    async fn browsing(&self, library: &Library) -> Result<Browsing, CatalogError> {
        Ok(Browsing {
            sorts: vec![SortKey::Title, SortKey::Released, SortKey::LastPlayed],
            filters: if library.kind == LibraryKind::Movies {
                vec![FilterPart::Watched, FilterPart::Genres]
            } else {
                vec![FilterPart::Watched]
            },
            dynamic_ranges: Vec::new(),
            watch: WatchParts::ByServer,
        })
    }

    async fn query_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        let listed = self.listed(library, query);
        let total = listed.len() as u32;
        let ids: Vec<MediaId> = listed
            .into_iter()
            .skip(page.offset as usize)
            .take(page.limit as usize)
            .map(|l| l.id)
            .collect();
        Ok(ItemPage {
            items: self.items_by_id(&ids).await?,
            total,
            left_out: Vec::new(),
        })
    }

    async fn walk_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<spoolframe_catalog::Walk, CatalogError> {
        self.walks.fetch_add(1, Ordering::SeqCst);
        let _ = self.held.subscribe().wait_for(|held| !held).await;
        Ok(spoolframe_catalog::Walk::whole(self.listed(library, query)))
    }

    async fn items_by_id(&self, ids: &[MediaId]) -> Result<Vec<Item>, CatalogError> {
        Ok(ids
            .iter()
            .map(|id| match id.kind() {
                MediaKind::Show => series(id.key()),
                _ => film(id.key()),
            })
            .collect())
    }

    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        if id.kind() != MediaKind::Movie || !FILMS.iter().any(|f| f.0 == id.key()) {
            return Err(CatalogError::NotFound(id.to_string()));
        }
        Ok(ItemWithChildren {
            item: film(id.key()),
            children: Vec::new(),
            external_ids: Vec::new(),
            markers: Vec::new(),
        })
    }

    async fn external_ids(
        &self,
        _: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        Ok(Vec::new())
    }

    async fn search(&self, _: &SearchQuery) -> Result<Found, CatalogError> {
        Ok(Found::default())
    }

    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        Err(CatalogError::NotFound(id.to_string()))
    }

    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        Err(CatalogError::NotFound(id.to_string()))
    }

    async fn recently_added(&self, _: u32) -> Result<Vec<Item>, CatalogError> {
        Ok(Vec::new())
    }

    async fn authorize_artwork(&self, _: &ArtworkId) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        Err(CatalogError::NotFound(id.to_string()))
    }
}

struct Harness {
    // Declared first, so the store closes before its directory goes.
    watch: Arc<Watch>,
    store: Store,
    shelf: Arc<Shelf>,
    alice: Principal,
    bob: Principal,
    /// What changed in Plex, which the walks follow.
    changes: Arc<spoolframe_plex::Changes>,
    _dir: spoolframe_test_dir::TestDir,
}

async fn harness(test: &str) -> Harness {
    let dir = crate::store::test_helpers::state_dir(&format!("browse-{test}")).await;
    let store = Store::open(dir.as_ref())
        .await
        .unwrap()
        .with_clock(crate::clock::Clock::frozen());
    let shelf = Arc::new(Shelf::default());
    let prober = Arc::new(Prober::new(
        Tool::unconfined(dir.join("no-ffprobe")),
        Prober::DEFAULT_TIMEOUT,
    ));
    let changes = spoolframe_plex::Changes::new();
    let watch = Arc::new(
        Watch::new(store.clone(), shelf.clone(), prober, WatchRules::default())
            .following_plex(changes.clone()),
    );
    let mut users = Vec::new();
    for name in ["alice", "bob"] {
        let id = store
            .add_user(name, None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        users.push(Principal::LocalUser(id));
    }
    Harness {
        watch,
        store,
        shelf,
        changes,
        alice: users[0],
        bob: users[1],
        _dir: dir,
    }
}

/// A state, as of `at`.
#[derive(Clone, Copy)]
enum State {
    Watched,
    /// Ten minutes in.
    Started,
    /// Ten seconds in: not counted as started.
    Glanced,
}

impl Harness {
    async fn saw(
        &self,
        who: Principal,
        id: &MediaId,
        show: Option<&MediaId>,
        state: State,
        at: i64,
    ) {
        let show = show.cloned();
        let (position_ms, watched) = match state {
            State::Watched => (None, true),
            State::Started => (Some(600_000), false),
            State::Glanced => (Some(10_000), false),
        };
        self.store
            .save_watch_at(
                who,
                WatchUpdate {
                    media_id: id,
                    show_id: show.as_ref(),
                    external_ids: &[],
                    show_ids: &[],
                    position_ms,
                    duration_ms: Some(7_200_000),
                    watched,
                    unhide: false,
                },
                at,
            )
            .await
            .unwrap();
    }

    async fn page(
        &self,
        who: Principal,
        library: &Library,
        sort: Option<ItemSort>,
        filter: Option<ItemFilter>,
        page: Page,
    ) -> Result<(Vec<String>, u32), WatchError> {
        let got = self.watch.browse(who, library, sort, filter, page).await?;
        Ok((
            got.items.iter().map(|i| i.id().key().to_owned()).collect(),
            got.total,
        ))
    }

    async fn all(
        &self,
        who: Principal,
        library: &Library,
        sort: Option<ItemSort>,
        filter: Option<ItemFilter>,
    ) -> Vec<String> {
        let (keys, total) = self
            .page(
                who,
                library,
                sort,
                filter,
                Page {
                    offset: 0,
                    limit: 100,
                },
            )
            .await
            .unwrap();
        assert_eq!(total as usize, keys.len());
        keys
    }
}

fn watched(states: &[WatchedState]) -> Option<ItemFilter> {
    Some(ItemFilter {
        watched: states.to_vec(),
        ..ItemFilter::default()
    })
}

fn sort(key: SortKey, descending: bool) -> Option<ItemSort> {
    Some(ItemSort { key, descending })
}

/// Alice watched Alien, started Clue, glanced at Heat; Bob watched Up.
async fn alice_and_bob(h: &Harness) {
    h.saw(h.alice, &movie_id("1"), None, State::Watched, 100)
        .await;
    h.saw(h.alice, &movie_id("3"), None, State::Started, 300)
        .await;
    h.saw(h.alice, &movie_id("5"), None, State::Glanced, 200)
        .await;
    h.saw(h.bob, &movie_id("6"), None, State::Watched, 400)
        .await;
}

#[tokio::test]
async fn each_watch_state_is_the_user_s_own() {
    crate::catalog::scope::as_person(async move {
        let h = harness("own-state").await;
        alice_and_bob(&h).await;
        use WatchedState::*;
        assert_eq!(
            h.all(h.alice, &movies(), None, watched(&[Watched])).await,
            ["1"]
        );
        assert_eq!(
            h.all(h.alice, &movies(), None, watched(&[InProgress]))
                .await,
            ["3"]
        );
        // Heat, glanced at, is not started.
        assert_eq!(
            h.all(h.alice, &movies(), None, watched(&[Unwatched])).await,
            ["2", "4", "5", "6"]
        );
        assert_eq!(
            h.all(h.alice, &movies(), None, watched(&[Watched, InProgress]))
                .await,
            ["1", "3"]
        );
        // Bob's watched is not Alice's.
        assert_eq!(
            h.all(h.bob, &movies(), None, watched(&[Watched])).await,
            ["6"]
        );
        assert_eq!(
            h.all(h.bob, &movies(), None, watched(&[Unwatched])).await,
            ["1", "2", "3", "4", "5"]
        );
    })
    .await
}

#[tokio::test]
async fn last_played_puts_the_never_played_last_both_ways() {
    crate::catalog::scope::as_person(async move {
        let h = harness("last-played").await;
        alice_and_bob(&h).await;
        assert_eq!(
            h.all(h.alice, &movies(), sort(SortKey::LastPlayed, true), None)
                .await,
            ["3", "5", "1", "2", "4", "6"]
        );
        assert_eq!(
            h.all(h.alice, &movies(), sort(SortKey::LastPlayed, false), None)
                .await,
            ["1", "5", "3", "2", "4", "6"]
        );
        // Bob's plays order Bob's list.
        assert_eq!(
            h.all(h.bob, &movies(), sort(SortKey::LastPlayed, true), None)
                .await,
            ["6", "1", "2", "3", "4", "5"]
        );
    })
    .await
}

#[tokio::test]
async fn the_watch_state_combines_with_the_catalog_s_sort_and_filter() {
    crate::catalog::scope::as_person(async move {
        let h = harness("combined").await;
        alice_and_bob(&h).await;
        let unwatched_comedies = Some(ItemFilter {
            watched: vec![WatchedState::Unwatched],
            genres: vec!["comedy".into()],
            ..ItemFilter::default()
        });
        assert_eq!(
            h.all(
                h.alice,
                &movies(),
                sort(SortKey::Released, true),
                unwatched_comedies
            )
            .await,
            ["6", "2"]
        );
        let comedies = Some(ItemFilter {
            genres: vec!["Comedy".into()],
            ..ItemFilter::default()
        });
        assert_eq!(
            h.all(
                h.alice,
                &movies(),
                sort(SortKey::LastPlayed, true),
                comedies
            )
            .await,
            ["3", "2", "6"]
        );
    })
    .await
}

#[tokio::test]
async fn a_show_is_watched_when_every_episode_is() {
    crate::catalog::scope::as_person(async move {
        let h = harness("shows").await;
        let andor = show_id("10");
        let bluey = show_id("20");
        // Andor: two of three watched. Bluey: both. Chernobyl: none.
        h.saw(
            h.alice,
            &episode_id("11"),
            Some(&andor),
            State::Watched,
            100,
        )
        .await;
        h.saw(
            h.alice,
            &episode_id("12"),
            Some(&andor),
            State::Watched,
            500,
        )
        .await;
        h.saw(
            h.alice,
            &episode_id("21"),
            Some(&bluey),
            State::Watched,
            200,
        )
        .await;
        h.saw(
            h.alice,
            &episode_id("22"),
            Some(&bluey),
            State::Watched,
            300,
        )
        .await;
        use WatchedState::*;
        assert_eq!(
            h.all(h.alice, &tv(), None, watched(&[Watched])).await,
            ["20"]
        );
        assert_eq!(
            h.all(h.alice, &tv(), None, watched(&[InProgress])).await,
            ["10"]
        );
        assert_eq!(
            h.all(h.alice, &tv(), None, watched(&[Unwatched])).await,
            ["30"]
        );
        // By its latest episode: Andor at 500, Bluey at 300.
        assert_eq!(
            h.all(h.alice, &tv(), sort(SortKey::LastPlayed, true), None)
                .await,
            ["10", "20", "30"]
        );
        // Bob has seen none of it.
        assert_eq!(
            h.all(h.bob, &tv(), None, watched(&[Unwatched])).await,
            ["10", "20", "30"]
        );
    })
    .await
}

#[tokio::test]
async fn pages_with_ties_never_repeat_or_skip_and_walk_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("pages").await;
        // Three played at the same moment: ties, in title order.
        for key in ["4", "2", "6"] {
            h.saw(h.alice, &movie_id(key), None, State::Started, 100)
                .await;
        }
        let order = sort(SortKey::LastPlayed, true);
        let whole = h.all(h.alice, &movies(), order, None).await;
        assert_eq!(whole, ["2", "4", "6", "1", "3", "5"]);
        let walks = h.shelf.walks.load(Ordering::SeqCst);
        let mut paged = Vec::new();
        for offset in (0..6).step_by(4) {
            let (keys, total) = h
                .page(h.alice, &movies(), order, None, Page { offset, limit: 4 })
                .await
                .unwrap();
            assert_eq!(total, 6);
            paged.extend(keys);
        }
        assert_eq!(paged, whole);
        assert_eq!(
            h.shelf.walks.load(Ordering::SeqCst),
            walks,
            "the pages after the first use the walk kept"
        );
        let (past, total) = h
            .page(
                h.alice,
                &movies(),
                order,
                None,
                Page {
                    offset: 6,
                    limit: 4,
                },
            )
            .await
            .unwrap();
        assert_eq!((past.len(), total), (0, 6));
    })
    .await
}

/// P9-12: a walk kept for a person is kept under the sources hidden from
/// them then: once a source's sharing changes, the next page walks again
/// rather than serve ids from a walk made in the old scope.
#[tokio::test]
async fn a_walk_is_kept_apart_for_each_scope() {
    crate::catalog::scope::as_person(async move {
        let h = harness("walk-scope").await;
        let order = sort(SortKey::LastPlayed, true);
        let hidden: std::collections::BTreeSet<spoolframe_types::LibraryId> =
            ["plex:2".parse().unwrap()].into();
        crate::catalog::scope::within(hidden.clone(), h.all(h.alice, &movies(), order, None)).await;
        let walks = h.shelf.walks.load(Ordering::SeqCst);
        crate::catalog::scope::within(hidden, h.all(h.alice, &movies(), order, None)).await;
        assert_eq!(
            h.shelf.walks.load(Ordering::SeqCst),
            walks,
            "same scope, walk kept"
        );
        h.all(h.alice, &movies(), order, None).await;
        assert_eq!(
            h.shelf.walks.load(Ordering::SeqCst),
            walks + 1,
            "another scope walks again"
        );
    })
    .await
}

#[tokio::test]
async fn a_change_of_the_user_s_state_is_seen_at_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("forget").await;
        let unwatched = watched(&[WatchedState::Unwatched]);
        assert_eq!(
            h.all(h.alice, &movies(), None, unwatched.clone())
                .await
                .len(),
            6
        );
        h.saw(h.alice, &movie_id("1"), None, State::Watched, 100)
            .await;
        // Saved straight to the store: the walk kept still says six.
        assert_eq!(
            h.all(h.alice, &movies(), None, unwatched.clone())
                .await
                .len(),
            6
        );
        // Saved through the watch state, as a client's mark is: the walk is
        // forgotten, and both are seen.
        h.watch
            .mark(h.alice, &movie_id("2"), true, None)
            .await
            .unwrap();
        assert_eq!(
            h.all(h.alice, &movies(), None, unwatched.clone()).await,
            ["3", "4", "5", "6"]
        );
        // Bob's walk is his own, and stays.
        let bob_s = h.all(h.bob, &movies(), None, unwatched.clone()).await;
        h.watch
            .mark(h.alice, &movie_id("3"), true, None)
            .await
            .unwrap();
        let walks = h.shelf.walks.load(Ordering::SeqCst);
        assert_eq!(h.all(h.bob, &movies(), None, unwatched).await, bob_s);
        assert_eq!(h.shelf.walks.load(Ordering::SeqCst), walks);
    })
    .await
}

#[tokio::test]
async fn without_a_sort_or_filter_the_plain_order_is_kept() {
    let h = harness("plain").await;
    assert_eq!(
        h.all(h.alice, &movies(), None, None).await,
        ["6", "5", "4", "3", "2", "1"],
        "an older client's order, as the catalog lists it"
    );
    assert_eq!(h.shelf.walks.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn what_the_library_does_not_offer_is_refused() {
    let h = harness("refused").await;
    let refused = |r: Result<(Vec<String>, u32), WatchError>| {
        matches!(r, Err(WatchError::Catalog(CatalogError::CannotBrowse(_))))
    };
    let all = Page {
        offset: 0,
        limit: 10,
    };
    // Not offered: a size sort, a genre in TV.
    assert!(refused(
        h.page(h.alice, &movies(), sort(SortKey::Size, false), None, all)
            .await
    ));
    let genre = Some(ItemFilter {
        genres: vec!["Drama".into()],
        ..ItemFilter::default()
    });
    assert!(refused(h.page(h.alice, &tv(), None, genre, all).await));
    // Not known to this build: a newer client's key or state.
    assert!(refused(
        h.page(h.alice, &movies(), sort(SortKey::Unknown, false), None, all)
            .await
    ));
    assert!(refused(
        h.page(
            h.alice,
            &movies(),
            None,
            watched(&[WatchedState::Unknown]),
            all
        )
        .await
    ));
    let backwards = Some(ItemFilter {
        year_from: Some(2000),
        year_to: Some(1990),
        ..ItemFilter::default()
    });
    assert!(refused(
        h.page(h.alice, &movies(), None, backwards, all).await
    ));
}

#[test]
fn the_walks_kept_hold_at_most_so_many_ids_the_oldest_going_first() {
    let walks = Walks {
        hold: 5,
        ..Walks::default()
    };
    let principal = Principal::LocalUser(crate::store::users::LocalUserId::generate());
    let key = |n: &str| WalkKey {
        principal,
        scope: String::new(),
        library: n.into(),
        sort: ItemSort::DEFAULT,
        filter: ItemFilter::default(),
    };
    let ids = |n: usize| {
        Arc::new(Watched {
            ids: (1..=n).map(|k| movie_id(&k.to_string())).collect(),
            left_out: Vec::new(),
            ..Watched::default()
        })
    };
    walks.keep(key("a"), ids(2), 0);
    walks.keep(key("b"), ids(2), 0);
    assert_eq!(walks.len(), 2);
    walks.keep(key("c"), ids(3), 0);
    assert_eq!(walks.find(&key("a")).outcome(), "miss", "the oldest went");
    assert_eq!(walks.find(&key("b")).outcome(), "hit");
    assert_eq!(walks.find(&key("c")).outcome(), "hit");
    walks.keep(key("d"), ids(6), 0);
    assert_eq!(
        walks.find(&key("d")).outcome(),
        "miss",
        "too large alone: not kept"
    );
}

/// A walk past its minute is found expired, not missed: each costs a
/// full walk, but only one says the minute is too short.
#[test]
fn a_walk_past_its_minute_is_expired_not_missed() {
    let walks = Walks::default();
    let principal = Principal::LocalUser(crate::store::users::LocalUserId::generate());
    let key = WalkKey {
        principal,
        scope: String::new(),
        library: "plex:1".into(),
        sort: ItemSort::DEFAULT,
        filter: ItemFilter::default(),
    };
    let walk = Arc::new(Watched {
        ids: vec![movie_id("1")],
        left_out: Vec::new(),
        ..Watched::default()
    });
    let long_ago = std::time::Instant::now() - WALK_FOR - std::time::Duration::from_secs(1);
    walks.keep_at(key.clone(), walk, long_ago);
    assert_eq!(walks.find(&key).outcome(), "expired");
    assert_eq!(
        walks.find(&key).outcome(),
        "miss",
        "let go once found expired"
    );
}

/// A walk begun before the person's state changed was read before the
/// change: it is not kept, so the next page walks again.
#[test]
fn a_walk_begun_before_a_change_is_not_kept() {
    let walks = Walks::default();
    let principal = Principal::LocalUser(crate::store::users::LocalUserId::generate());
    let key = WalkKey {
        principal,
        scope: String::new(),
        library: "plex:1".into(),
        sort: ItemSort::DEFAULT,
        filter: ItemFilter::default(),
    };
    let walk = Arc::new(Watched {
        ids: vec![movie_id("1")],
        left_out: Vec::new(),
        ..Watched::default()
    });
    let begun = walks.generation(principal);
    walks.forget(principal);
    walks.keep(key.clone(), walk.clone(), begun);
    assert_eq!(walks.find(&key).outcome(), "miss");
    walks.keep(key.clone(), walk, walks.generation(principal));
    assert_eq!(walks.find(&key).outcome(), "hit");
}

/// RFC-007: a walk whose section changed in Plex since it began is
/// walked again; one of another section stays.
#[test]
fn a_walk_whose_section_changed_is_not_used() {
    let changes = spoolframe_plex::Changes::new();
    let walks = Walks::following(changes.clone());
    let principal = Principal::LocalUser(crate::store::users::LocalUserId::generate());
    let key = |library: &str| WalkKey {
        principal,
        scope: String::new(),
        library: library.into(),
        sort: ItemSort::DEFAULT,
        filter: ItemFilter::default(),
    };
    let walk_of = |section: &str| {
        Arc::new(Watched {
            ids: vec![movie_id("1")],
            left_out: Vec::new(),
            stamp: changes.stamp(),
            tags: crate::catalog::meta::source_tags(&[format!("plex:{section}")]),
        })
    };
    walks.keep(key("plex:1"), walk_of("1"), 0);
    walks.keep(key("plex:2"), walk_of("2"), 0);
    changes.touch([spoolframe_plex::Tag::section("plex", "1")]);
    assert_eq!(walks.find(&key("plex:1")).outcome(), "expired");
    assert_eq!(walks.find(&key("plex:2")).outcome(), "hit");
}

/// A client's pages asked at once (each screen's first and second) wait
/// for one walk.
#[tokio::test]
async fn pages_asked_at_once_walk_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("at-once").await;
        let order = sort(SortKey::LastPlayed, true);
        let page = |offset| Page { offset, limit: 3 };
        let (first, second) = futures_util::future::join(
            h.page(h.alice, &movies(), order, None, page(0)),
            h.page(h.alice, &movies(), order, None, page(3)),
        )
        .await;
        let mut paged = first.unwrap().0;
        paged.extend(second.unwrap().0);
        assert_eq!(h.shelf.walks.load(Ordering::SeqCst), 1);
        assert_eq!(paged, h.all(h.alice, &movies(), order, None).await);
    })
    .await
}

/// A walk under way when the person marks an item is neither kept nor
/// joined: what it read may be from before the mark.
#[tokio::test]
async fn a_walk_under_way_when_the_state_changes_is_not_kept() {
    crate::catalog::scope::as_person(async move {
        use futures_util::FutureExt as _;
        let h = harness("under-way").await;
        let unwatched = watched(&[WatchedState::Unwatched]);
        let all = Page {
            offset: 0,
            limit: 100,
        };
        let library = movies();
        h.shelf.held.send_replace(true);
        let mut first = Box::pin(h.page(h.alice, &library, None, unwatched.clone(), all));
        // Walking, held there.
        assert!(first.as_mut().now_or_never().is_none());
        assert_eq!(h.shelf.walks.load(Ordering::SeqCst), 1);
        h.watch
            .mark(h.alice, &movie_id("2"), true, None)
            .await
            .unwrap();
        h.shelf.held.send_replace(false);
        first.await.unwrap();
        let after = h.all(h.alice, &movies(), None, unwatched).await;
        assert_eq!(h.shelf.walks.load(Ordering::SeqCst), 2, "walked again");
        assert!(!after.contains(&"2".to_owned()), "{after:?}");
    })
    .await
}

/// A page asked after the library changed in Plex, while a walk begun
/// before is under way: it walks again rather than join, the walk under
/// way having read the listing from before.
#[tokio::test]
async fn a_walk_under_way_when_the_library_changes_in_plex_is_not_joined() {
    crate::catalog::scope::as_person(async move {
        use futures_util::FutureExt as _;
        let h = harness("plex-under-way").await;
        let unwatched = watched(&[WatchedState::Unwatched]);
        let all = Page {
            offset: 0,
            limit: 100,
        };
        let library = movies();
        h.shelf.held.send_replace(true);
        let mut first = Box::pin(h.page(h.alice, &library, None, unwatched.clone(), all));
        assert!(first.as_mut().now_or_never().is_none());
        h.changes
            .touch([spoolframe_plex::Tag::section("plex", "1")]);
        let mut second = Box::pin(h.page(h.alice, &library, None, unwatched, all));
        assert!(second.as_mut().now_or_never().is_none());
        assert_eq!(h.shelf.walks.load(Ordering::SeqCst), 2, "joined the walk");
        h.shelf.held.send_replace(false);
        first.await.unwrap();
        second.await.unwrap();
    })
    .await
}
