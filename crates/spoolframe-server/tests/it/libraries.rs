//! Plex libraries as a library source (P3-11): the libraries chosen from
//! one or more Plex servers, each under its Spoolframe name, served to
//! clients as one set, through the client protocol as a client sees them.
//! Each Plex server is a stand-in serving a few movies.

use std::sync::Arc;

use serde_json::json;
use spoolframe_protocol::HomeScreen;
use spoolframe_protocol::{
    ArtworkResponse, ArtworkSize, Error, MediaReadResponse, Reply, Request, Response,
    SearchRequest, SearchResults, SessionId,
};
use spoolframe_server::catalog::LiveCatalog;
use spoolframe_server::config::layers::{Layers, Locations};
use spoolframe_server::config::secrets::Secrets;
use spoolframe_server::playback::EndReason;
use spoolframe_server::principal::Principal;
use spoolframe_server::runtime::{Live, RuntimeSettings};
use spoolframe_server::store::watch::WatchUpdate;
use spoolframe_types::{
    CalendarDate, Item, Library, LibraryKind, MediaId, PersonRole, SearchKind, SearchScope,
};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{self, ServerOptions, TestClient, TestServer, mkv_capabilities};

/// A movie on a stand-in Plex server.
#[derive(Clone, Copy)]
pub(crate) struct Film {
    key: &'static str,
    section: u32,
    title: &'static str,
    added_at: i64,
    /// Plex's own id for the film: the same on two servers for one film.
    guid: &'static str,
    /// Its part's id, when Plex has made a preview index of it (P3-13).
    indexed_part: Option<u64>,
    /// What Plex sorts it by, when that is not its title.
    title_sort: Option<&'static str>,
}

pub(crate) const fn film(
    key: &'static str,
    section: u32,
    title: &'static str,
    added_at: i64,
) -> Film {
    Film {
        key,
        section,
        title,
        added_at,
        guid: title,
        indexed_part: None,
        title_sort: None,
    }
}

impl Film {
    fn metadata(&self) -> serde_json::Value {
        json!({
            "ratingKey": self.key,
            "type": "movie",
            "title": self.title,
            "titleSort": self.title_sort.unwrap_or(self.title),
            "addedAt": self.added_at,
            "librarySectionID": self.section,
            "guid": format!("plex://movie/{}", self.guid),
            "duration": 2_644_000,
            "Media": [{ "Part": [match self.indexed_part {
                Some(id) => json!({
                    "id": id,
                    "file": format!("/data/{}.mkv", self.title),
                    "indexes": "sd",
                }),
                None => json!({ "file": format!("/data/{}.mkv", self.title) }),
            }] }],
        })
    }
}

fn container(body: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "MediaContainer": body }))
}

/// A Plex server called `name` with these sections (key, Plex type,
/// title) and films.
pub(crate) async fn pms(name: &str, sections: &[(u32, &str, &str)], films: &[Film]) -> MockServer {
    pms_with(name, sections, films, None).await
}

/// As [`pms`], answering only requests with `token`, when there is one.
async fn pms_with(
    name: &str,
    sections: &[(u32, &str, &str)],
    films: &[Film],
    token: Option<&str>,
) -> MockServer {
    let pms = MockServer::start().await;
    let get = |at: String, body: serde_json::Value| {
        let mock = Mock::given(method("GET")).and(path(at));
        match token {
            Some(token) => mock.and(header("X-Plex-Token", token)),
            None => mock,
        }
        .respond_with(container(body))
    };
    if token.is_some() {
        // Without the token: what Plex answers.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(10)
            .mount(&pms)
            .await;
    }
    get(
        "/".into(),
        json!({ "friendlyName": name, "version": "1.41" }),
    )
    .mount(&pms)
    .await;
    let directories: Vec<_> = sections
        .iter()
        .map(|(key, kind, title)| json!({ "key": key.to_string(), "type": kind, "title": title }))
        .collect();
    get(
        "/library/sections".into(),
        json!({ "Directory": directories }),
    )
    .mount(&pms)
    .await;
    for (key, kind, title) in sections {
        let inside: Vec<_> = films
            .iter()
            .filter(|f| f.section == *key)
            .map(Film::metadata)
            .collect();
        // Every film matches any search; other kinds find nothing.
        let found = if *kind == "movie" {
            inside.clone()
        } else {
            Vec::new()
        };
        get(
            format!("/library/sections/{key}/search"),
            json!({ "totalSize": found.len(), "Metadata": found }),
        )
        .mount(&pms)
        .await;
        get(
            format!("/library/sections/{key}/all"),
            json!({ "totalSize": inside.len(), "librarySectionTitle": title, "Metadata": inside }),
        )
        .mount(&pms)
        .await;
    }
    // What a section sorts by and filters by, for a walk.
    for (key, _, _) in sections {
        for (what, directory) in [
            (
                "sorts",
                json!([
                    { "key": "titleSort", "title": "Title" },
                    { "key": "addedAt", "title": "Date Added" },
                ]),
            ),
            ("filters", json!([])),
        ] {
            get(
                format!("/library/sections/{key}/{what}"),
                json!({ "Directory": directory }),
            )
            .mount(&pms)
            .await;
        }
    }
    // Several films by id at once, as a page cut from a walk asks.
    let by_key: Vec<(String, serde_json::Value)> = films
        .iter()
        .map(|f| (f.key.to_owned(), f.metadata()))
        .collect();
    let many = move |req: &wiremock::Request| {
        let keys = req.url.path().trim_start_matches("/library/metadata/");
        let found: Vec<serde_json::Value> = keys
            .split(',')
            .filter_map(|k| {
                by_key
                    .iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, m)| m.clone())
            })
            .collect();
        container(json!({ "Metadata": found }))
    };
    let mock = Mock::given(method("GET")).and(wiremock::matchers::path_regex(
        r"^/library/metadata/[0-9a-z]+(,[0-9a-z]+)+$",
    ));
    match token {
        Some(token) => mock.and(header("X-Plex-Token", token)),
        None => mock,
    }
    .respond_with(many)
    .mount(&pms)
    .await;
    for f in films {
        get(
            format!("/library/metadata/{}", f.key),
            json!({ "librarySectionID": f.section, "Metadata": [f.metadata()] }),
        )
        .mount(&pms)
        .await;
    }
    let mut newest: Vec<&Film> = films.iter().collect();
    newest.sort_by_key(|f| std::cmp::Reverse(f.added_at));
    let newest: Vec<_> = newest.iter().map(|f| f.metadata()).collect();
    get(
        "/library/recentlyAdded".into(),
        json!({ "Metadata": newest }),
    )
    .mount(&pms)
    .await;
    // Nobody is in these films, and anybody is in all of them.
    get("/hubs/search".into(), json!({ "Hub": [] }))
        .mount(&pms)
        .await;
    let all: Vec<_> = films.iter().map(Film::metadata).collect();
    get("/library/all".into(), json!({ "Metadata": all }))
        .mount(&pms)
        .await;
    pms
}

/// The server, its settings changed as an admin's are, and a client signed
/// in as alice.
struct Served {
    server: TestServer,
    settings: RuntimeSettings,
    client: TestClient,
    session: SessionId,
}

impl Served {
    /// A server on the provided file `file`, which may name `{dir}`, its
    /// state directory.
    async fn start(test: &str, file: &str) -> Self {
        Self::start_with(test, file, ServerOptions::default()).await
    }

    /// [`Served::start`], the server otherwise run as `options` say.
    async fn start_with(test: &str, file: &str, options: ServerOptions) -> Self {
        let dir = support::fresh_dir(test).await;
        let file_path = dir.join("server.ucl");
        std::fs::write(
            &file_path,
            file.replace("{dir}", &dir.display().to_string()),
        )
        .unwrap();
        let layers = Layers::load(&Locations {
            state_dir: dir.to_path_buf(),
            config: Some(file_path),
        })
        .unwrap();
        let config = layers.config().unwrap();
        let plex = spoolframe_server::runtime::plex_catalog(
            &config,
            &layers,
            &Secrets::new(&dir),
            &spoolframe_plex::Changes::new(),
        )
        .await
        .unwrap();
        let live = Arc::new(LiveCatalog::new(plex.map(Arc::new)));
        let settings = RuntimeSettings::new(
            layers,
            &dir,
            Live {
                catalog: live.clone(),
                ..Live::default()
            },
            spoolframe_admin_api::RestartMode::InPlace,
        );
        let options = ServerOptions {
            catalog: Some(live),
            ..options
        };
        let server = TestServer::start_with(dir, options).await;
        server.add_user("alice", "correct horse", None).await;
        let client = server.client().await;
        client.hello_with(None, Some(mkv_capabilities())).await;
        let session = client.login("alice", "correct horse").await;
        Self {
            server,
            settings,
            client,
            session,
        }
    }

    /// A file Plex reports as `/data/<title>.mkv`, under `server`'s
    /// mapping: `{dir}/<server>/<title>.mkv`.
    fn write_film(&self, server: &str, title: &str, bytes: usize) {
        let file = self.server.dir.join(server).join(format!("{title}.mkv"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, vec![7u8; bytes]).unwrap();
    }

    async fn call(&self, request: Request) -> Response {
        self.client.call(Some(&self.session), request).await
    }

    async fn libraries(&self) -> Vec<Library> {
        match self.call(Request::Libraries).await {
            Response::Ok(Reply::Libraries { libraries }) => libraries,
            other => panic!("{other:?}"),
        }
    }

    async fn items(&self, library: &str) -> Result<Vec<String>, Error> {
        let request = Request::Items {
            library: library.parse().unwrap(),
            offset: 0,
            limit: 50,
            sort: None,
            filter: None,
        };
        match self.call(request).await {
            Response::Ok(Reply::Items { items, .. }) => Ok(ids(&items)),
            Response::Err(e) => Err(e),
            other => panic!("{other:?}"),
        }
    }

    async fn item(&self, id: &str) -> Result<Item, Error> {
        match self.call(Request::Item { id: media(id) }).await {
            Response::Ok(Reply::Item { item, .. }) => Ok(item),
            Response::Err(e) => Err(e),
            other => panic!("{other:?}"),
        }
    }

    /// Every movie: "See all" movies, for any text.
    async fn search(&self) -> Vec<String> {
        let request = SearchRequest {
            kind: Some(SearchKind::Movies),
            ..support::search("a")
        };
        ids(&self.search_with(request).await.groups[0].items)
    }

    async fn search_with(&self, request: SearchRequest) -> SearchResults {
        match self.call(Request::Search(request)).await {
            Response::Ok(Reply::Search(results)) => results,
            other => panic!("{other:?}"),
        }
    }

    async fn home(&self) -> HomeScreen {
        match self.call(Request::Home).await {
            Response::Ok(Reply::Home(home)) => home,
            other => panic!("{other:?}"),
        }
    }

    /// Start `id` and read it whole: the bytes of the file it plays.
    async fn play(&self, id: &str) -> u64 {
        let request = Request::StartPlayback {
            id: media(id),
            selection: None,
            start_ms: None,
            bitmap: Default::default(),
            quality: Default::default(),
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        };
        match self.call(request).await {
            Response::Ok(Reply::PlaybackStarted { size, .. }) => size,
            other => panic!("{id} does not play: {other:?}"),
        }
    }

    /// Set `libraries` as an admin does.
    async fn set_libraries(&self, libraries: serde_json::Value) {
        self.settings
            .set("libraries", &libraries, "root")
            .await
            .unwrap();
    }
}

fn media(id: &str) -> MediaId {
    id.parse().unwrap()
}

fn ids(items: &[Item]) -> Vec<String> {
    items.iter().map(|i| i.id().to_string()).collect()
}

fn library(id: &str, title: &str, kind: LibraryKind) -> Library {
    Library {
        id: id.parse().unwrap(),
        title: title.into(),
        kind,
        server: None,
        sources: Vec::new(),
    }
}

/// Tower: four libraries, three of them of movies.
pub(crate) const TOWER_SECTIONS: &[(u32, &str, &str)] = &[
    (1, "movie", "Movies"),
    (2, "movie", "Kids"),
    (3, "artist", "Music"),
    (4, "movie", "Documentaries"),
];

pub(crate) const TOWER_FILMS: &[Film] = &[
    film("11", 1, "Alien", 100),
    film("21", 2, "Bambi", 400),
    film("41", 4, "Baraka", 300),
];

/// The config for Tower, and Cabin at `cabin`, with these libraries.
fn two_servers(cabin: &str, libraries: &str) -> String {
    format!(
        r#"
        plex {{
          url = "{{tower}}";
          name = "Tower";
          path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ]
          servers [
            {{ id = "cabin"; name = "Cabin"; url = "{cabin}";
               path_mapping [ {{ from = "/data"; to = "{{dir}}/cabin"; }} ] }}
          ]
        }}
        libraries {libraries}
        "#
    )
}

const FILMS_AND_CABIN: &str = r#"[
  { name = "Films"; kind = "movies"; plex { server = "plex"; section = "1"; } },
  { name = "Cabin movies"; kind = "movies"; plex { server = "cabin"; section = "1"; } },
]"#;

fn films_and_cabin() -> serde_json::Value {
    json!([
        { "name": "Films", "kind": "movies", "plex": { "server": "plex", "section": "1" } },
        { "name": "Cabin movies", "kind": "movies", "plex": { "server": "cabin", "section": "1" } },
    ])
}

/// Whose each rating is, from Plex's `ratingImage` and
/// `audienceRatingImage`: sent to a client that named
/// `spoolframe:rating-sources`, and left out for one that did not, which
/// still gets the ratings.
#[tokio::test]
async fn rating_sources_go_only_to_a_client_with_the_feature() {
    let tower = pms("Tower", TOWER_SECTIONS, &[]).await;
    let mut alien = film("11", 1, "Alien", 1_700_000_000).metadata();
    alien["rating"] = json!(9.2);
    alien["ratingImage"] = json!("rottentomatoes://image.rating.certified");
    alien["audienceRating"] = json!(8.4);
    alien["audienceRatingImage"] = json!("rottentomatoes://image.rating.spilled");
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(container(json!({
            "totalSize": 1, "librarySectionTitle": "Movies", "Metadata": [alien],
        })))
        .with_priority(1)
        .mount(&tower)
        .await;
    let file = format!(
        r#"plex {{ url = "{}"; }} libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let served = Served::start("rating-sources", &file).await;
    let named = served.server.client().await;
    named
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::RatingSources.into(),
        )
        .await;
    let session = named.login("alice", "correct horse").await;
    let page = || Request::Items {
        library: "plex:1".parse().unwrap(),
        offset: 0,
        limit: 50,
        sort: None,
        filter: None,
    };
    let facts = |response: Response| match response {
        Response::Ok(Reply::Items { items, .. }) => match items.as_slice() {
            [Item::Movie(movie)] => movie.merge.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("no page: {other:?}"),
    };
    let without = facts(served.call(page()).await);
    let with = facts(named.call(Some(&session), page()).await);
    let critics = with.rating_source.clone().unwrap();
    let audience = with.audience_rating_source.clone().unwrap();
    assert_eq!(
        (
            critics.provider,
            critics.state,
            critics.display(with.rating_tenths.unwrap()),
            audience.state,
            audience.image.as_str(),
        ),
        (
            spoolframe_types::RatingProvider::RottenTomatoes,
            Some(spoolframe_types::RatingState::CertifiedFresh),
            "92%".to_owned(),
            Some(spoolframe_types::RatingState::Spilled),
            "rottentomatoes://image.rating.spilled",
        )
    );
    assert_eq!(
        (
            without.rating_source,
            without.audience_rating_source,
            without.rating_tenths
        ),
        (None, None, Some(92))
    );
}

/// What an app merging libraries from several servers sorts and matches
/// by, on each item of a library page: when the catalog added it, its
/// ratings in tenths, its file's size and its agents' ids. A PMS sends
/// the agents' ids in a listing only when asked (`includeGuids`).
#[tokio::test]
async fn a_library_page_s_items_carry_what_a_merged_library_sorts_and_matches_by() {
    let tower = pms("Tower", TOWER_SECTIONS, &[]).await;
    let alien = |guids: bool| {
        let mut alien = film("11", 1, "Alien", 1_700_000_000).metadata();
        alien["rating"] = json!(9.8);
        alien["audienceRating"] = json!(9.4);
        alien["Media"][0]["Part"][0]["size"] = json!(4_100_000_000u64);
        if guids {
            alien["Guid"] = json!([{ "id": "imdb://tt0078748" }, { "id": "tmdb://348" }]);
        }
        alien
    };
    let listing = |guids| {
        container(json!({
            "totalSize": 1, "librarySectionTitle": "Movies", "Metadata": [alien(guids)],
        }))
    };
    for (what, sorts) in [
        (
            "sorts",
            json!([
                { "key": "titleSort", "title": "Title" },
                { "key": "addedAt", "title": "Date Added" },
            ]),
        ),
        ("filters", json!([])),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/library/sections/1/{what}")))
            .respond_with(container(json!({ "Directory": sorts })))
            .mount(&tower)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .and(query_param("includeGuids", "1"))
        .respond_with(listing(true))
        .with_priority(1)
        .mount(&tower)
        .await;
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(listing(false))
        .with_priority(2)
        .mount(&tower)
        .await;
    let file = format!(
        r#"plex {{ url = "{}"; }} libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let served = Served::start("merge-facts", &file).await;
    let request = Request::Items {
        library: "plex:1".parse().unwrap(),
        offset: 0,
        limit: 50,
        sort: None,
        filter: None,
    };
    let Response::Ok(Reply::Items { items, .. }) = served.call(request).await else {
        panic!("no page");
    };
    let [Item::Movie(movie)] = items.as_slice() else {
        panic!("{items:?}");
    };
    assert_eq!(
        movie.merge.added_at,
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
    );
    assert_eq!(
        (
            movie.merge.rating_tenths,
            movie.merge.audience_rating_tenths
        ),
        (Some(98), Some(94))
    );
    assert_eq!(movie.merge.size, Some(4_100_000_000));
    assert_eq!(
        movie.merge.external_ids,
        ["plex://movie/Alien", "imdb://tt0078748", "tmdb://348"]
    );
    // A sorted page is Plex's listing too, with its sort.
    let sorted = Request::Items {
        library: "plex:1".parse().unwrap(),
        offset: 0,
        limit: 50,
        sort: Some(spoolframe_types::ItemSort {
            key: spoolframe_types::SortKey::Added,
            descending: true,
        }),
        filter: None,
    };
    let items = match served.call(sorted).await {
        Response::Ok(Reply::Items { items, .. }) => items,
        other => panic!("no sorted page: {other:?}"),
    };
    let [Item::Movie(sorted)] = items.as_slice() else {
        panic!("{items:?}");
    };
    assert_eq!(sorted, movie);
}

#[tokio::test]
async fn only_the_chosen_libraries_are_listed_under_their_spoolframe_names() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
          {{ name = "Docs"; kind = "movies"; plex {{ server = "plex"; section = "4"; }} }},
        ]
        "#,
        tower.uri()
    );
    let served = Served::start("two-of-four", &file).await;
    assert_eq!(
        served.libraries().await,
        [
            library("plex:1", "Films", LibraryKind::Movies),
            library("plex:4", "Docs", LibraryKind::Movies),
        ]
    );
    assert_eq!(served.items("plex:4").await.unwrap(), ["plex:movie:41"]);
    // Kids is not a library here: not listed, not found, not searched.
    assert!(matches!(
        served.items("plex:2").await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        served.item("plex:movie:21").await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(served.search().await, ["plex:movie:11", "plex:movie:41"]);
    assert_eq!(
        ids(&served.home().await.recently_added),
        ["plex:movie:41", "plex:movie:11"]
    );
}

#[tokio::test]
async fn a_library_from_a_second_plex_server_mixes_into_home_and_search_and_plays() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    // The same key as a film on Tower: the server tells them apart.
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[film("11", 1, "Arrival", 200)],
    )
    .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("second-server", &file).await;
    assert_eq!(
        served.libraries().await,
        [
            library("plex:1", "Films", LibraryKind::Movies),
            library("plex:cabin:1", "Cabin movies", LibraryKind::Movies),
        ]
    );
    assert_eq!(
        served.items("plex:cabin:1").await.unwrap(),
        ["plex:movie:cabin:11"]
    );
    let Item::Movie(arrival) = served.item("plex:movie:cabin:11").await.unwrap() else {
        panic!("not a movie");
    };
    assert_eq!(arrival.title, "Arrival");
    assert_eq!(
        served.search().await,
        ["plex:movie:11", "plex:movie:cabin:11"]
    );
    // Newest first, whichever server: Arrival (200) after Bambi is left
    // out with Kids, and before Alien (100).
    assert_eq!(
        ids(&served.home().await.recently_added),
        ["plex:movie:cabin:11", "plex:movie:11"]
    );
    served.write_film("tower", "Alien", 1000);
    served.write_film("cabin", "Arrival", 2000);
    assert_eq!(served.play("plex:movie:11").await, 1000);
    assert_eq!(served.play("plex:movie:cabin:11").await, 2000);
}

/// How many searches `pms` was asked.
async fn searches(pms: &MockServer) -> usize {
    pms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/search"))
        .count()
}

#[tokio::test]
async fn a_search_counts_every_server_s_results_and_a_library_asks_only_its_own() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[
            film("11", 1, "Arrival", 200),
            film("12", 1, "Annie Hall", 300),
        ],
    )
    .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("search-servers", &file).await;

    let everything = served
        .search_with(SearchRequest {
            scope: SearchScope::Movies,
            ..support::search("a")
        })
        .await;
    // Alien on Tower, two on Cabin.
    assert_eq!(everything.counts.movies, Some(3));

    let (tower_before, cabin_before) = (searches(&tower).await, searches(&cabin).await);
    let in_cabin = served
        .search_with(SearchRequest {
            scope: SearchScope::Movies,
            kind: Some(SearchKind::Movies),
            library: Some("plex:cabin:1".parse().unwrap()),
            ..support::search("a")
        })
        .await;
    assert_eq!(
        ids(&in_cabin.groups[0].items),
        ["plex:movie:cabin:11", "plex:movie:cabin:12"]
    );
    assert_eq!(searches(&tower).await, tower_before);
    assert!(searches(&cabin).await > cabin_before);

    // A person is on one server: their items are that server's.
    let person = Request::PersonItems {
        person: "plex:cabin:actor-7".parse().unwrap(),
        offset: 0,
        limit: 10,
    };
    match served.call(person).await {
        Response::Ok(Reply::Items { items, total, .. }) => {
            assert_eq!(ids(&items), ["plex:movie:cabin:11", "plex:movie:cabin:12"]);
            assert_eq!(total, 2);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn with_one_plex_server_stopped_only_its_libraries_are_unavailable() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    // Nothing listens there: a Plex server that is stopped.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cabin = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let file = two_servers(&cabin, FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("server-down", &file).await;
    // Still listed, under its name, and unavailable when opened.
    assert_eq!(served.libraries().await.len(), 2);
    assert!(
        matches!(
            served.items("plex:cabin:1").await,
            Err(Error::Unavailable { .. })
        ),
        "{:?}",
        served.items("plex:cabin:1").await
    );
    assert_eq!(served.items("plex:1").await.unwrap(), ["plex:movie:11"]);
    assert_eq!(served.search().await, ["plex:movie:11"]);
    // Alice was halfway through a film of each when Cabin stopped: Home
    // still shows Tower's.
    let alice = served
        .server
        .store
        .password_login("alice")
        .await
        .unwrap()
        .unwrap();
    for id in ["plex:movie:cabin:11", "plex:movie:11"] {
        let id = id.parse().unwrap();
        let update = WatchUpdate {
            media_id: &id,
            show_id: None,
            external_ids: &[],
            show_ids: &[],
            position_ms: Some(600_000),
            duration_ms: Some(2_644_000),
            watched: false,
            unhide: true,
        };
        let principal = Principal::LocalUser(alice.id);
        served
            .server
            .store
            .save_watch(principal, update)
            .await
            .unwrap();
    }
    let home = served.home().await;
    assert_eq!(ids(&home.continue_watching), ["plex:movie:11"]);
    assert_eq!(ids(&home.recently_added), ["plex:movie:11"]);
}

#[tokio::test]
async fn removing_a_library_and_adding_it_back_keeps_its_watch_state() {
    let mut copy = film("11", 1, "Arrival", 200);
    copy.guid = "arrival";
    // Tower has the same film, in Films: a copy, with state of its own.
    let mut tower_copy = film("12", 1, "Arrival copy", 50);
    tower_copy.guid = "arrival";
    let mut films = TOWER_FILMS.to_vec();
    films.push(tower_copy);
    let tower = pms("Tower", TOWER_SECTIONS, &films).await;
    let cabin = pms("Cabin", &[(1, "movie", "Movies")], &[copy]).await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("remove-and-add", &file).await;
    served.write_film("cabin", "Arrival", 10);
    served.write_film("tower", "Arrival copy", 10);
    let Response::Ok(Reply::PlaybackStarted { handle, .. }) = served
        .call(Request::StartPlayback {
            id: media("plex:movie:cabin:11"),
            selection: Some(Default::default()),
            start_ms: None,
            bitmap: Default::default(),
            quality: Default::default(),
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        })
        .await
    else {
        panic!("progress needs a playback")
    };
    let progress = Request::UpdatePlaybackProgress {
        handle,
        sequence: 1,
        position_ms: 600_000,
    };
    assert_eq!(served.call(progress).await, Response::Ok(Reply::Done));
    let before = served.item("plex:movie:cabin:11").await.unwrap();
    let Item::Movie(m) = &before else { panic!() };
    assert!(m.playback.position.is_some());
    assert_eq!(
        ids(&served.home().await.continue_watching),
        ["plex:movie:cabin:11"]
    );

    // Removed: gone for clients.
    served
        .set_libraries(json!([
            { "name": "Films", "kind": "movies", "plex": { "server": "plex", "section": "1" } },
        ]))
        .await;
    assert_eq!(served.libraries().await.len(), 1);
    assert!(matches!(
        served.item("plex:movie:cabin:11").await,
        Err(Error::NotFound { .. })
    ));
    assert!(served.home().await.continue_watching.is_empty());
    // Watching the copy meanwhile does not take the removed one's state.
    let watched = Request::MarkWatched {
        id: media("plex:movie:12"),
    };
    assert_eq!(served.call(watched).await, Response::Ok(Reply::Done));

    // Added back: where it was.
    served.set_libraries(films_and_cabin()).await;
    assert_eq!(served.item("plex:movie:cabin:11").await.unwrap(), before);
    assert_eq!(
        ids(&served.home().await.continue_watching),
        ["plex:movie:cabin:11"]
    );
}

/// B-10: removing a library ends its open playbacks at once, not at the
/// next 30 s recheck or the 5 min idle; another library's play on.
#[tokio::test]
async fn removing_a_library_ends_its_playbacks_at_once() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ] }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
          {{ name = "Docs"; kind = "movies"; plex {{ server = "plex"; section = "4"; }} }},
        ]
        "#,
        tower.uri()
    );
    let served = Served::start("remove-while-playing", &file).await;
    served.write_film("tower", "Alien", 1000);
    served.write_film("tower", "Baraka", 1000);
    let start = |id: &str| Request::StartPlayback {
        id: media(id),
        selection: None,
        start_ms: None,
        bitmap: Default::default(),
        quality: Default::default(),
        display: None,
        capabilities: None,
        onward_share: None,
        source: None,
    };
    let Response::Ok(Reply::PlaybackStarted { handle: docs, .. }) =
        served.call(start("plex:movie:41")).await
    else {
        panic!("Baraka does not play")
    };
    let Response::Ok(Reply::PlaybackStarted { handle: films, .. }) =
        served.call(start("plex:movie:11")).await
    else {
        panic!("Alien does not play")
    };
    let read = |handle| served.client.read(&served.session, handle, 0, 10);
    assert!(matches!(read(&docs).await.0, MediaReadResponse::Ok(_)));

    served
        .settings
        .library_remove("plex:4", "root")
        .await
        .unwrap();
    let playbacks = &served.server.debug.playbacks;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while playbacks.ended().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the removed library's playback ends at once");
    let ended = playbacks.ended();
    assert_eq!(
        (ended.len(), &ended[0].why, ended[0].last.item.to_string()),
        (1, &EndReason::AccessRemoved, "plex:movie:41".to_owned())
    );
    assert!(matches!(
        read(&docs).await.0,
        MediaReadResponse::Err(Error::PlaybackExpired)
    ));
    assert!(matches!(read(&films).await.0, MediaReadResponse::Ok(_)));
}

#[tokio::test]
async fn a_server_configured_before_libraries_serves_all_of_its_plex_libraries() {
    // The user's dev.ucl and the NixOS module's file have this shape.
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; path_mapping = [ {{ from = "/data"; to = "/mnt"; }} ]; }}"#,
        tower.uri()
    );
    let served = Served::start("before-libraries", &file).await;
    assert_eq!(
        served.libraries().await,
        [
            library("plex:1", "Movies", LibraryKind::Movies),
            library("plex:2", "Kids", LibraryKind::Movies),
            library("plex:3", "Music", LibraryKind::Music),
            library("plex:4", "Documentaries", LibraryKind::Movies),
        ]
    );
    assert_eq!(served.items("plex:2").await.unwrap(), ["plex:movie:21"]);
}

// The admin API's side (P3-11): what Server › Libraries, the add library
// flow and the wizard change.

use spoolframe_admin_api::{AdminApiClient, error_code};

use crate::admin::code;
use crate::settings::served as admin_served;
use jsonrpsee::ws_client::WsClient;

fn ids_of(overview: &spoolframe_admin_api::LibrariesOverview) -> Vec<(String, String)> {
    overview
        .libraries
        .iter()
        .map(|l| (l.id.clone(), l.name.clone()))
        .collect()
}

fn pair(id: &str, name: &str) -> (String, String) {
    (id.to_owned(), name.to_owned())
}

/// `/data` mapped to a folder under `dir` holding `films`' files: a
/// library is added only when its files are on this machine.
fn files_here(
    dir: &std::path::Path,
    films: &[&str],
) -> Vec<spoolframe_admin_api::PathMappingEntry> {
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    for title in films {
        std::fs::write(media.join(format!("{title}.mkv")), b"film").unwrap();
    }
    vec![spoolframe_admin_api::PathMappingEntry {
        library: None,
        from: "/data".into(),
        to: media.display().to_string(),
    }]
}

#[tokio::test]
async fn an_admin_chooses_renames_orders_and_removes_libraries() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, dir) = admin_served("choose-libraries", &file).await;

    // Not chosen yet: every library of Tower, under Plex's names.
    let overview = root.libraries().await.unwrap();
    assert!(!overview.chosen);
    assert_eq!(
        ids_of(&overview),
        [
            pair("plex:1", "Movies"),
            pair("plex:2", "Kids"),
            pair("plex:3", "Music"),
            pair("plex:4", "Documentaries"),
        ]
    );
    let kids = &overview.libraries[1];
    assert_eq!(
        (kids.items, kids.plex_title.as_deref()),
        (Some(1), Some("Kids"))
    );
    assert_eq!(overview.servers[0].name, "Tower");

    // The first change chooses them all, then makes itself.
    root.library_remove("plex:2".into()).await.unwrap();
    root.library_rename("plex:4".into(), "Docs".into())
        .await
        .unwrap();
    root.library_move("plex:4".into(), 0).await.unwrap();
    let overview = root.libraries().await.unwrap();
    assert!(overview.chosen);
    assert_eq!(
        ids_of(&overview),
        [
            pair("plex:4", "Docs"),
            pair("plex:1", "Movies"),
            pair("plex:3", "Music"),
        ]
    );
    let saved = std::fs::read_to_string(dir.as_ref().join("runtime.ucl")).unwrap();
    assert!(saved.contains("Docs"), "{saved}");

    // Kids comes back under Plex's name, last; once is enough.
    root.plex_server_set_paths("plex".into(), files_here(dir.as_ref(), &["Bambi"]))
        .await
        .unwrap();
    let id = root
        .library_add("plex".into(), "2".into(), None, None)
        .await
        .unwrap();
    assert_eq!(id, "plex:2");
    let again = root
        .library_add("plex".into(), "2".into(), None, None)
        .await;
    assert_eq!(code(again.unwrap_err()), error_code::INVALID_INPUT);
    let overview = root.libraries().await.unwrap();
    assert_eq!(overview.libraries.last().unwrap().name, "Kids");
    // Plex's own sections say which library each is.
    let marked: Vec<_> = overview.servers[0]
        .status
        .libraries
        .iter()
        .map(|s| s.library.clone())
        .collect();
    assert_eq!(
        marked,
        [
            Some("plex:1".into()),
            Some("plex:2".into()),
            Some("plex:3".into()),
            Some("plex:4".into()),
        ]
    );
}

/// An account `name` added by root, with root's password.
async fn add_consumer(root: &WsClient, name: &str) {
    root.user_add(spoolframe_admin_api::NewUser {
        username: name.into(),
        display_name: None,
        password: "correct horse".into(),
        role: spoolframe_admin_api::Role::Consumer,
    })
    .await
    .unwrap();
}

fn shared_with(
    overview: &spoolframe_admin_api::LibrariesOverview,
    id: &str,
) -> (bool, Vec<String>) {
    let sharing = overview
        .libraries
        .iter()
        .find(|l| l.id == id)
        .and_then(|l| l.sharing.clone())
        .expect("every source says who it is shared with");
    (
        sharing.everyone,
        sharing
            .people
            .iter()
            .filter_map(|p| p.username.clone())
            .collect(),
    )
}

/// P9-12: every source is everyone's until an admin narrows it; the
/// overview says who each one is shared with, by name, and who changed
/// it.
#[tokio::test]
async fn a_source_is_everyone_s_until_an_admin_narrows_it() {
    use spoolframe_admin_api::SourceSharingChange;
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, _dir) = admin_served("source-sharing", &file).await;
    add_consumer(&root, "carol").await;
    let overview = root.libraries().await.unwrap();
    assert_eq!(shared_with(&overview, "plex:2"), (true, vec![]));
    let narrowed = root
        .source_sharing_set(
            "plex:2".into(),
            SourceSharingChange {
                everyone: false,
                people: vec!["carol".into()],
                pairs: None,
            },
        )
        .await
        .unwrap();
    assert!(!narrowed.everyone);
    assert_eq!(narrowed.changed_by.as_deref(), Some("root"));
    let overview = root.libraries().await.unwrap();
    assert_eq!(
        shared_with(&overview, "plex:2"),
        (false, vec!["carol".to_owned()])
    );
    assert_eq!(shared_with(&overview, "plex:1"), (true, vec![]));
    // A person not here, or a source not served, is refused.
    let nobody = SourceSharingChange {
        everyone: false,
        people: vec!["nobody".into()],
        pairs: None,
    };
    let refused = root
        .source_sharing_set("plex:2".into(), nobody)
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    let refused = root
        .source_sharing_set("plex:9".into(), SourceSharingChange::default())
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    // Pairs named while federation is off: nothing to grant them to.
    let paired = SourceSharingChange {
        everyone: true,
        people: vec![],
        pairs: Some(vec!["p1".into()]),
    };
    let refused = root
        .source_sharing_set("plex:2".into(), paired)
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::NOT_CONFIGURED);
}

/// P9-12: changing a source's sharing, removing a source and removing a
/// Plex server (and its sources with it) need a recent sign-in; reading
/// them does not.
#[tokio::test]
async fn sharing_and_removing_sources_need_a_recent_sign_in() {
    use spoolframe_admin_api::SourceSharingChange;
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, dir) = admin_served("source-sharing-recent", &file).await;
    crate::recent_admin::age(dir.as_ref(), "root").await;
    let refused = root
        .source_sharing_set("plex:2".into(), SourceSharingChange::default())
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::RECENT_SIGN_IN_REQUIRED);
    let refused = root.library_remove("plex:2".into()).await.unwrap_err();
    assert_eq!(code(refused), error_code::RECENT_SIGN_IN_REQUIRED);
    let refused = root.plex_server_remove("plex".into()).await.unwrap_err();
    assert_eq!(code(refused), error_code::RECENT_SIGN_IN_REQUIRED);
    root.libraries().await.unwrap();
}

/// P9-12: a source added with sharing narrowed to some people is theirs
/// alone from the start; added without saying, it is everyone's.
#[tokio::test]
async fn a_source_is_added_shared_as_the_review_says() {
    use spoolframe_admin_api::SourceSharingChange;
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; }}
        libraries [ {{ name = "Movies"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]
        "#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("source-add-sharing", &file).await;
    add_consumer(&root, "carol").await;
    root.plex_server_set_paths(
        "plex".into(),
        files_here(dir.as_ref(), &["Bambi", "Baraka"]),
    )
    .await
    .unwrap();
    let narrowed = SourceSharingChange {
        everyone: false,
        people: vec!["carol".into()],
        pairs: None,
    };
    root.library_add("plex".into(), "2".into(), None, Some(narrowed))
        .await
        .unwrap();
    root.library_add("plex".into(), "4".into(), None, None)
        .await
        .unwrap();
    let overview = root.libraries().await.unwrap();
    assert_eq!(
        shared_with(&overview, "plex:2"),
        (false, vec!["carol".to_owned()])
    );
    assert_eq!(shared_with(&overview, "plex:4"), (true, vec![]));
}

/// Review of P9-12: a source added narrowed to someone not here is not
/// added at all; before, it was added shared with everyone.
#[tokio::test]
async fn a_source_narrowed_to_someone_not_here_is_not_added() {
    use spoolframe_admin_api::SourceSharingChange;
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; }}
        libraries [ {{ name = "Movies"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]
        "#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("source-add-typo", &file).await;
    root.plex_server_set_paths("plex".into(), files_here(dir.as_ref(), &["Bambi"]))
        .await
        .unwrap();
    let typo = SourceSharingChange {
        everyone: false,
        people: vec!["carlo".into()],
        pairs: None,
    };
    let refused = root
        .library_add("plex".into(), "2".into(), None, Some(typo))
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
    let overview = root.libraries().await.unwrap();
    assert!(
        overview.libraries.iter().all(|l| l.id != "plex:2"),
        "{:?}",
        ids_of(&overview)
    );
}

/// The admin API over `file`, its first admin signed in, and a pair
/// that has a live grant of each of `granted`, written in the store as
/// any grant is.
async fn with_grants(
    test: &str,
    file: &str,
    granted: &[&str],
) -> (
    WsClient,
    spoolframe_server::store::Store,
    spoolframe_server::store::federation::PeerId,
    spoolframe_test_dir::TestDir,
) {
    use spoolframe_server::store::federation::NewPeer;
    let dir = crate::admin::state_dir(test).await;
    let (addr, store) = crate::settings::serve_syncing(
        dir.as_ref(),
        file,
        spoolframe_server::admin::Wizard::default(),
        false,
    )
    .await;
    let token = crate::admin::anonymous(addr)
        .await
        .setup(crate::admin::setup(
            crate::admin::CODE,
            "root",
            "correct horse",
        ))
        .await
        .unwrap()
        .token;
    let root = crate::admin::with_token(addr, &token).await;
    let peer = store
        .add_peer(
            NewPeer {
                server_id: &"pppppppppppppppp".parse().unwrap(),
                endpoint_id: &spoolframe_protocol::EndpointKey::from_bytes([7; 32]),
                display_name: "Bob's server",
                addrs: &[],
                relays: &[],
            },
            "root",
        )
        .await
        .unwrap();
    for library in granted {
        store
            .grant_library(&peer.id, &library.parse().unwrap(), "root")
            .await
            .unwrap();
    }
    (root, store, peer.id, dir)
}

/// The libraries pair `peer` has a live grant of, in `store`.
async fn granted(
    store: &spoolframe_server::store::Store,
    peer: &spoolframe_server::store::federation::PeerId,
) -> Vec<String> {
    store
        .live_grants(peer)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.library.to_string())
        .collect()
}

/// A source removed, or its Plex server removed, is shared with no pair
/// from then on, federation on or off.
#[tokio::test]
async fn removing_a_source_or_its_server_revokes_its_pairs_grants() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms("Cabin", &[(1, "movie", "Movies")], &[]).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; servers [ {{ id = "cabin"; url = "{}"; }} ] }}
        libraries [
            {{ name = "Movies"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
            {{ name = "Kids"; kind = "movies"; plex {{ server = "plex"; section = "2"; }} }},
            {{ name = "Cabin"; kind = "movies"; plex {{ server = "cabin"; section = "1"; }} }},
        ]
        "#,
        tower.uri(),
        cabin.uri()
    );
    let (root, store, peer, _dir) = with_grants(
        "source-remove-grants",
        &file,
        &["plex:1", "plex:2", "plex:cabin:1"],
    )
    .await;
    root.library_remove("plex:2".into()).await.unwrap();
    assert_eq!(granted(&store, &peer).await, ["plex:1", "plex:cabin:1"]);
    root.plex_server_remove("cabin".into()).await.unwrap();
    assert_eq!(granted(&store, &peer).await, ["plex:1"]);
}

/// A source added starts with the pairs the add names and no other,
/// whatever grants of its id the store held already (one written by an
/// earlier version, say), when the add names none or leaves pairs out.
#[tokio::test]
async fn an_added_source_starts_with_only_the_pairs_it_names() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; }}
        libraries [ {{ name = "Movies"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]
        "#,
        tower.uri()
    );
    let (root, store, peer, dir) =
        with_grants("source-add-grants", &file, &["plex:1", "plex:2", "plex:4"]).await;
    root.plex_server_set_paths(
        "plex".into(),
        files_here(dir.as_ref(), &["Bambi", "Baraka"]),
    )
    .await
    .unwrap();
    root.library_add("plex".into(), "2".into(), None, None)
        .await
        .unwrap();
    assert_eq!(granted(&store, &peer).await, ["plex:1", "plex:4"]);
    let none = spoolframe_admin_api::SourceSharingChange {
        everyone: true,
        people: vec![],
        pairs: Some(vec![]),
    };
    root.library_add("plex".into(), "4".into(), None, Some(none))
        .await
        .unwrap();
    assert_eq!(granted(&store, &peer).await, ["plex:1"]);
}

/// A stand-in Plex answer held until the test lets it go: it says when
/// a request reaches it, and answers once released. It runs on the mock
/// server's own thread, which only it holds while it waits.
struct Held {
    body: serde_json::Value,
    arrived: tokio::sync::mpsc::UnboundedSender<()>,
    released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl wiremock::Respond for Held {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let _ = self.arrived.send(());
        let (released, wake) = &*self.released;
        let held = released.lock().unwrap();
        // Not for ever: a test that fails before it lets go ends anyway.
        let _held = wake
            .wait_timeout_while(held, std::time::Duration::from_secs(30), |r| !*r)
            .unwrap();
        container(self.body.clone())
    }
}

/// Two adds of one source at once are taken one at a time: the second,
/// for everyone, starts while the first, narrowed to carol, waits on Plex.
/// When the first answers, its source is carol's alone, and the second is
/// refused.
#[tokio::test]
async fn two_adds_of_one_source_are_taken_one_at_a_time() {
    use spoolframe_admin_api::SourceSharingChange;
    use spoolframe_server::principal::{Actor, Principal};
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; }}
        libraries [ {{ name = "Movies"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]
        "#,
        tower.uri()
    );
    let (root, dir, _catalog, sharing) =
        crate::settings::served_watching("source-add-twice", &file).await;
    add_consumer(&root, "carol").await;
    root.plex_server_set_paths("plex".into(), files_here(dir.as_ref(), &["Bambi"]))
        .await
        .unwrap();
    // From now on Plex lists its sections only once the test lets it.
    let directories: Vec<_> = TOWER_SECTIONS
        .iter()
        .map(|(key, kind, title)| json!({ "key": key.to_string(), "type": kind, "title": title }))
        .collect();
    let (arrived, mut reached) = tokio::sync::mpsc::unbounded_channel();
    let released = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    Mock::given(method("GET"))
        .and(path("/library/sections"))
        .respond_with(Held {
            body: json!({ "Directory": directories }),
            arrived,
            released: released.clone(),
        })
        .with_priority(1)
        .mount(&tower)
        .await;
    let dave = Actor {
        principal: Principal::LocalUser(spoolframe_server::store::users::LocalUserId::generate()),
        admin: false,
        federated: false,
    };
    let kids: spoolframe_types::LibraryId = "plex:2".parse().unwrap();
    let root = Arc::new(root);
    let add = |everyone: bool, people: Vec<String>| {
        let root = root.clone();
        tokio::spawn(async move {
            root.library_add(
                "plex".into(),
                "2".into(),
                None,
                Some(SourceSharingChange {
                    everyone,
                    people,
                    pairs: None,
                }),
            )
            .await
        })
    };
    let narrowed = add(false, vec!["carol".into()]);
    // The first waits on Plex.
    reached.recv().await.unwrap();
    let everyone = add(true, vec![]);
    // The second goes as far as it can while the first waits: as far as
    // Plex too, or until its sharing is written, or not at all. A second
    // that writes nothing is waited for a while, then let be.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let written = !sharing.hidden_from(&dave).contains(&kids);
        if written || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            _ = reached.recv() => break,
            () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
    }
    {
        let (released, wake) = &*released;
        *released.lock().unwrap() = true;
        wake.notify_all();
    }
    assert_eq!(narrowed.await.unwrap().unwrap(), "plex:2");
    assert!(
        sharing.hidden_from(&dave).contains(&kids),
        "the first add's source is not carol's alone"
    );
    let second = everyone.await.unwrap();
    assert_eq!(code(second.unwrap_err()), error_code::INVALID_INPUT);
    assert!(sharing.hidden_from(&dave).contains(&kids));
}

/// Review of 0.21.3 (P9-12): a preview sheet is served within its
/// viewer's sources, as any image. Dave holds a sheet's key, as one told
/// of it or who guessed it; once Kids is narrowed away from him, the
/// sheet of its film is not found for him, and still is for alice.
#[tokio::test]
async fn a_preview_sheet_of_a_source_narrowed_away_is_not_found() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ] }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
          {{ name = "Kids"; kind = "movies"; plex {{ server = "plex"; section = "2"; }} }},
        ]
        "#,
        tower.uri()
    );
    let served = Served::start_with(
        "preview-narrowed",
        &file,
        ServerOptions {
            real_media: true,
            previews: crate::previews::on_play(),
            ..ServerOptions::default()
        },
    )
    .await;
    crate::previews::tiny_film_at(
        &served.server.dir.join("tower").join("Bambi.mkv"),
        60,
        "libx264",
    )
    .await;
    served.server.add_user("dave", "correct horse", None).await;
    let dave = served.server.client().await;
    dave.hello_with(None, Some(mkv_capabilities())).await;
    let dave_session = dave.login("dave", "correct horse").await;

    // Alice is shown Bambi's previews: the sheet's key.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let previews = loop {
        match served
            .call(Request::GetPreviews {
                id: media("plex:movie:21"),
            })
            .await
        {
            Response::Ok(Reply::Previews(previews)) => break previews,
            Response::Err(Error::PreviewsNotReady { .. }) => {}
            other => panic!("{other:?}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "previews not made in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let sheet = previews.sheets[0].clone();
    assert_eq!(sheet.namespace(), spoolframe_types::Namespace::Preview);
    let (before, _) = dave
        .artwork(&dave_session, sheet.clone(), ArtworkSize::Original)
        .await;
    assert!(matches!(before, ArtworkResponse::Ok(_)), "{before:?}");

    let alice = served
        .server
        .store
        .user_by_name("alice")
        .await
        .unwrap()
        .unwrap();
    let people = [Principal::LocalUser(alice.id).to_string()].into();
    served
        .server
        .sharing
        .set(&"plex:2".parse().unwrap(), false, &people, "root")
        .await
        .unwrap();

    let (refused, _) = dave
        .artwork(&dave_session, sheet.clone(), ArtworkSize::Original)
        .await;
    assert!(
        matches!(refused, ArtworkResponse::Err(Error::NotFound { .. })),
        "{refused:?}"
    );
    let (hers, _) = served
        .client
        .artwork(&served.session, sheet, ArtworkSize::Original)
        .await;
    assert!(matches!(hers, ArtworkResponse::Ok(_)), "{hers:?}");
    dave.close().await;
}

/// P9-12 in the web UI: a playlist shared with someone a source is
/// hidden from shows them neither that source's items nor its posters,
/// as their apps do.
#[tokio::test]
async fn a_web_ui_playlist_shows_nothing_of_a_source_hidden_from_its_viewer() {
    use spoolframe_admin_api::{
        MeApiClient, NewPlaylist, PlaylistEditOp, PlaylistKinds, PlaylistShare, PlaylistSharing,
        SourceSharingChange,
    };
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    // Bambi, in Kids, has a poster: what a mosaic would show.
    let mut bambi = film("21", 2, "Bambi", 400).metadata();
    bambi["thumb"] = json!("/library/metadata/21/thumb/1");
    Mock::given(method("GET"))
        .and(path("/library/metadata/21"))
        .respond_with(container(
            json!({ "librarySectionID": 2, "Metadata": [bambi] }),
        ))
        .with_priority(1)
        .mount(&tower)
        .await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let dir = crate::admin::state_dir("web-playlist-hidden-source").await;
    let (addr, _store) = crate::settings::serve_syncing_with(
        dir.as_ref(),
        &file,
        spoolframe_server::admin::Wizard::default(),
        false,
        true,
    )
    .await;
    let token = crate::admin::anonymous(addr)
        .await
        .setup(crate::admin::setup(
            crate::admin::CODE,
            "root",
            "correct horse",
        ))
        .await
        .unwrap()
        .token;
    let root = crate::admin::with_token(addr, &token).await;
    add_consumer(&root, "alice").await;
    add_consumer(&root, "bob").await;
    root.source_sharing_set(
        "plex:2".into(),
        SourceSharingChange {
            everyone: false,
            people: vec!["alice".into()],
            pairs: None,
        },
    )
    .await
    .unwrap();
    let signed_in = |name: &'static str| async move {
        let login = crate::admin::anonymous(addr)
            .await
            .login(spoolframe_admin_api::Credentials {
                username: name.into(),
                password: "correct horse".into(),
            })
            .await
            .unwrap();
        crate::admin::with_token(addr, &login.token).await
    };
    let alice = signed_in("alice").await;
    let bob = signed_in("bob").await;
    let bob_id = alice
        .playlist_share_candidates()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.display_name == "bob")
        .unwrap()
        .user_id;
    let made = alice
        .playlist_create(NewPlaylist {
            name: "Films".into(),
            kinds: PlaylistKinds {
                movies: true,
                episodes: false,
                tracks: false,
            },
            sharing: PlaylistSharing::Shared {
                with: vec![PlaylistShare {
                    user_id: bob_id,
                    can_edit: false,
                }],
            },
        })
        .await
        .unwrap();
    let placeholder = made.artwork.clone();
    alice
        .playlist_edit(
            made.id.clone(),
            made.revision,
            vec![PlaylistEditOp::Add {
                id: "plex:movie:21".into(),
                before: None,
            }],
        )
        .await
        .unwrap();
    let alices = alice.playlist(made.id.clone(), 0, 200).await.unwrap();
    assert_eq!(alices.entries.len(), 1);
    assert_ne!(alices.playlist.artwork, placeholder, "Bambi's poster");
    let bobs = bob.playlist(made.id.clone(), 0, 200).await.unwrap();
    assert!(bobs.entries.is_empty(), "{:?}", bobs.entries);
    assert_eq!(bobs.playlist.artwork, placeholder);
    let listed = bob.playlists().await.unwrap();
    let listed = listed.iter().find(|p| p.id == made.id).unwrap();
    assert_eq!(listed.artwork, placeholder);
}

/// Review of P9-12: Watch sync names each Plex server as Libraries does:
/// an unnamed first server by what it calls itself, not its host.
#[tokio::test]
async fn watch_sync_names_a_server_as_libraries_does() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, _dir) = admin_served("sync-server-name", &file).await;
    add_consumer(&root, "carol").await;
    let named = root.libraries().await.unwrap().servers[0].name.clone();
    assert_eq!(named, "Tower");
    let overview = root.plex_sync_overview().await.unwrap();
    let carol = overview
        .users
        .iter()
        .find(|u| u.username == "carol")
        .unwrap();
    assert_eq!(carol.directions[0].server_name, named);
}

/// P9-12: each person syncs Both ways on every Plex server until they or
/// an admin choose; the admin's overview and their own say the same.
#[tokio::test]
async fn each_person_s_sync_direction_is_shown_and_chosen_per_server() {
    use spoolframe_admin_api::{MeApiClient, SyncDirection};
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, _dir) = admin_served("sync-directions", &file).await;
    add_consumer(&root, "carol").await;
    let directions_of = async |name: &str| {
        let overview = root.plex_sync_overview().await.unwrap();
        let user = overview
            .users
            .into_iter()
            .find(|u| u.username == name)
            .unwrap();
        user.directions
            .into_iter()
            .map(|d| (d.server, d.direction))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        directions_of("carol").await,
        [("plex".to_owned(), SyncDirection::Both)]
    );
    root.user_plex_sync_set_direction("carol".into(), "plex".into(), SyncDirection::ToPlex)
        .await
        .unwrap();
    assert_eq!(
        directions_of("carol").await,
        [("plex".to_owned(), SyncDirection::ToPlex)]
    );
    // Root's own, through My profile.
    assert_eq!(
        root.plex_sync_directions().await.unwrap()[0].direction,
        SyncDirection::Both
    );
    root.plex_sync_set_direction("plex".into(), SyncDirection::Off)
        .await
        .unwrap();
    assert_eq!(
        directions_of("root").await,
        [("plex".to_owned(), SyncDirection::Off)]
    );
    let refused = root
        .plex_sync_set_direction("cabin".into(), SyncDirection::Off)
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::INVALID_INPUT);
}

/// Each library says which way it syncs (P3-12): PX-04's config syncs
/// the first server's libraries both ways until an admin says otherwise.
#[tokio::test]
async fn each_library_s_watch_sync_is_shown_and_chosen() {
    use spoolframe_admin_api::SyncDirection;
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; watch_sync {{ user = "andoriyu"; }} }}"#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("library-sync", &file).await;
    let syncs = |overview: &spoolframe_admin_api::LibrariesOverview| -> Vec<SyncDirection> {
        overview.libraries.iter().map(|l| l.sync).collect()
    };
    assert_eq!(
        syncs(&root.libraries().await.unwrap()),
        [SyncDirection::Both; 4]
    );
    root.library_set_sync("plex:2".into(), SyncDirection::FromPlex)
        .await
        .unwrap();
    assert_eq!(
        syncs(&root.libraries().await.unwrap()),
        [
            SyncDirection::Both,
            SyncDirection::FromPlex,
            SyncDirection::Both,
            SyncDirection::Both
        ]
    );
    let saved = std::fs::read_to_string(dir.as_ref().join("runtime.ucl")).unwrap();
    assert!(saved.contains("sync = \"from_plex\";"), "{saved}");
    // Only the one chosen says so: the others keep following the default.
    assert_eq!(saved.matches("sync =").count(), 1, "{saved}");

    // P9-12: without PX-04's owner too, every library takes part until
    // it is left out; which way is each person's.
    let plain = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, _dir) = admin_served("library-sync-off", &plain).await;
    assert_eq!(
        syncs(&root.libraries().await.unwrap()),
        [SyncDirection::Both; 4]
    );
}

#[tokio::test]
async fn a_second_plex_server_is_added_with_its_own_token_and_removed_with_its_libraries() {
    let tower = pms_with("Tower", TOWER_SECTIONS, TOWER_FILMS, Some("t0k")).await;
    let cabin = pms_with(
        "Cabin",
        &[(1, "movie", "Movies"), (2, "photo", "Photos")],
        &[film("11", 1, "Arrival", 200)],
        Some("t0k"),
    )
    .await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let (_addr, root, dir) = admin_served("add-server", &file).await;
    root.setting_set("plex.token".into(), json!("t0k"))
        .await
        .unwrap();

    let wrong = root.plex_server_add(cabin.uri(), Some("nope".into())).await;
    assert_eq!(code(wrong.unwrap_err()), error_code::UNAVAILABLE);
    // Its own token, given: the first server's is never sent to another
    // URL by itself (PX-09 B-2).
    let added = root
        .plex_server_add(cabin.uri(), Some("t0k".into()))
        .await
        .unwrap();
    assert_eq!((added.id.as_str(), added.name.as_str()), ("cabin", "Cabin"));
    assert!(added.status.reachable && added.token_set);
    assert_eq!(added.status.unsupported[0].title, "Photos");
    let secret = dir.as_ref().join("secrets").join("plex-token-cabin");
    assert_eq!(crate::support::read_secret(&secret), "t0k");
    let twice = root.plex_server_add(cabin.uri(), Some("t0k".into())).await;
    assert_eq!(code(twice.unwrap_err()), error_code::INVALID_INPUT);

    root.plex_server_set_paths("cabin".into(), files_here(dir.as_ref(), &["Arrival"]))
        .await
        .unwrap();
    let id = root
        .library_add(
            "cabin".into(),
            "1".into(),
            Some("Cabin movies".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(id, "plex:cabin:1");
    let photos = root
        .library_add("cabin".into(), "2".into(), None, None)
        .await;
    assert_eq!(code(photos.unwrap_err()), error_code::INVALID_INPUT);
    let overview = root.libraries().await.unwrap();
    let library = overview.libraries.iter().find(|l| l.id == id).unwrap();
    assert_eq!(library.server_name, "Cabin");
    assert_eq!(library.items, Some(1));

    let first = root.plex_server_remove("plex".into()).await;
    assert_eq!(code(first.unwrap_err()), error_code::INVALID_INPUT);
    root.plex_server_remove("cabin".into()).await.unwrap();
    let overview = root.libraries().await.unwrap();
    assert_eq!(overview.servers.len(), 1);
    assert!(overview.libraries.iter().all(|l| l.server == "plex"));
    assert!(!secret.exists());
}

/// Whether alice has watched `id`, as a client is told.
async fn watched(served: &Served, id: &str) -> bool {
    match served.item(id).await.unwrap() {
        Item::Movie(m) => m.playback.watched,
        other => panic!("not a movie: {other:?}"),
    }
}

#[tokio::test]
async fn the_first_plex_server_is_removed_only_when_alone_and_its_watch_state_is_kept() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[film("11", 1, "Arrival", 200)],
    )
    .await;
    // Set up as the wizard does: nothing in the file, the server added at
    // run time.
    let served = Served::start("remove-first", "").await;
    let settings = &served.settings;
    let first = settings
        .plex_server_add(&tower.uri(), None, "root")
        .await
        .unwrap();
    assert_eq!(first, "plex");
    let watch = Request::MarkWatched {
        id: media("plex:movie:11"),
    };
    assert_eq!(served.call(watch).await, Response::Ok(Reply::Done));
    assert!(watched(&served, "plex:movie:11").await);

    // Another server's items would answer to the first one's ids if it
    // became the first: refused while there is one, with the reason.
    settings
        .plex_server_add(&cabin.uri(), None, "root")
        .await
        .unwrap();
    let refused = settings
        .plex_server_remove("plex", "root")
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("Cabin"), "{refused}");
    assert!(watched(&served, "plex:movie:11").await);

    // Alone, it goes, and the server is not set up again.
    settings.plex_server_remove("cabin", "root").await.unwrap();
    settings.plex_server_remove("plex", "root").await.unwrap();
    assert!(matches!(
        served.call(Request::Libraries).await,
        Response::Err(Error::NotSetUp)
    ));
    let runtime = std::fs::read_to_string(served.server.dir.join("runtime.ucl")).unwrap();
    assert!(!runtime.contains("plex"), "{runtime}");
    // Its watch state is kept, under the ids its items had.
    let alice = served
        .server
        .store
        .password_login("alice")
        .await
        .unwrap()
        .unwrap();
    let kept = served
        .server
        .store
        .all_watch(Principal::LocalUser(alice.id))
        .await
        .unwrap();
    assert_eq!(
        kept.iter()
            .map(|r| (r.media_id.to_string(), r.watched))
            .collect::<Vec<_>>(),
        [("plex:movie:11".to_owned(), true)]
    );

    // Added back, it is where it was.
    settings
        .plex_server_add(&tower.uri(), None, "root")
        .await
        .unwrap();
    assert!(watched(&served, "plex:movie:11").await);
}

#[tokio::test]
async fn the_first_plex_server_a_config_file_names_is_not_removed_at_run_time() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let served = Served::start("remove-first-file", &file).await;
    let refused = served
        .settings
        .plex_server_remove("plex", "root")
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("config file"), "{refused}");
    assert_eq!(served.libraries().await.len(), 4);
}

#[tokio::test]
async fn a_plex_server_that_is_down_is_an_answer_in_the_overview() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cabin = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let file = two_servers(&cabin, FILMS_AND_CABIN)
        .replace("{tower}", &tower.uri())
        .replace("{dir}", "/nonexistent");
    let (_addr, root, _dir) = admin_served("server-down-overview", &file).await;
    let overview = root.libraries().await.unwrap();
    let cabin = &overview.servers[1];
    assert!(!cabin.status.reachable);
    assert_eq!(cabin.name, "Cabin");
    let [films, cabin_movies] = overview.libraries.as_slice() else {
        panic!("{overview:?}");
    };
    assert_eq!((films.items, films.error.as_ref()), (Some(1), None));
    assert_eq!(cabin_movies.name, "Cabin movies");
    assert!(cabin_movies.error.is_some() && cabin_movies.items.is_none());
}

#[tokio::test]
async fn a_down_server_s_libraries_keep_the_plex_titles_it_last_gave_after_a_restart() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms("Cabin", &[(1, "movie", "Cabin films")], &[]).await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN)
        .replace("{tower}", &tower.uri())
        .replace("{dir}", "/nonexistent");
    let (_addr, root, dir) = admin_served("titles-kept", &file).await;
    let titles = |o: &spoolframe_admin_api::LibrariesOverview| {
        o.libraries
            .iter()
            .map(|l| l.plex_title.clone())
            .collect::<Vec<_>>()
    };
    let up = root.libraries().await.unwrap();
    assert_eq!(
        titles(&up),
        [Some("Movies".to_owned()), Some("Cabin films".to_owned())]
    );

    // Cabin stops answering, and the server starts again.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&cabin)
        .await;
    let addr = crate::settings::serve_in(dir.as_ref(), &file, Default::default()).await;
    let anonymous = crate::admin::anonymous(addr).await;
    let login = spoolframe_admin_api::MeApiClient::login(
        &anonymous,
        crate::admin::creds("root", "correct horse"),
    )
    .await
    .unwrap();
    let root = crate::admin::with_token(addr, &login.token).await;
    let down = root.libraries().await.unwrap();
    assert!(!down.servers[1].status.reachable);
    assert_eq!(
        titles(&down),
        [Some("Movies".to_owned()), Some("Cabin films".to_owned())]
    );
}

#[tokio::test]
async fn libraries_and_servers_a_locked_file_sets_are_not_changed() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms("Cabin", &[(1, "movie", "Movies")], &[]).await;
    let file = format!(
        r#"locked = true;
        plex {{ url = "{}"; servers [ {{ id = "attic"; url = "http://127.0.0.1:9"; }} ] }}
        libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("locked-libraries", &file).await;
    assert!(root.libraries().await.unwrap().locked);
    let renamed = root.library_rename("plex:1".into(), "Mine".into()).await;
    assert_eq!(code(renamed.unwrap_err()), error_code::SETTING_LOCKED);
    let added = root.plex_server_add(cabin.uri(), Some("t0k".into())).await;
    assert_eq!(code(added.unwrap_err()), error_code::SETTING_LOCKED);
    // Nor is its token kept.
    assert!(
        !dir.as_ref()
            .join("secrets")
            .join("plex-token-cabin")
            .exists()
    );
}

#[tokio::test]
async fn a_library_about_to_be_added_has_its_paths_checked_first() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; }}
        libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("check-before-adding", &file).await;
    let media = dir.as_ref().join("media");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("Baraka.mkv"), b"film").unwrap();
    let mapping = spoolframe_admin_api::PathMappingEntry {
        library: None,
        from: "/data".into(),
        to: media.display().to_string(),
    };
    // Documentaries (4) is not a library yet.
    let checked = root
        .plex_path_try(vec![mapping.clone()], None, Some(vec!["4".into()]))
        .await
        .unwrap();
    let found: Vec<_> = checked
        .iter()
        .map(|c| (c.library.as_str(), c.ok, c.checked))
        .collect();
    assert_eq!(found, [("Documentaries", 1, 1)]);
    // Without sections: the libraries served.
    let served = root.plex_path_try(vec![mapping], None, None).await.unwrap();
    assert_eq!(served[0].library, "Movies");
}

/// Spoolframe plays the files itself: a library none of whose sample
/// files is on this machine is refused, saying which folder to mount,
/// and added once its files are found here.
#[tokio::test]
async fn a_library_whose_files_are_not_on_this_machine_is_not_added() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; }}
        libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("not-on-this-machine", &file).await;

    // Documentaries (4) is Baraka, at /data/Baraka.mkv: not here.
    let refused = root
        .library_add("plex".into(), "4".into(), None, None)
        .await
        .unwrap_err();
    let jsonrpsee::core::ClientError::Call(e) = refused else {
        panic!("not a call error: {refused}");
    };
    assert_eq!(
        (e.code(), e.message()),
        (
            error_code::INVALID_INPUT,
            "Documentaries can't be added: its sample file is not on this machine. \
             Mount its folder here, or map it to where it is."
        )
    );
    assert_eq!(root.libraries().await.unwrap().libraries.len(), 1);

    // Mapped to where it is here: added.
    root.plex_server_set_paths("plex".into(), files_here(dir.as_ref(), &["Baraka"]))
        .await
        .unwrap();
    let id = root
        .library_add("plex".into(), "4".into(), None, None)
        .await
        .unwrap();
    assert_eq!(id, "plex:4");
}

/// Plex's own preview index of a part (P3-13), on the Plex server the
/// film is on: read from there, and nothing is decoded (there is no
/// ffmpeg to decode with).
#[tokio::test]
async fn a_film_s_previews_come_from_its_own_plex_server_s_index() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let arrival = Film {
        indexed_part: Some(7001),
        ..film("11", 1, "Arrival", 200)
    };
    let cabin = pms("Cabin", &[(1, "movie", "Movies")], &[arrival]).await;
    let bif = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../spoolframe-plex/tests/fixtures/index-sd-trimmed.bif"
    ))
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/library/parts/7001/indexes/sd"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(bif, "application/octet-stream"))
        .expect(1)
        .mount(&cabin)
        .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let options = ServerOptions {
        previews: spoolframe_server::previews::PreviewSettings {
            when: spoolframe_server::previews::When::OnPlay,
            interval: std::time::Duration::from_secs(10),
            cache_limit_bytes: 1 << 30,
            memory_limit_bytes: 16 << 20,
            workers: 1,
        },
        previews_ffmpeg: "/nonexistent/ffmpeg".into(),
        ..ServerOptions::default()
    };
    let served = Served::start_with("previews-from-plex", &file, options).await;
    served.write_film("cabin", "Arrival", 1000);
    let request = || Request::GetPreviews {
        id: media("plex:movie:cabin:11"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let previews = loop {
        match served.call(request()).await {
            Response::Ok(Reply::Previews(previews)) => break previews,
            Response::Err(Error::PreviewsNotReady { .. }) => {}
            other => panic!("{other:?}"),
        }
        assert!(std::time::Instant::now() < deadline, "no previews");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    // The index's frames are 320 × 132, and 4 s long: one tile at 10 s.
    assert_eq!((previews.tile_width, previews.tile_height), (320, 132));
    assert_eq!(previews.count, 1);
}

/// Server › Media paths' last check (P3-18) stands while what it read is
/// the same: a reorder of the libraries keeps it, and so does a restart;
/// a changed mapping drops it.
#[tokio::test]
async fn the_last_path_check_outlives_a_reorder_and_a_restart_but_not_a_new_mapping() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; path_mapping = [ {{ from = "/data"; to = "/mnt"; }} ]; }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
          {{ name = "Docs"; kind = "movies"; plex {{ server = "plex"; section = "4"; }} }},
        ]"#,
        tower.uri()
    );
    let (_addr, root, dir) = admin_served("last-check-kept", &file).await;
    let run = root.plex_check_paths(None).await.unwrap();
    assert_eq!(
        root.plex_last_path_check().await.unwrap(),
        Some(run.clone())
    );

    root.library_move("plex:4".into(), 0).await.unwrap();
    assert_eq!(
        root.plex_last_path_check().await.unwrap(),
        Some(run.clone()),
        "a reorder dropped it"
    );

    let again = crate::settings::serve_in(dir.as_ref(), &file, Default::default()).await;
    let anonymous = crate::admin::anonymous(again).await;
    let login = spoolframe_admin_api::MeApiClient::login(
        &anonymous,
        crate::admin::creds("root", "correct horse"),
    )
    .await
    .unwrap();
    let restarted = crate::admin::with_token(again, &login.token).await;
    assert_eq!(
        restarted.plex_last_path_check().await.unwrap(),
        Some(run),
        "a restart dropped it"
    );
    let kept = dir.as_ref().join("last-path-check.json");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&kept).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);

    restarted
        .setting_set(
            "plex.path_mapping".into(),
            json!([{ "from": "/data", "to": "/elsewhere" }]),
        )
        .await
        .unwrap();
    assert_eq!(restarted.plex_last_path_check().await.unwrap(), None);
}

/// A 1 px PNG: a person's photo, as the PMS's transcoder answers it.
fn png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(1, 1)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

/// An item read over the protocol carries what its page shows: the day
/// it came out, and its cast with ids that list each person's items and
/// photos that come over the artwork stream. On a second Plex server, so
/// every id in the cast must name it.
#[tokio::test]
async fn an_item_read_carries_its_cast_and_release_date() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[film("11", 1, "Arrival", 200)],
    )
    .await;
    // Arrival's own response, with its people, over the listing's.
    let mut arrival = film("11", 1, "Arrival", 200).metadata();
    arrival["originallyAvailableAt"] = json!("2016-11-11");
    arrival["Role"] = json!([{
        "id": 4089, "filter": "actor=4089", "tag": "Amy Adams",
        "role": "Louise Banks",
        "thumb": "https://metadata-static.plex.tv/3/people/3a9f.jpg",
    }]);
    arrival["Director"] = json!([{
        "id": 20470, "filter": "director=20470", "tag": "Denis Villeneuve",
    }]);
    Mock::given(method("GET"))
        .and(path("/library/metadata/11"))
        .respond_with(container(
            json!({ "librarySectionID": 1, "Metadata": [arrival] }),
        ))
        .with_priority(1)
        .mount(&cabin)
        .await;
    Mock::given(method("GET"))
        .and(path("/photo/:/transcode"))
        .and(query_param(
            "url",
            "https://metadata-static.plex.tv/3/people/3a9f.jpg",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(png(), "image/png"))
        .expect(1)
        .mount(&cabin)
        .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("item-cast", &file).await;

    let Item::Movie(movie) = served.item("plex:movie:cabin:11").await.unwrap() else {
        panic!("not a movie");
    };
    assert_eq!(
        (movie.year, movie.release_date),
        (Some(2016), CalendarDate::new(2016, 11, 11))
    );
    let cast: Vec<_> = movie
        .cast
        .iter()
        .map(|c| {
            (
                c.id.to_string(),
                c.name.as_str(),
                c.role,
                c.character.as_deref(),
                c.photo.as_ref().map(ToString::to_string),
            )
        })
        .collect();
    assert_eq!(
        cast,
        [
            (
                "plex:cabin:actor-4089".to_owned(),
                "Amy Adams",
                PersonRole::Actor,
                Some("Louise Banks"),
                Some("plex:cabin:/metadata-static/3/people/3a9f.jpg".to_owned()),
            ),
            (
                "plex:cabin:director-20470".to_owned(),
                "Denis Villeneuve",
                PersonRole::Director,
                None,
                None,
            ),
        ]
    );

    // "Their items", from the cast member's id.
    let request = Request::PersonItems {
        person: movie.cast[0].id.clone(),
        offset: 0,
        limit: 10,
    };
    let Response::Ok(Reply::Items { items, .. }) = served.call(request).await else {
        panic!("no items");
    };
    assert_eq!(ids(&items), ["plex:movie:cabin:11"]);

    // Their photo, over the artwork stream.
    let photo = movie.cast[0].photo.clone().unwrap();
    let (response, bytes) = served
        .client
        .artwork(&served.session, photo, ArtworkSize::Original)
        .await;
    assert!(matches!(response, ArtworkResponse::Ok(_)), "{response:?}");
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 1);
}

/// P9-12: Tower's Films (`plex:1`) and Kids (`plex:2`), with alice, bob
/// and an admin, carol, signed in; Kids narrowed to alice.
async fn kids_for_alice(test: &str) -> (Served, TestClient, SessionId, TestClient, SessionId) {
    let (_tower, served, bob, bob_session, carol, carol_session) = kids_on_tower(test).await;
    (served, bob, bob_session, carol, carol_session)
}

/// [`kids_for_alice`], with Tower's stand-in, kept for as long as the
/// test asks it.
async fn kids_on_tower(
    test: &str,
) -> (
    MockServer,
    Served,
    TestClient,
    SessionId,
    TestClient,
    SessionId,
) {
    kids_on_tower_with(test, ServerOptions::default()).await
}

/// [`kids_on_tower`], the server run as `options` say.
async fn kids_on_tower_with(
    test: &str,
    options: ServerOptions,
) -> (
    MockServer,
    Served,
    TestClient,
    SessionId,
    TestClient,
    SessionId,
) {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ] }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
          {{ name = "Kids"; kind = "movies"; plex {{ server = "plex"; section = "2"; }} }},
        ]
        "#,
        tower.uri()
    );
    let served = Served::start_with(test, &file, options).await;
    served.server.add_user("bob", "correct horse", None).await;
    let phc = spoolframe_server::auth::hash_password("correct horse")
        .await
        .unwrap();
    served
        .server
        .store
        .add_user("carol", None, &phc, spoolframe_types::Role::Admin)
        .await
        .unwrap();
    let alice = served
        .server
        .store
        .user_by_name("alice")
        .await
        .unwrap()
        .unwrap();
    let people = [Principal::LocalUser(alice.id).to_string()].into();
    served
        .server
        .sharing
        .set(&"plex:2".parse().unwrap(), false, &people, "carol")
        .await
        .unwrap();
    let signed_in = async |name: &str| {
        let client = served.server.client().await;
        client.hello_with(None, Some(mkv_capabilities())).await;
        let session = client.login(name, "correct horse").await;
        (client, session)
    };
    let (bob, bob_session) = signed_in("bob").await;
    let (carol, carol_session) = signed_in("carol").await;
    (tower, served, bob, bob_session, carol, carol_session)
}

async fn libraries_of(client: &TestClient, session: &SessionId) -> Vec<String> {
    match client.call(Some(session), Request::Libraries).await {
        Response::Ok(Reply::Libraries { libraries }) => {
            libraries.iter().map(|l| l.id.to_string()).collect()
        }
        other => panic!("{other:?}"),
    }
}

/// P9-12: a source narrowed to alice is listed to her and to an admin,
/// and to nobody else; its items, search hits and Home rows are not
/// served to them either.
#[tokio::test]
async fn a_narrowed_source_is_hidden_from_all_but_its_people() {
    let (served, bob, bob_session, carol, carol_session) = kids_for_alice("sharing-hidden").await;
    assert_eq!(served.libraries().await.len(), 2);
    assert_eq!(
        libraries_of(&carol, &carol_session).await,
        ["plex:1", "plex:2"]
    );
    assert_eq!(libraries_of(&bob, &bob_session).await, ["plex:1"]);

    let as_bob = async |request: Request| bob.call(Some(&bob_session), request).await;
    let items = Request::Items {
        library: "plex:2".parse().unwrap(),
        offset: 0,
        limit: 50,
        sort: None,
        filter: None,
    };
    assert!(matches!(as_bob(items).await, Response::Err(_)));
    assert!(matches!(
        as_bob(Request::Item {
            id: media("plex:movie:21")
        })
        .await,
        Response::Err(_)
    ));
    let search = SearchRequest {
        kind: Some(SearchKind::Movies),
        ..support::search("a")
    };
    let Response::Ok(Reply::Search(found)) = as_bob(Request::Search(search)).await else {
        panic!("bob cannot search")
    };
    assert_eq!(ids(&found.groups[0].items), ["plex:movie:11"]);
    let Response::Ok(Reply::Home(home)) = as_bob(Request::Home).await else {
        panic!("bob has no Home")
    };
    let shown: Vec<String> = home
        .recently_added
        .iter()
        .map(|item| item.id().to_string())
        .collect();
    assert!(!shown.contains(&"plex:movie:21".to_owned()), "{shown:?}");
    // alice still has both.
    assert_eq!(
        ids(&[served.item("plex:movie:21").await.unwrap()]),
        ["plex:movie:21"]
    );
}

/// P9-12: what MCP's tools read for a user is served as their apps are,
/// without the sources narrowed away from them: a narrowed source's
/// items are neither found nor read, nor in their watch history.
#[tokio::test]
async fn mcp_tools_do_not_serve_a_source_narrowed_away_from_the_user() {
    let (served, ..) = kids_for_alice("sharing-mcp").await;
    let bob = served
        .server
        .store
        .user_by_name("bob")
        .await
        .unwrap()
        .unwrap();
    served
        .server
        .store
        .save_watch(
            Principal::LocalUser(bob.id),
            WatchUpdate {
                media_id: &"plex:movie:21".parse().unwrap(),
                show_id: None,
                external_ids: &[],
                show_ids: &[],
                position_ms: Some(60_000),
                duration_ms: Some(400_000),
                watched: false,
                unhide: false,
            },
        )
        .await
        .unwrap();
    let addr = crate::mcp::serve_beside(&served.server, served.server.served.clone()).await;
    let mcp = crate::mcp::Mcp::connect(addr, "bob", &["library:read"]).await;

    let found = mcp
        .call("search", json!({ "query": "bambi" }))
        .await
        .unwrap();
    assert!(!found.to_string().contains("plex:movie:21"), "{found}");
    let item = mcp.call("get_item", json!({ "id": "plex:movie:21" })).await;
    assert!(item.unwrap_err().contains("not in the library"));
    let history = mcp.call("watch_history", json!({})).await.unwrap();
    assert!(!history.to_string().contains("plex:movie:21"), "{history}");
    let recent = mcp.call("list_recent", json!({})).await.unwrap();
    assert!(!recent.to_string().contains("plex:movie:21"), "{recent}");
}

/// P9-12: MCP's watch history is paged and counted over what the user
/// may see: a newer row in a source narrowed away from them neither
/// takes a place on the page nor counts in the total.
#[tokio::test]
async fn mcp_watch_history_pages_and_counts_only_what_the_user_sees() {
    let (served, ..) = kids_for_alice("sharing-mcp-history").await;
    let bob = served
        .server
        .store
        .user_by_name("bob")
        .await
        .unwrap()
        .unwrap();
    // Alien (Films) watched first, Bambi (Kids, alice's alone) after.
    for (media_id, at) in [("plex:movie:11", 1_000), ("plex:movie:21", 2_000)] {
        let media_id = &media_id.parse().unwrap();
        served
            .server
            .store
            .save_watch_at(
                Principal::LocalUser(bob.id),
                WatchUpdate {
                    media_id,
                    show_id: None,
                    external_ids: &[],
                    show_ids: &[],
                    position_ms: Some(60_000),
                    duration_ms: Some(400_000),
                    watched: false,
                    unhide: false,
                },
                at,
            )
            .await
            .unwrap();
    }
    let addr = crate::mcp::serve_beside(&served.server, served.server.served.clone()).await;
    let mcp = crate::mcp::Mcp::connect(addr, "bob", &["library:read"]).await;

    let page = mcp
        .call("watch_history", json!({ "limit": 1 }))
        .await
        .unwrap();
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["plex:movie:11"], "{page}");
    assert_eq!(page["total"], 1, "{page}");
}

/// P9-12: a `meta:` id from a client that did not name
/// `spoolframe:meta-libraries` names nothing.
#[tokio::test]
async fn a_meta_library_is_not_found_for_an_older_client() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; }} libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let served = Served::start("meta-older-client", &file).await;
    assert!(matches!(
        served.items("meta:movies").await,
        Err(Error::NotFound { .. })
    ));
}

/// P9-12: narrowing a source tells the connections of whoever lost it
/// `LibrariesChanged`, and ends their open playbacks of its items; an
/// admin's play on.
#[tokio::test]
async fn narrowing_a_source_tells_and_ends_the_playbacks_of_who_lost_it() {
    use spoolframe_protocol::Event;
    use spoolframe_protocol::codec::read_frame;
    use spoolframe_protocol::streams::uni;
    use tokio::io::AsyncReadExt;
    let (served, _bob, _, carol, carol_session) = kids_for_alice("sharing-narrowed").await;
    served.write_film("tower", "Bambi", 1000);
    let mut events = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        served.client.conn.accept_uni(),
    )
    .await
    .expect("no events stream within 5 s")
    .unwrap();
    assert_eq!(events.read_u8().await.unwrap(), uni::EVENTS);
    served.play("plex:movie:21").await;
    let start = Request::StartPlayback {
        id: media("plex:movie:21"),
        selection: None,
        start_ms: None,
        bitmap: Default::default(),
        quality: Default::default(),
        display: None,
        capabilities: None,
        onward_share: None,
        source: None,
    };
    assert!(matches!(
        carol.call(Some(&carol_session), start).await,
        Response::Ok(Reply::PlaybackStarted { .. })
    ));
    // Kids is narrowed to nobody: alice loses it.
    served
        .server
        .sharing
        .set(
            &"plex:2".parse().unwrap(),
            false,
            &Default::default(),
            "carol",
        )
        .await
        .unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let event = read_frame::<_, Event>(&mut events).await.unwrap();
            if !matches!(event, Event::ServerAddresses { .. }) {
                return event;
            }
        }
    })
    .await
    .expect("no event within 10 s");
    assert_eq!(next, Event::LibrariesChanged);
    let playbacks = &served.server.debug.playbacks;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while playbacks.ended().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice's playback ends at once");
    let ended = playbacks.ended();
    assert_eq!(ended.len(), 1, "carol's plays on");
    assert_eq!(ended[0].why, EndReason::AccessRemoved);
    assert_eq!(served.libraries().await.len(), 1);
}

/// P9-12: Tower's Films and Cabin's movies, and a client that names
/// `spoolframe:meta-libraries`, signed in as alice.
async fn meta_client(test: &str) -> (Served, TestClient, SessionId) {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[
            film("21", 1, "Annie Hall", 300),
            film("22", 1, "Brazil", 50),
        ],
    )
    .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start(test, &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    // Kept alive by the mock servers' owners: leaked for the test's length.
    std::mem::forget((tower, cabin));
    (served, client, session)
}

async fn meta_items(
    client: &TestClient,
    session: &SessionId,
    offset: u32,
    limit: u32,
    sort: Option<spoolframe_types::ItemSort>,
) -> Result<(Vec<String>, u32), Error> {
    let request = Request::Items {
        library: "meta:movies".parse().unwrap(),
        offset,
        limit,
        sort,
        filter: None,
    };
    match client.call(Some(session), request).await {
        Response::Ok(Reply::Items { items, total, .. }) => Ok((ids(&items), total)),
        Response::Err(e) => Err(e),
        other => panic!("{other:?}"),
    }
}

/// P9-12: a client that names the feature sees one Movies library made of
/// both servers' movie libraries, each named with its server; an older
/// client still sees each library.
#[tokio::test]
async fn a_meta_client_sees_movies_made_of_its_sources() {
    let (served, client, session) = meta_client("meta-libraries").await;
    let Response::Ok(Reply::Libraries { libraries }) =
        client.call(Some(&session), Request::Libraries).await
    else {
        panic!("no libraries")
    };
    assert_eq!(libraries.len(), 1, "{libraries:?}");
    let movies = &libraries[0];
    assert_eq!(
        (movies.id.to_string(), movies.title.as_str()),
        ("meta:movies".to_owned(), "Movies")
    );
    let sources: Vec<(String, &str, &str)> = movies
        .sources
        .iter()
        .map(|s| (s.id.to_string(), s.title.as_str(), s.server.as_str()))
        .collect();
    assert_eq!(
        sources,
        [
            ("plex:1".to_owned(), "Films", "Tower"),
            ("plex:cabin:1".to_owned(), "Cabin movies", "Cabin"),
        ]
    );
    assert_eq!(served.libraries().await.len(), 2);
}

/// Review of PR #80 (sf-linux on Nimble): a source of a Plex server the
/// config does not name is labelled with what the server calls itself,
/// as Libraries and Watch sync label it, never its address's host; in
/// the meta library's sources and in its filter values alike.
#[tokio::test]
async fn an_unnamed_server_s_source_is_labelled_by_its_own_name() {
    let tower = pms("fulcrum-ng", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"
        plex {{ url = "{}"; path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ] }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
        ]
        "#,
        tower.uri()
    );
    let served = Served::start("meta-friendly-name", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let Response::Ok(Reply::Libraries { libraries }) =
        client.call(Some(&session), Request::Libraries).await
    else {
        panic!("no libraries")
    };
    let servers: Vec<&str> = libraries[0]
        .sources
        .iter()
        .map(|s| s.server.as_str())
        .collect();
    assert_eq!(servers, ["fulcrum-ng"]);
    let Response::Ok(Reply::ItemFilterValues { values }) = client
        .call(
            Some(&session),
            Request::ItemFilterValues {
                library: "meta:movies".parse().unwrap(),
                scope: None,
            },
        )
        .await
    else {
        panic!("no filter values")
    };
    assert_eq!(values.sources[0].server, "fulcrum-ng");
}

/// P9-12: a meta library's items are its sources' merged in title order,
/// the total summed, and a page is cut from the merge.
#[tokio::test]
async fn a_meta_library_merges_its_sources_items() {
    let (_served, client, session) = meta_client("meta-items").await;
    let all = meta_items(&client, &session, 0, 50, None).await.unwrap();
    assert_eq!(
        all,
        (
            vec![
                "plex:movie:11".to_owned(),
                "plex:movie:cabin:21".to_owned(),
                "plex:movie:cabin:22".to_owned(),
            ],
            3
        )
    );
    let second = meta_items(&client, &session, 1, 1, None).await.unwrap();
    assert_eq!(second.0, ["plex:movie:cabin:21"]);
}

/// Review of P9-12: Plex orders each source by its `titleSort`, which
/// may disagree with its title ("Zebra", sorted as "aaa"). A meta
/// library's pages then neither repeat nor skip an item, and match its
/// walk: a sort by last played, never played, pages the same order.
#[tokio::test]
async fn a_meta_library_pages_in_each_source_s_own_order() {
    let a = pms(
        "Tower",
        &[(1, "movie", "Films")],
        &[
            Film {
                title_sort: Some("aaa"),
                ..film("11", 1, "Zebra", 100)
            },
            film("12", 1, "B", 100),
            film("13", 1, "C", 100),
            film("14", 1, "D", 100),
        ],
    )
    .await;
    let b = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[film("21", 1, "M", 100), film("22", 1, "N", 100)],
    )
    .await;
    let file = two_servers(&b.uri(), FILMS_AND_CABIN).replace("{tower}", &a.uri());
    let served = Served::start("meta-own-order", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let mut paged = Vec::new();
    for offset in (0..6).step_by(2) {
        let (page, total) = meta_items(&client, &session, offset, 2, None)
            .await
            .unwrap();
        assert_eq!(total, 6);
        paged.extend(page);
    }
    assert_eq!(
        paged,
        [
            "plex:movie:11",
            "plex:movie:12",
            "plex:movie:13",
            "plex:movie:14",
            "plex:movie:cabin:21",
            "plex:movie:cabin:22",
        ]
    );
    let walked = meta_items(
        &client,
        &session,
        0,
        50,
        Some(spoolframe_types::ItemSort {
            key: spoolframe_types::SortKey::LastPlayed,
            descending: true,
        }),
    )
    .await
    .unwrap();
    assert_eq!(walked.0, paged);
    std::mem::forget((a, b));
}

/// Review of P9-12: paging through a meta library walks each source
/// once, not once a page.
#[tokio::test]
async fn paging_a_meta_library_walks_each_source_once() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[
            film("21", 1, "Annie Hall", 300),
            film("22", 1, "Brazil", 50),
        ],
    )
    .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("meta-walk-kept", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let listings = || async {
        tower
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/library/sections/1/all")
            .count()
    };
    meta_items(&client, &session, 0, 1, None).await.unwrap();
    let first = listings().await;
    assert!(first > 0);
    for offset in 1..3 {
        meta_items(&client, &session, offset, 1, None)
            .await
            .unwrap();
    }
    assert_eq!(listings().await, first, "each page walked Tower again");
}

/// A meta library of one source is asked of Plex as a page: one listing
/// of that page, with its items, and no walk of the whole section nor
/// items asked for by id. The page is the same as before.
#[tokio::test]
async fn a_one_source_meta_library_asks_plex_once_a_page() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let file = format!(
        r#"plex {{ url = "{}"; }} libraries [ {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }} ]"#,
        tower.uri()
    );
    let served = Served::start("meta-one-source", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let page = meta_items(&client, &session, 0, 20, None).await.unwrap();
    assert_eq!(page, (vec!["plex:movie:11".to_owned()], 1));
    let asked = tower.received_requests().await.unwrap();
    let listings: Vec<_> = asked
        .iter()
        .filter(|r| r.url.path() == "/library/sections/1/all")
        .collect();
    assert_eq!(listings.len(), 1, "{listings:?}");
    assert_eq!(listings[0].headers["X-Plex-Container-Size"], "20");
    let by_id = asked
        .iter()
        .filter(|r| r.url.path().starts_with("/library/metadata/"))
        .count();
    assert_eq!(by_id, 0, "the page's items were asked for by id");
}

/// Pages of a meta library asked at once (a client's first screen and
/// the next) wait for one walk of each source, and between them list
/// every item once.
#[tokio::test]
async fn pages_of_a_meta_library_asked_at_once_walk_each_source_once() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[
            film("21", 1, "Annie Hall", 300),
            film("22", 1, "Brazil", 50),
        ],
    )
    .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("meta-walk-at-once", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    // Tower's listing answers slowly, so the second page asks while the
    // first walks: with or without the walk shared, never after.
    let films: Vec<_> = TOWER_FILMS
        .iter()
        .filter(|f| f.section == 1)
        .map(Film::metadata)
        .collect();
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(
            container(json!({ "totalSize": films.len(), "librarySectionTitle": "Movies", "Metadata": films }))
                .set_delay(std::time::Duration::from_millis(300)),
        )
        .with_priority(1)
        .mount(&tower)
        .await;
    let (first, second) = futures_util::future::join(
        meta_items(&client, &session, 0, 2, None),
        meta_items(&client, &session, 2, 50, None),
    )
    .await;
    let listings = tower
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/library/sections/1/all")
        .count();
    assert_eq!(listings, 1, "the second page walked Tower again");
    let mut paged = first.unwrap().0;
    paged.extend(second.unwrap().0);
    let (whole, _) = meta_items(&client, &session, 0, 50, None).await.unwrap();
    assert_eq!(paged, whole);
}

/// Review of P9-12: a source that answers with an error fails a meta
/// library's page; it is never left out without a word.
#[tokio::test]
async fn a_source_that_fails_fails_its_meta_library_s_page() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let cabin = pms(
        "Cabin",
        &[(1, "movie", "Movies")],
        &[film("21", 1, "Annie Hall", 300)],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&cabin)
        .await;
    let file = two_servers(&cabin.uri(), FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("meta-source-fails", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let page = meta_items(&client, &session, 0, 50, None).await;
    assert!(page.is_err(), "a failed source was left out: {page:?}");
    std::mem::forget((tower, cabin));
}

/// P9-12: a meta library lists only the sources the person may see, and
/// one with none is not theirs.
#[tokio::test]
async fn a_meta_library_holds_only_the_sources_they_may_see() {
    let (served, client, session) = meta_client("meta-hidden").await;
    served
        .server
        .sharing
        .set(
            &"plex:cabin:1".parse().unwrap(),
            false,
            &Default::default(),
            "root",
        )
        .await
        .unwrap();
    let (items, total) = meta_items(&client, &session, 0, 50, None).await.unwrap();
    assert_eq!((items, total), (vec!["plex:movie:11".to_owned()], 1));
    served
        .server
        .sharing
        .set(
            &"plex:1".parse().unwrap(),
            false,
            &Default::default(),
            "root",
        )
        .await
        .unwrap();
    let Response::Ok(Reply::Libraries { libraries }) =
        client.call(Some(&session), Request::Libraries).await
    else {
        panic!("no libraries")
    };
    assert!(libraries.is_empty(), "{libraries:?}");
    assert!(matches!(
        meta_items(&client, &session, 0, 50, None).await,
        Err(Error::NotFound { .. })
    ));
}

/// A meta library's `Items`, kept by `filter`.
async fn meta_filtered(
    client: &TestClient,
    session: &SessionId,
    filter: spoolframe_types::ItemFilter,
) -> Result<(Vec<String>, u32), Error> {
    let request = Request::Items {
        library: "meta:movies".parse().unwrap(),
        offset: 0,
        limit: 50,
        sort: None,
        filter: Some(filter),
    };
    match client.call(Some(session), request).await {
        Response::Ok(Reply::Items { items, total, .. }) => Ok((ids(&items), total)),
        Response::Err(e) => Err(e),
        other => panic!("{other:?}"),
    }
}

fn by_sources(sources: &[&str]) -> spoolframe_types::ItemFilter {
    spoolframe_types::ItemFilter {
        sources: sources.iter().map(|s| s.parse().unwrap()).collect(),
        ..Default::default()
    }
}

/// Follow-up to P9-12: a meta library is filtered by its sources, OR'd
/// as genres are, its watch-state walk too; its filter values list the
/// sources to choose from. A source unknown, or hidden from the person,
/// keeps nothing, never an error; another library cannot be filtered by
/// sources at all.
#[tokio::test]
async fn a_meta_library_is_filtered_by_its_sources() {
    let (served, client, session) = meta_client("meta-source-filter").await;
    let cabin = meta_filtered(&client, &session, by_sources(&["plex:cabin:1"]))
        .await
        .unwrap();
    assert_eq!(
        cabin,
        (
            vec![
                "plex:movie:cabin:21".to_owned(),
                "plex:movie:cabin:22".to_owned()
            ],
            2
        )
    );
    let both = meta_filtered(&client, &session, by_sources(&["plex:1", "plex:cabin:1"]))
        .await
        .unwrap();
    assert_eq!(both.1, 3);
    let unwatched = meta_filtered(
        &client,
        &session,
        spoolframe_types::ItemFilter {
            watched: vec![spoolframe_types::WatchedState::Unwatched],
            ..by_sources(&["plex:1"])
        },
    )
    .await
    .unwrap();
    assert_eq!(unwatched, (vec!["plex:movie:11".to_owned()], 1));
    let unknown = meta_filtered(&client, &session, by_sources(&["plex:9"]))
        .await
        .unwrap();
    assert_eq!(unknown, (Vec::new(), 0));
    let named: Vec<String> = (0..65).map(|n| format!("plex:{n}")).collect();
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    assert!(matches!(
        meta_filtered(&client, &session, by_sources(&named)).await,
        Err(Error::InvalidInput { .. })
    ));

    let Response::Ok(Reply::ItemFilterValues { values }) = client
        .call(
            Some(&session),
            Request::ItemFilterValues {
                library: "meta:movies".parse().unwrap(),
                scope: None,
            },
        )
        .await
    else {
        panic!("no filter values")
    };
    assert!(
        values
            .filters
            .contains(&spoolframe_types::FilterPart::Sources)
    );
    let listed: Vec<(String, &str, &str)> = values
        .sources
        .iter()
        .map(|s| (s.id.to_string(), s.title.as_str(), s.server.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("plex:1".to_owned(), "Films", "Tower"),
            ("plex:cabin:1".to_owned(), "Cabin movies", "Cabin"),
        ]
    );

    let plain = client
        .call(
            Some(&session),
            Request::Items {
                library: "plex:1".parse().unwrap(),
                offset: 0,
                limit: 50,
                sort: None,
                filter: Some(by_sources(&["plex:1"])),
            },
        )
        .await;
    assert!(
        matches!(plain, Response::Err(Error::InvalidInput { .. })),
        "{plain:?}"
    );

    served
        .server
        .sharing
        .set(
            &"plex:cabin:1".parse().unwrap(),
            false,
            &Default::default(),
            "root",
        )
        .await
        .unwrap();
    let hidden = meta_filtered(&client, &session, by_sources(&["plex:cabin:1"]))
        .await
        .unwrap();
    assert_eq!(hidden, (Vec::new(), 0));
}

/// Follow-up to P9-12: a meta library's page that leaves out a source
/// whose Plex server is down names it, with its server, as a walk by
/// watch state does; that walk is not kept, so the next page asks again.
#[tokio::test]
async fn an_offline_source_is_named_on_its_meta_library_s_page() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    // Nothing listens there: a Plex server that is stopped.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cabin = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let file = two_servers(&cabin, FILMS_AND_CABIN).replace("{tower}", &tower.uri());
    let served = Served::start("meta-offline-named", &file).await;
    let client = served.server.client().await;
    client
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            spoolframe_protocol::Feature::MetaLibraries.into(),
        )
        .await;
    let session = client.login("alice", "correct horse").await;
    let page = async |filter: Option<spoolframe_types::ItemFilter>| {
        let request = Request::Items {
            library: "meta:movies".parse().unwrap(),
            offset: 0,
            limit: 50,
            sort: None,
            filter,
        };
        match client.call(Some(&session), request).await {
            Response::Ok(Reply::Items {
                items,
                unavailable_sources,
                ..
            }) => (
                ids(&items),
                unavailable_sources
                    .iter()
                    .map(|s| format!("{} ({}) {}", s.title, s.server, s.id))
                    .collect::<Vec<_>>(),
            ),
            other => panic!("{other:?}"),
        }
    };
    let offline = vec!["Cabin movies (Cabin) plex:cabin:1".to_owned()];
    let walks_of_tower = || async {
        tower
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/library/sections/1/all")
            .count()
    };
    // Twice in quick succession: the partial walk is kept a moment with
    // what it left out, so the second page walks nothing again (and does
    // not wait out Cabin) and still names it (review of PR #80).
    let mut walked = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            page(None).await,
            (vec!["plex:movie:11".to_owned()], offline.clone())
        );
        walked.push(walks_of_tower().await);
    }
    assert!(walked[0] > 0);
    assert_eq!(walked[1], walked[0], "the second page walked Tower again");
    let unwatched = spoolframe_types::ItemFilter {
        watched: vec![spoolframe_types::WatchedState::Unwatched],
        ..Default::default()
    };
    for _ in 0..2 {
        assert_eq!(
            page(Some(unwatched.clone())).await,
            (vec!["plex:movie:11".to_owned()], offline.clone())
        );
    }
    // Only the sources the page asked.
    assert_eq!(
        page(Some(by_sources(&["plex:1"]))).await,
        (vec!["plex:movie:11".to_owned()], Vec::new())
    );
}

/// Sets `kids` (`plex:2`) as shared with everyone (`true`) or with alice
/// alone (`false`), as an admin does.
async fn kids_shared(served: &Served, everyone: bool) {
    let alice = served
        .server
        .store
        .user_by_name("alice")
        .await
        .unwrap()
        .unwrap();
    let people = [Principal::LocalUser(alice.id).to_string()].into();
    served
        .server
        .sharing
        .set(&"plex:2".parse().unwrap(), everyone, &people, "carol")
        .await
        .unwrap();
}

fn start(id: &str) -> Request {
    Request::StartPlayback {
        id: media(id),
        selection: None,
        start_ms: None,
        bitmap: Default::default(),
        quality: Default::default(),
        display: None,
        capabilities: None,
        onward_share: None,
        source: None,
    }
}

/// P9-12: a narrowed person can neither play nor download an item of a
/// source hidden from them; the item's download job and playback (and
/// what is prepared ahead of it) never begin for them.
#[tokio::test]
async fn a_hidden_item_neither_plays_nor_downloads() {
    let (_tower, served, bob, bob_session, carol, carol_session) =
        kids_on_tower("sharing-play-download").await;
    served.write_film("tower", "Bambi", 1000);
    let as_bob = async |request: Request| bob.call(Some(&bob_session), request).await;
    let refused = as_bob(start("plex:movie:21")).await;
    assert!(matches!(refused, Response::Err(_)), "{refused:?}");
    let download = Request::PrepareDownload {
        id: media("plex:movie:21"),
        source: spoolframe_protocol::downloads::DownloadSource::Original,
        tracks: spoolframe_protocol::downloads::DownloadTracks::All,
        device: None,
    };
    let refused = as_bob(download.clone()).await;
    assert!(matches!(refused, Response::Err(_)), "{refused:?}");
    assert!(served.server.debug.playbacks.ended().is_empty());
    // The admin may: what bob was refused is the scope, not the film.
    let started = carol
        .call(Some(&carol_session), start("plex:movie:21"))
        .await;
    assert!(
        matches!(started, Response::Ok(Reply::PlaybackStarted { .. })),
        "{started:?}"
    );
    let prepared = carol.call(Some(&carol_session), download).await;
    assert!(
        matches!(prepared, Response::Ok(Reply::Download(_))),
        "{prepared:?}"
    );
}

/// Review of PR #81: opening the details of an item of a source hidden
/// from the person reads nothing ahead for them; not even its file is
/// looked up. The admin's open of the same item is.
#[tokio::test]
async fn a_hidden_item_s_details_read_nothing_ahead() {
    let (_tower, served, bob, bob_session, carol, carol_session) =
        kids_on_tower("sharing-read-ahead").await;
    served.write_film("tower", "Bambi", 1000);
    let looked = || {
        served
            .server
            .metrics
            .families()
            .iter()
            .find(|f| f.name == "spoolframe_subtitles_read_ahead_lookups_total")
            .and_then(|f| f.value(&[]))
            .expect("the lookups' metric")
    };
    let open = Request::Item {
        id: media("plex:movie:21"),
    };
    let refused = bob.call(Some(&bob_session), open.clone()).await;
    assert!(matches!(refused, Response::Err(_)), "{refused:?}");
    let opened = carol.call(Some(&carol_session), open).await;
    assert!(
        matches!(opened, Response::Ok(Reply::Item { .. })),
        "{opened:?}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while looked() < 1.0 {
        assert!(
            std::time::Instant::now() < deadline,
            "carol's open looked nothing up"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(looked(), 1.0, "bob's open looked the hidden item up");
}

/// Review of P9-12: a download's source is recorded when it is
/// prepared, so reading it asks Plex nothing; one whose source was never
/// recorded and cannot be placed now is not read by someone with a
/// hidden source (fails closed).
#[tokio::test]
async fn a_download_s_source_is_recorded_and_an_unplaced_one_fails_closed() {
    let (tower, served, _, _, _, _) = kids_on_tower_with(
        "sharing-download-source",
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    let film = served.server.dir.join("tower").join("Alien.mkv");
    std::fs::create_dir_all(film.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25"])
        .args(["-t", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264"])
        .arg(&film)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success());
    // An app that keeps the original as it is.
    let bob = served.server.client().await;
    crate::downloads_wire::hello(&bob, spoolframe_types::Platform::Linux).await;
    let bob_session = bob.login("bob", "correct horse").await;
    let prepared = bob
        .call(
            Some(&bob_session),
            Request::PrepareDownload {
                id: media("plex:movie:11"),
                source: spoolframe_protocol::downloads::DownloadSource::Original,
                tracks: spoolframe_protocol::downloads::DownloadTracks::All,
                device: None,
            },
        )
        .await;
    let Response::Ok(Reply::Download(info)) = prepared else {
        panic!("not prepared: {prepared:?}");
    };
    crate::downloads_wire::ready(&bob, &bob_session, info.id.as_str()).await;
    let asked = || async {
        tower
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().starts_with("/library/metadata/11"))
            .count()
    };
    let before = asked().await;
    for _ in 0..2 {
        let (read, _) =
            crate::downloads_wire::read(&bob, &bob_session, info.id.as_str(), 0, 16).await;
        assert!(
            matches!(
                read,
                spoolframe_protocol::resource::ResourceResponse::Ready { .. }
            ),
            "{read:?}"
        );
    }
    assert_eq!(asked().await, before, "a read asked Plex where the film is");

    // A download from before sources were recorded, while Plex cannot
    // say where its film is: not read.
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(served.server.dir.join("spoolframe.db")),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE downloads SET source = NULL")
        .execute(&pool)
        .await
        .unwrap();
    Mock::given(method("GET"))
        .and(path("/library/metadata/11"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&tower)
        .await;
    let (read, _) = crate::downloads_wire::read(&bob, &bob_session, info.id.as_str(), 0, 16).await;
    assert!(
        !matches!(
            read,
            spoolframe_protocol::resource::ResourceResponse::Ready { .. }
        ),
        "read though its source is unknown: {read:?}"
    );
}

/// Review of the fail-closed scope: a download's status follows the
/// source recorded when it was prepared, as its reads do, so Plex not
/// answering never shows one of a hidden source as available; and one
/// from before sources were recorded that cannot be placed now is not
/// shown available either.
#[tokio::test]
async fn a_download_s_status_follows_its_recorded_source_while_plex_cannot_say() {
    let (tower, served, _, _, _, _) = kids_on_tower_with(
        "sharing-download-status",
        ServerOptions {
            real_media: true,
            ..ServerOptions::default()
        },
    )
    .await;
    let film = served.server.dir.join("tower").join("Alien.mkv");
    std::fs::create_dir_all(film.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25"])
        .args(["-t", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264"])
        .arg(&film)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success());
    let bob = served.server.client().await;
    crate::downloads_wire::hello(&bob, spoolframe_types::Platform::Linux).await;
    let bob_session = bob.login("bob", "correct horse").await;
    let prepared = bob
        .call(
            Some(&bob_session),
            Request::PrepareDownload {
                id: media("plex:movie:11"),
                source: spoolframe_protocol::downloads::DownloadSource::Original,
                tracks: spoolframe_protocol::downloads::DownloadTracks::All,
                device: None,
            },
        )
        .await;
    let Response::Ok(Reply::Download(info)) = prepared else {
        panic!("not prepared: {prepared:?}");
    };
    crate::downloads_wire::ready(&bob, &bob_session, info.id.as_str()).await;
    let unavailable =
        async || match crate::downloads_wire::status(&bob, &bob_session, info.id.as_str()).await {
            Response::Ok(Reply::Downloads { downloads, .. }) => downloads[0].no_longer_available,
            other => panic!("no status: {other:?}"),
        };
    assert!(!unavailable().await, "of a source shared with bob");

    Mock::given(method("GET"))
        .and(path("/library/metadata/11"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&tower)
        .await;
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(served.server.dir.join("spoolframe.db")),
    )
    .await
    .unwrap();
    // From before sources were recorded, and Plex cannot say where.
    sqlx::query("UPDATE downloads SET source = NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert!(unavailable().await, "shown though its source is unknown");
    // Recorded in a source hidden from bob, while Plex cannot say.
    sqlx::query("UPDATE downloads SET source = 'plex:2'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(unavailable().await, "shown though its source is hidden");
}

/// P9-12: Home's rows, and Next up's kept answers, follow a source's
/// sharing as it changes: an item in progress shows while its source is
/// shared with the person, and not once it is narrowed again.
#[tokio::test]
async fn home_follows_a_source_s_sharing_as_it_changes() {
    let (_tower, served, bob, bob_session, _, _) = kids_on_tower("sharing-home").await;
    let bob_id = served
        .server
        .store
        .user_by_name("bob")
        .await
        .unwrap()
        .unwrap()
        .id;
    for id in ["plex:movie:11", "plex:movie:21"] {
        let id = id.parse().unwrap();
        let update = WatchUpdate {
            media_id: &id,
            show_id: None,
            external_ids: &[],
            show_ids: &[],
            position_ms: Some(600_000),
            duration_ms: Some(2_644_000),
            watched: false,
            unhide: true,
        };
        served
            .server
            .store
            .save_watch(Principal::LocalUser(bob_id), update)
            .await
            .unwrap();
    }
    let home = async || match bob.call(Some(&bob_session), Request::Home).await {
        Response::Ok(Reply::Home(home)) => {
            let mut shown = ids(&home.continue_watching);
            shown.extend(ids(&home.recently_added));
            shown
        }
        other => panic!("bob has no Home: {other:?}"),
    };
    let hidden = |shown: &[String]| !shown.iter().any(|id| id == "plex:movie:21");
    let shown = home().await;
    assert!(hidden(&shown), "{shown:?}");
    kids_shared(&served, true).await;
    let shown = home().await;
    assert!(
        !hidden(&shown),
        "shared with everyone, bob sees it: {shown:?}"
    );
    kids_shared(&served, false).await;
    let shown = home().await;
    assert!(hidden(&shown), "narrowed again, it goes: {shown:?}");
}

/// P9-12: a poster the admin's read put in the artwork cache, and the
/// catalog's word that it is served, are not bob's while its source is
/// hidden from bob.
#[tokio::test]
async fn a_hidden_item_s_cached_artwork_is_refused() {
    let (tower, _served, bob, bob_session, carol, carol_session) =
        kids_on_tower("sharing-artwork").await;
    let mut bambi = film("21", 2, "Bambi", 400).metadata();
    bambi["thumb"] = json!("/library/metadata/21/thumb/1");
    Mock::given(method("GET"))
        .and(path("/library/metadata/21"))
        .respond_with(container(
            json!({ "librarySectionID": 2, "Metadata": [bambi] }),
        ))
        .with_priority(1)
        .mount(&tower)
        .await;
    Mock::given(method("GET"))
        .and(path("/library/metadata/21/thumb/1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(png(), "image/png"))
        .mount(&tower)
        .await;
    let item = carol
        .call(
            Some(&carol_session),
            Request::Item {
                id: media("plex:movie:21"),
            },
        )
        .await;
    let Response::Ok(Reply::Item {
        item: Item::Movie(movie),
        ..
    }) = item
    else {
        panic!("carol cannot read Bambi: {item:?}");
    };
    let poster = movie.artwork[0].id.clone();
    let (response, _) = carol
        .artwork(&carol_session, poster.clone(), ArtworkSize::Original)
        .await;
    assert!(matches!(response, ArtworkResponse::Ok(_)), "{response:?}");
    let (response, bytes) = bob
        .artwork(&bob_session, poster, ArtworkSize::Original)
        .await;
    assert!(!matches!(response, ArtworkResponse::Ok(_)), "{response:?}");
    assert!(bytes.is_empty());
}

/// P9-12: on a server whose first Plex server serves every section, as
/// one with no libraries chosen does, a source's sharing holds as it
/// does for a chosen one: the listing and the item are alice's and the
/// admin's, not bob's.
#[tokio::test]
async fn sharing_holds_while_every_section_is_served() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    Mock::given(method("GET"))
        .and(path("/library/metadata/21"))
        .respond_with(container(json!({
            "librarySectionID": 2,
            "Metadata": [film("21", 2, "Bambi", 400).metadata()],
        })))
        .with_priority(1)
        .mount(&tower)
        .await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, tower.uri());
    let served = Served::start("sharing-every-section", &file).await;
    served.server.add_user("bob", "correct horse", None).await;
    let phc = spoolframe_server::auth::hash_password("correct horse")
        .await
        .unwrap();
    served
        .server
        .store
        .add_user("carol", None, &phc, spoolframe_types::Role::Admin)
        .await
        .unwrap();
    kids_shared(&served, false).await;
    let signed_in = async |name: &str| {
        let client = served.server.client().await;
        client.hello_with(None, Some(mkv_capabilities())).await;
        let session = client.login(name, "correct horse").await;
        (client, session)
    };
    let (bob, bob_session) = signed_in("bob").await;
    let (carol, carol_session) = signed_in("carol").await;
    let listed = libraries_of(&bob, &bob_session).await;
    assert!(listed.iter().any(|l| l == "plex:1"), "{listed:?}");
    assert!(!listed.iter().any(|l| l == "plex:2"), "{listed:?}");
    assert!(
        libraries_of(&carol, &carol_session)
            .await
            .iter()
            .any(|l| l == "plex:2")
    );
    let item = async |client: &TestClient, session: &SessionId| {
        client
            .call(
                Some(session),
                Request::Item {
                    id: media("plex:movie:21"),
                },
            )
            .await
    };
    let read = item(&carol, &carol_session).await;
    assert!(matches!(read, Response::Ok(Reply::Item { .. })), "{read:?}");
    let read = item(&bob, &bob_session).await;
    assert!(!matches!(read, Response::Ok(_)), "{read:?}");
}

/// P9-12, B-10's backstop: a playback whose item could not be looked up
/// as its source was narrowed (Plex was not answering) plays on then, and
/// ends at the next recheck of a read, looked up as its viewer sees the
/// catalog, not as the whole catalog is.
#[tokio::test]
async fn a_playback_of_a_source_narrowed_since_ends_at_the_recheck() {
    let (tower, served, _, _, _, _) = kids_on_tower("sharing-recheck").await;
    served.write_film("tower", "Bambi", 1000);
    let Response::Ok(Reply::PlaybackStarted { handle, .. }) =
        served.call(start("plex:movie:21")).await
    else {
        panic!("alice cannot play Bambi");
    };
    let asked = async || tower.received_requests().await.unwrap_or_default().len();
    let before = asked().await;
    // Plex does not answer for Bambi while Kids is narrowed to nobody.
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let bambi = film("21", 2, "Bambi", 400).metadata();
    let answering = down.clone();
    Mock::given(method("GET"))
        .and(path("/library/metadata/21"))
        .respond_with(move |_: &wiremock::Request| {
            if answering.load(std::sync::atomic::Ordering::SeqCst) {
                ResponseTemplate::new(500)
            } else {
                container(json!({ "librarySectionID": 2, "Metadata": [bambi.clone()] }))
            }
        })
        .with_priority(1)
        .mount(&tower)
        .await;
    served
        .server
        .sharing
        .set(
            &"plex:2".parse().unwrap(),
            false,
            &Default::default(),
            "carol",
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while asked().await == before {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the narrowing looks Bambi up");
    // Once that lookup has surely been answered: it plays on.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let playbacks = &served.server.debug.playbacks;
    assert!(playbacks.ended().is_empty());
    down.store(false, std::sync::atomic::Ordering::SeqCst);
    served.server.clock.advance(support::PLAYBACK_RECHECK);
    // The read that rechecks is served: the item is looked up beside it.
    served.client.read(&served.session, &handle, 0, 10).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while playbacks.ended().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice's playback ends at the recheck");
    assert_eq!(playbacks.ended()[0].why, EndReason::AccessRemoved);
}

/// One Plex server, Tower, its Films as `plex:1`.
fn films_only(tower: &MockServer) -> String {
    format!(
        r#"
        plex {{ url = "{}"; name = "Tower"; path_mapping [ {{ from = "/data"; to = "{{dir}}/tower"; }} ] }}
        libraries [
          {{ name = "Films"; kind = "movies"; plex {{ server = "plex"; section = "1"; }} }},
        ]
        "#,
        tower.uri()
    )
}

/// How many `request`s ended `outcome`, as `/metrics` counts them.
fn requests_ended(served: &Served, request: &str, outcome: &str) -> f64 {
    served
        .server
        .metrics
        .families()
        .iter()
        .find(|f| f.name == "spoolframe_client_requests_total")
        .and_then(|f| f.value(&[("request", request), ("outcome", outcome)]))
        .unwrap_or(0.0)
}

/// Proposal 4E: a library page the client stopped waiting for (a scope
/// switched, a screen left) is dropped with its Plex request, not
/// answered to no one once Plex answers.
#[tokio::test]
async fn a_catalog_read_the_client_stops_waiting_for_is_dropped() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    // Longer than the test waits: only a dropped read ends before it.
    Mock::given(method("GET"))
        .and(path("/library/sections/1/all"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(600)))
        .with_priority(1)
        .mount(&tower)
        .await;
    let served = Served::start("abandoned-read", &films_only(&tower)).await;
    let listed = || async {
        tower
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/library/sections/1/all")
            .count()
    };
    let page = Request::Items {
        library: "plex:1".parse().unwrap(),
        offset: 0,
        limit: 10,
        sort: None,
        filter: None,
    };
    served
        .client
        .stop_waiting(Some(&served.session), page, async {
            while listed().await == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while requests_ended(&served, "items", "abandoned") < 1.0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the page was not given up on");
}

/// A change the client stops waiting for is still made: only reads are
/// dropped.
#[tokio::test]
async fn a_mark_the_client_stops_waiting_for_is_still_made() {
    let tower = pms("Tower", TOWER_SECTIONS, TOWER_FILMS).await;
    let served = Served::start("abandoned-mark", &films_only(&tower)).await;
    let mark = Request::MarkWatched {
        id: media("plex:movie:11"),
    };
    served
        .client
        .stop_waiting(Some(&served.session), mark, async {})
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !watched(&served, "plex:movie:11").await {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the mark was not made");
    assert_eq!(requests_ended(&served, "mark_watched", "abandoned"), 0.0);
}
