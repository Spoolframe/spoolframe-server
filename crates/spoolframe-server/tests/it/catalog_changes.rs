//! RFC-007's flush on demand (`FlushCatalog`) and change event
//! (`ContentChanged`), feature `spoolframe:catalog-changes`, over a
//! stand-in PMS with two film libraries, `plex:2` and `plex:3`: who may
//! flush what, how often, that the next read asks Plex, and who is told
//! what changed.

use std::sync::Arc;

use parking_lot::Mutex;
use spoolframe_plex::PlexCatalog;
use spoolframe_protocol::{
    Error, Feature, Features, FlushTarget, Reply, Request, Response, SessionId,
};
use spoolframe_server::catalog::{Composite, LiveCatalog, PlexSource, Served};
use spoolframe_server::clock::Clock;
use spoolframe_types::{Library, LibraryId, LibraryKind, MediaId};
use wiremock::{Mock, MockServer, Request as Asked, ResponseTemplate};

use crate::support::{self, ServerOptions, TestClient, TestServer};

const PASSWORD: &str = "correct horse";

/// The films of each section, by key and title.
type Films = Arc<Mutex<Vec<(&'static str, &'static str, &'static str)>>>;

/// A PMS whose films are `films` (section, key, title).
async fn pms(films: Films) -> MockServer {
    let server = MockServer::start().await;
    let film = |section: &str, key: &str, title: &str| {
        serde_json::json!({
            "ratingKey": key, "key": format!("/library/metadata/{key}"),
            "type": "movie", "title": title,
            "librarySectionID": section.parse::<u32>().unwrap(),
        })
    };
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |asked: &Asked| {
            let films = films.lock().clone();
            let path = asked.url.path();
            let listed: Vec<_> = if let Some(section) = path
                .strip_prefix("/library/sections/")
                .and_then(|p| p.strip_suffix("/all"))
            {
                films
                    .iter()
                    .filter(|(s, _, _)| *s == section)
                    .map(|(s, k, t)| film(s, k, t))
                    .collect()
            } else if let Some(key) = path.strip_prefix("/library/metadata/") {
                let found: Vec<_> = films
                    .iter()
                    .filter(|(_, k, _)| *k == key)
                    .map(|(s, k, t)| film(s, k, t))
                    .collect();
                if found.is_empty() {
                    return ResponseTemplate::new(404);
                }
                found
            } else {
                return ResponseTemplate::new(404);
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "MediaContainer": {
                    "totalSize": listed.len(), "size": listed.len(), "Metadata": listed,
                }
            }))
        })
        .mount(&server)
        .await;
    server
}

fn library(section: &str) -> LibraryId {
    format!("plex:{section}").parse().unwrap()
}

fn film(key: &str) -> MediaId {
    format!("plex:movie:{key}").parse().unwrap()
}

/// The live catalog over `pms`, serving its sections 2 and 3 as
/// libraries, so each can be shared with some people only; timed by
/// `clock`, the server's.
pub(crate) fn live(pms: &MockServer, clock: Clock) -> Arc<LiveCatalog> {
    Arc::new(LiveCatalog::with_clock(
        Some(composite(pms, &["2", "3"])),
        clock,
    ))
}

/// A catalog of `pms` serving `sections`, each a library.
fn composite(pms: &MockServer, sections: &[&str]) -> Arc<Composite> {
    let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
    let source = PlexSource {
        id: spoolframe_server::config::FIRST_PLEX_SERVER.into(),
        name: "Tower".into(),
        named: true,
        catalog: Arc::new(plex.serving(Some(sections.iter().map(|s| (*s).to_owned()).collect()))),
    };
    let served = sections
        .iter()
        .map(|section| Served {
            library: Library {
                id: library(section),
                title: format!("Films {section}"),
                kind: LibraryKind::Movies,
                server: None,
                sources: Vec::new(),
            },
            server: spoolframe_server::config::FIRST_PLEX_SERVER.into(),
            section: (*section).into(),
            sync: spoolframe_admin_api::SyncDirection::Off,
        })
        .collect();
    Arc::new(Composite::new(vec![source], Some(served)))
}

/// A server over `pms`, with alice and the admin root.
pub(crate) async fn server(test: &str, pms: &MockServer) -> (TestServer, Arc<LiveCatalog>) {
    server_with(test, pms, ServerOptions::default()).await
}

/// [`server`], with `options` otherwise.
async fn server_with(
    test: &str,
    pms: &MockServer,
    options: ServerOptions,
) -> (TestServer, Arc<LiveCatalog>) {
    let clock = Clock::default();
    let live = live(pms, clock.clone());
    let options = ServerOptions {
        catalog: Some(live.clone()),
        clock: Some(clock),
        ..options
    };
    let server = TestServer::start_with(support::fresh_dir(test).await, options).await;
    server.add_user("alice", PASSWORD, None).await;
    let phc = spoolframe_server::auth::hash_password(PASSWORD)
        .await
        .unwrap();
    server
        .store
        .add_user("root", None, &phc, spoolframe_types::Role::Admin)
        .await
        .unwrap();
    server.sharing.add_new_sources().await.unwrap();
    (server, live)
}

/// `name` signed in on a device whose `Hello` named `features`.
pub(crate) async fn signed_in(
    server: &TestServer,
    name: &str,
    features: Features,
) -> (TestClient, SessionId) {
    let client = server.client().await;
    client
        .hello_with_features(spoolframe_types::Platform::Linux, features)
        .await;
    let session = client.login(name, PASSWORD).await;
    (client, session)
}

fn flushing() -> Features {
    Features::only(Feature::CatalogChanges)
}

async fn flush(client: &TestClient, session: &SessionId, target: FlushTarget) -> Response {
    client
        .call(Some(session), Request::FlushCatalog { target })
        .await
}

async fn asked(pms: &MockServer, path: &str) -> usize {
    pms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == path)
        .count()
}

async fn titles(client: &TestClient, session: &SessionId, section: &str) -> Vec<String> {
    let request = Request::Items {
        library: library(section),
        offset: 0,
        limit: 50,
        sort: None,
        filter: None,
    };
    match client.call(Some(session), request).await {
        Response::Ok(Reply::Items { items, .. }) => items
            .iter()
            .map(|i| match i {
                spoolframe_types::Item::Movie(m) => m.title.clone(),
                other => panic!("{other:?}"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

/// A flush of a library: its next page asks Plex and shows what was
/// added; the other library's page stays kept.
#[tokio::test]
async fn after_a_flush_the_next_read_of_the_library_asks_plex() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old"), ("3", "31", "Other")]));
    let pms = pms(films.clone()).await;
    let (server, _live) = server("flush-library", &pms).await;
    let (client, alice) = signed_in(&server, "alice", flushing()).await;
    assert_eq!(titles(&client, &alice, "2").await, ["Old"]);
    titles(&client, &alice, "3").await;
    films.lock().push(("2", "22", "New"));
    assert_eq!(titles(&client, &alice, "2").await, ["Old"], "kept");
    let target = FlushTarget::Library { id: library("2") };
    assert_eq!(
        flush(&client, &alice, target).await,
        Response::Ok(Reply::Done)
    );
    assert_eq!(titles(&client, &alice, "2").await, ["Old", "New"]);
    titles(&client, &alice, "3").await;
    assert_eq!(asked(&pms, "/library/sections/2/all").await, 2);
    assert_eq!(asked(&pms, "/library/sections/3/all").await, 1, "kept");
    client.close().await;
    server.stop().await;
}

/// Everything is for an admin; once in ten seconds an account; a client
/// without the feature cannot ask.
#[tokio::test]
async fn everything_is_an_admin_s_and_a_second_flush_waits() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old")]));
    let pms = pms(films).await;
    let (server, _live) = server("flush-who", &pms).await;
    let (client, alice) = signed_in(&server, "alice", flushing()).await;
    assert_eq!(
        flush(&client, &alice, FlushTarget::Everything).await,
        Response::Err(Error::AdminRequired)
    );
    let item = FlushTarget::Item { id: film("21") };
    assert_eq!(
        flush(&client, &alice, item.clone()).await,
        Response::Ok(Reply::Done)
    );
    match flush(&client, &alice, item.clone()).await {
        Response::Err(Error::RateLimited { retry_after_ms }) => {
            assert!((1..=10_000).contains(&retry_after_ms), "{retry_after_ms}");
        }
        other => panic!("a second flush: {other:?}"),
    }
    // By the server's clock: past ten seconds, alice may flush again.
    server.clock.advance(std::time::Duration::from_secs(11));
    assert_eq!(
        flush(&client, &alice, item).await,
        Response::Ok(Reply::Done),
        "ten seconds on"
    );
    let (admin, root) = signed_in(&server, "root", flushing()).await;
    assert_eq!(
        flush(&admin, &root, FlushTarget::Everything).await,
        Response::Ok(Reply::Done)
    );
    let (audit, _) = server.store.audit_page(0, 10).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.action == "catalog.flush" && e.target.as_deref() == Some("everything")),
        "{audit:?}"
    );
    let (older, session) = signed_in(&server, "root", Features::empty()).await;
    assert!(matches!(
        flush(&older, &session, FlushTarget::Everything).await,
        Response::Err(Error::Unsupported { .. })
    ));
    for client in [client, admin, older] {
        client.close().await;
    }
    server.stop().await;
}

/// What is not a Plex item or library is refused, and what they do not
/// see is not found. A library refused gives its turn back; an item not
/// found asked Plex, so it keeps its turn, and changes no tag: a loop of
/// them over made-up keys neither reads Plex unpaced nor drops what
/// anyone else is served.
#[tokio::test]
async fn a_target_not_plex_s_or_not_seen_is_refused() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old"), ("3", "31", "Hidden")]));
    let pms = pms(films).await;
    let (server, live) = server("flush-refused", &pms).await;
    server
        .sharing
        .set(&library("3"), false, &Default::default(), "root")
        .await
        .unwrap();
    let features = flushing() | Feature::MetaLibraries;
    let (client, alice) = signed_in(&server, "alice", features).await;
    for target in [
        FlushTarget::Library {
            id: LibraryId::meta(LibraryKind::Movies),
        },
        FlushTarget::Unknown,
        FlushTarget::Library { id: library("3") },
    ] {
        let refused = flush(&client, &alice, target.clone()).await;
        assert!(
            matches!(
                refused,
                Response::Err(Error::InvalidInput { .. } | Error::NotFound { .. })
            ),
            "{target:?}: {refused:?}"
        );
    }
    let tags = live.plex_changes().len();
    for (wait, target) in [
        (0, FlushTarget::Item { id: film("31") }),
        (11, FlushTarget::Item { id: film("99") }),
    ] {
        server.clock.advance(std::time::Duration::from_secs(wait));
        assert!(
            matches!(
                flush(&client, &alice, target.clone()).await,
                Response::Err(Error::NotFound { .. })
            ),
            "{target:?}"
        );
        assert!(
            matches!(
                flush(&client, &alice, FlushTarget::Item { id: film("21") }).await,
                Response::Err(Error::RateLimited { .. })
            ),
            "{target:?} gave its turn back"
        );
    }
    assert_eq!(live.plex_changes().len(), tags, "a tag changed");
    server.clock.advance(std::time::Duration::from_secs(11));
    assert_eq!(
        flush(&client, &alice, FlushTarget::Item { id: film("21") }).await,
        Response::Ok(Reply::Done)
    );
    client.close().await;
    server.stop().await;
}

/// A film's edit, as production Plex sent it (a fixture of the Plex
/// crate): film 1001 of section 2.
const EDIT: &str = include_str!("../../../spoolframe-plex/src/events/fixtures/edit.sse");

/// Each event of `fixture` followed into `live`'s table of changes, as
/// the server's listener does with what a PMS streams.
pub(crate) fn plex_sends(live: &LiveCatalog, fixture: &str) {
    use spoolframe_plex::events::{Follower, Frames, read};
    let body: String = fixture
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    let mut follower = Follower::new(spoolframe_server::config::FIRST_PLEX_SERVER);
    for frame in Frames::default().push(body.as_bytes()).unwrap() {
        let tags = follower.follow(&read(&frame).unwrap(), None);
        if !tags.is_empty() {
            live.plex_changes().touch(tags);
        }
    }
}

/// A device's events stream, read past the events it is not about.
struct Events(iroh::endpoint::RecvStream);

impl Events {
    async fn of(client: &TestClient) -> Self {
        use tokio::io::AsyncReadExt;
        let mut events =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.conn.accept_uni())
                .await
                .expect("no events stream within 5 s")
                .unwrap();
        assert_eq!(
            events.read_u8().await.unwrap(),
            spoolframe_protocol::streams::uni::EVENTS
        );
        Self(events)
    }

    /// The next `ContentChanged` within `wait`.
    async fn next(&mut self, wait: std::time::Duration) -> Option<spoolframe_protocol::Event> {
        use spoolframe_protocol::Event;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let read = tokio::time::timeout_at(
                deadline,
                spoolframe_protocol::codec::read_frame::<_, Event>(&mut self.0),
            )
            .await;
            match read {
                Err(_) => return None,
                Ok(Err(e)) => panic!("the events stream: {e}"),
                Ok(Ok(event @ Event::ContentChanged { .. })) => return Some(event),
                Ok(Ok(_)) => {}
            }
        }
    }
}

/// `name` on a device whose `Hello` named `features`, with its events.
async fn device(
    server: &TestServer,
    name: &str,
    features: Features,
) -> (TestClient, SessionId, Events) {
    let client = server.client().await;
    client
        .hello_with_features(spoolframe_types::Platform::Linux, features)
        .await;
    let events = Events::of(&client).await;
    let session = client.login(name, PASSWORD).await;
    (client, session, events)
}

async fn item(client: &TestClient, session: &SessionId, id: MediaId) {
    let read = client.call(Some(session), Request::Item { id }).await;
    assert!(matches!(read, Response::Ok(Reply::Item { .. })), "{read:?}");
}

const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a device told nothing is watched: past the gathering.
const A_WHILE: std::time::Duration = std::time::Duration::from_millis(2500);

/// A Plex edit reaches a device with the feature as `ContentChanged`,
/// naming the film it opened and its library; a device without the
/// feature, and one whose person does not see the library, are told
/// nothing.
#[tokio::test]
async fn a_plex_edit_is_told_to_who_has_the_feature_and_sees_it() {
    let films: Films = Arc::new(Mutex::new(vec![
        ("2", "1001", "Edited"),
        ("3", "31", "Other"),
    ]));
    let pms = pms(films).await;
    let (server, live) = server("content-changed", &pms).await;
    server.add_user("bob", PASSWORD, None).await;
    let alice_id = server
        .store
        .user_by_name("alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let only_alice: std::collections::BTreeSet<String> =
        [format!("local:{alice_id}")].into_iter().collect();
    server
        .sharing
        .set(&library("2"), false, &only_alice, "root")
        .await
        .unwrap();
    let (tv, alice, mut tv_events) = device(&server, "alice", flushing()).await;
    let (older, older_alice, mut older_events) = device(&server, "alice", Features::empty()).await;
    let (bobs, bob, mut bob_events) = device(&server, "bob", flushing()).await;
    item(&tv, &alice, film("1001")).await;
    item(&older, &older_alice, film("1001")).await;
    // Bob reads a film he sees, so his connection acts as him, and asks
    // for the edited film, in a library hidden from him: refused, so
    // its edit is not his either.
    item(&bobs, &bob, film("31")).await;
    let refused = bobs
        .call(Some(&bob), Request::Item { id: film("1001") })
        .await;
    assert!(
        matches!(refused, Response::Err(Error::NotFound { .. })),
        "{refused:?}"
    );
    plex_sends(&live, EDIT);
    assert_eq!(
        tv_events.next(WAIT).await,
        Some(spoolframe_protocol::Event::ContentChanged {
            libraries: vec![library("2")],
            items: vec![film("1001")],
            every_item: false,
        })
    );
    assert_eq!(older_events.next(A_WHILE).await, None, "no feature");
    assert_eq!(
        bob_events.next(A_WHILE).await,
        None,
        "plex:2 and its film are not Bob's"
    );
    for client in [tv, older, bobs] {
        client.close().await;
    }
    server.stop().await;
}

/// A flush is told as an event is: an item's to who opened it, and
/// everything as every item and each library they see.
#[tokio::test]
async fn a_flush_is_told_as_a_plex_event_is() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old"), ("3", "31", "Other")]));
    let pms = pms(films).await;
    let (server, _live) = server("content-changed-flush", &pms).await;
    let (tv, alice, mut events) = device(&server, "alice", flushing()).await;
    item(&tv, &alice, film("21")).await;
    assert_eq!(
        flush(&tv, &alice, FlushTarget::Item { id: film("21") }).await,
        Response::Ok(Reply::Done)
    );
    assert_eq!(
        events.next(WAIT).await,
        Some(spoolframe_protocol::Event::ContentChanged {
            libraries: Vec::new(),
            items: vec![film("21")],
            every_item: false,
        })
    );
    let (admin, root) = signed_in(&server, "root", flushing()).await;
    assert_eq!(
        flush(&admin, &root, FlushTarget::Everything).await,
        Response::Ok(Reply::Done)
    );
    assert_eq!(
        events.next(WAIT).await,
        Some(spoolframe_protocol::Event::ContentChanged {
            libraries: vec![library("2"), library("3")],
            items: Vec::new(),
            every_item: true,
        })
    );
    tv.close().await;
    admin.close().await;
    server.stop().await;
}

/// Telling a device of an edit to the film it opened asks Plex nothing:
/// the film was placed by the read that served it, and that read asked
/// Plex once.
#[tokio::test]
async fn telling_of_an_edit_asks_plex_nothing() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Edited")]));
    let pms = pms(films).await;
    // Nothing read ahead of an opened film: only its own read asks Plex.
    let quiet = ServerOptions {
        subtitles_read_ahead: false,
        binge_ahead: false,
        ..ServerOptions::default()
    };
    let (server, live) = server_with("content-changed-no-reads", &pms, quiet).await;
    let (tv, alice, mut events) = device(&server, "alice", flushing()).await;
    item(&tv, &alice, film("1001")).await;
    let path = "/library/metadata/1001";
    assert_eq!(
        asked(&pms, path).await,
        1,
        "served, and placed, by one read"
    );
    plex_sends(&live, EDIT);
    assert_eq!(
        events.next(WAIT).await,
        Some(spoolframe_protocol::Event::ContentChanged {
            libraries: vec![library("2")],
            items: vec![film("1001")],
            every_item: false,
        })
    );
    assert_eq!(asked(&pms, path).await, 1, "telling asked Plex");
    tv.close().await;
    server.stop().await;
}

/// A second flush within ten seconds is refused before its item is
/// looked up: Plex is not asked.
#[tokio::test]
async fn a_flush_too_soon_asks_plex_nothing() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old")]));
    let pms = pms(films).await;
    let (server, _live) = server("flush-too-soon", &pms).await;
    let (client, alice) = signed_in(&server, "alice", flushing()).await;
    let item = FlushTarget::Item { id: film("21") };
    assert_eq!(
        flush(&client, &alice, item.clone()).await,
        Response::Ok(Reply::Done)
    );
    let path = "/library/metadata/21";
    let read = asked(&pms, path).await;
    assert!(matches!(
        flush(&client, &alice, item).await,
        Response::Err(Error::RateLimited { .. })
    ));
    assert_eq!(asked(&pms, path).await, read, "a refused flush read Plex");
    client.close().await;
    server.stop().await;
}

/// A flush whose item Plex failed to read keeps its turn: a second one
/// at once is refused before Plex, already failing, is asked again.
#[tokio::test]
async fn a_flush_plex_failed_to_answer_keeps_its_turn() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old")]));
    let pms = pms(films).await;
    let path = "/library/metadata/50";
    Mock::given(wiremock::matchers::path(path))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&pms)
        .await;
    let (server, _live) = server("flush-plex-failed", &pms).await;
    let (client, alice) = signed_in(&server, "alice", flushing()).await;
    let item = FlushTarget::Item { id: film("50") };
    let first = flush(&client, &alice, item.clone()).await;
    assert!(
        matches!(first, Response::Err(Error::Unavailable { .. })),
        "{first:?}"
    );
    let read = asked(&pms, path).await;
    let again = flush(&client, &alice, item).await;
    assert!(
        matches!(again, Response::Err(Error::RateLimited { .. })),
        "{again:?}"
    );
    assert_eq!(
        asked(&pms, path).await,
        read,
        "a failing Plex was asked again"
    );
    client.close().await;
    server.stop().await;
}

/// A film not found a moment ago, back in Plex since with no event: a
/// flush of it asks Plex again and is done, rather than refused by the
/// miss the server kept.
#[tokio::test]
async fn a_flush_of_a_film_missing_a_moment_ago_asks_plex_again() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old")]));
    let pms = pms(films.clone()).await;
    let (server, _live) = server("flush-kept-miss", &pms).await;
    let (client, alice) = signed_in(&server, "alice", flushing()).await;
    let missing = client
        .call(Some(&alice), Request::Item { id: film("31") })
        .await;
    assert!(
        matches!(missing, Response::Err(Error::NotFound { .. })),
        "{missing:?}"
    );
    films.lock().push(("2", "31", "Back"));
    assert_eq!(
        flush(&client, &alice, FlushTarget::Item { id: film("31") }).await,
        Response::Ok(Reply::Done)
    );
    client.close().await;
    server.stop().await;
}

/// A film alice opened, in a library then taken from her: its edit is
/// not told to her, nor is the library.
#[tokio::test]
async fn a_film_of_a_library_taken_away_is_not_told() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Edited")]));
    let pms = pms(films).await;
    let (server, live) = server("content-changed-revoked", &pms).await;
    let (tv, alice, mut events) = device(&server, "alice", flushing()).await;
    item(&tv, &alice, film("1001")).await;
    server
        .sharing
        .set(&library("2"), false, &Default::default(), "root")
        .await
        .unwrap();
    plex_sends(&live, EDIT);
    assert_eq!(
        events.next(A_WHILE).await,
        None,
        "plex:2 is not alice's now"
    );
    tv.close().await;
    server.stop().await;
}

/// Library 2 shared with alice alone, on `server`.
async fn only_alice_sees_library_2(server: &TestServer) {
    crate::support::shared_only_with(server, &library("2"), "alice").await;
}

/// An admin made a consumer, their connection left open with no request
/// since: an edit of a film they opened, in a library hidden from
/// consumers, is not told to them.
#[tokio::test]
async fn an_admin_made_a_consumer_is_told_nothing_hidden_from_them() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Edited")]));
    let pms = pms(films).await;
    let (server, live) = server("content-changed-demoted", &pms).await;
    only_alice_sees_library_2(&server).await;
    // Another admin, as the last one stays one.
    let phc = spoolframe_server::auth::hash_password(PASSWORD)
        .await
        .unwrap();
    server
        .store
        .add_user("boss", None, &phc, spoolframe_types::Role::Admin)
        .await
        .unwrap();
    let (desk, root, mut events) = device(&server, "root", flushing()).await;
    item(&desk, &root, film("1001")).await;
    server
        .store
        .set_role("root", spoolframe_types::Role::Consumer)
        .await
        .unwrap();
    plex_sends(&live, EDIT);
    assert_eq!(
        events.next(A_WHILE).await,
        None,
        "plex:2 is hidden from root now"
    );
    desk.close().await;
    server.stop().await;
}

/// Alice's profile, PIN-locked on a shared device once Bob's is
/// chosen: an edit of a film she opened, in a library only she sees, is
/// not told to that device.
#[tokio::test]
async fn a_profile_locked_on_its_device_is_told_nothing() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Edited")]));
    let pms = pms(films).await;
    let (server, live) = server("content-changed-locked", &pms).await;
    only_alice_sees_library_2(&server).await;
    server.add_user("bob", PASSWORD, None).await;
    let (tv, alice, mut events) = device(&server, "alice", flushing()).await;
    let pin = Request::SetPin {
        pin: "4321".into(),
        proof: None,
    };
    let required = Request::SetPinRequired {
        device: None,
        required: true,
    };
    for request in [pin, required] {
        let set = tv.call(Some(&alice), request).await;
        assert_eq!(set, Response::Ok(Reply::Done));
    }
    item(&tv, &alice, film("1001")).await;
    let bob = tv.login("bob", PASSWORD).await;
    let chosen = tv.call(Some(&bob), Request::ActivateProfile).await;
    assert_eq!(chosen, Response::Ok(Reply::Done));
    plex_sends(&live, EDIT);
    assert_eq!(events.next(A_WHILE).await, None, "alice is locked here");
    tv.close().await;
    server.stop().await;
}

/// A film alice opened, in a library then no longer served (the server
/// still configured): its edit is not told, though no sharing rule
/// hides it.
#[tokio::test]
async fn a_film_of_a_library_no_longer_served_is_not_told() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Edited")]));
    let pms = pms(films).await;
    let (server, live) = server("content-changed-unserved", &pms).await;
    let (tv, alice, mut events) = device(&server, "alice", flushing()).await;
    item(&tv, &alice, film("1001")).await;
    live.replace(Some(composite(&pms, &["3"])));
    plex_sends(&live, EDIT);
    assert_eq!(events.next(A_WHILE).await, None, "plex:2 is not served");
    tv.close().await;
    server.stop().await;
}

/// An app with the catalog cache on, signed in as alice on `server`:
/// its client, alice's session, and the server's id.
async fn app(
    server: &TestServer,
) -> (
    spoolframe_client_sdk::Client,
    spoolframe_client_sdk::Session,
    String,
) {
    use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage};
    let options = ClientOptions {
        lan_discovery: false,
        catalog_cache: Some(Default::default()),
        ..ClientOptions::default()
    };
    let device = Device {
        name: "desk".into(),
        client_name: "sdk-test".into(),
        client_version: "0".into(),
        platform: spoolframe_client_sdk::types::Platform::Linux,
        capabilities: support::mkv_capabilities(),
    };
    let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
        .await
        .unwrap();
    let id = crate::support::key(server.server.id());
    client
        .add_address(&id, server.server.addr().ip_addrs().copied().collect())
        .unwrap();
    client.connect(&id).await.unwrap();
    client.pin(&id, true).await.unwrap();
    let alice = client.sign_in(&id, "alice", PASSWORD, false).await.unwrap();
    (client, alice, id.to_string())
}

fn title(detail: spoolframe_client_sdk::ItemDetail) -> String {
    match detail.item {
        spoolframe_types::Item::Movie(m) => m.title,
        other => panic!("{other:?}"),
    }
}

/// End to end: an app with the catalog cache on opens a film; Plex sends
/// its edit; the app reads it again by itself and its screen is told the
/// answer changed, while another film it keeps stays kept.
#[tokio::test]
async fn an_app_s_open_screen_updates_when_plex_says_its_film_changed() {
    use spoolframe_client_sdk::CatalogKey;
    let films: Films = Arc::new(Mutex::new(vec![
        ("2", "1001", "Before"),
        ("2", "21", "Other"),
    ]));
    let pms = pms(films.clone()).await;
    // Nothing read ahead of an opened film: a subtitle or next-episode
    // read ahead asks Plex for the film again after its reply, so the
    // count of its reads below could grow with no read of the app's.
    let quiet = ServerOptions {
        subtitles_read_ahead: false,
        binge_ahead: false,
        ..ServerOptions::default()
    };
    let (server, live) = server_with("content-changed-sdk", &pms, quiet).await;
    let (client, alice, _) = app(&server).await;
    let mut screen = alice.catalog_changes();
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "Before");
    alice.item(&film("21")).await.unwrap();
    // What one read of a film asks the PMS, each of its parts once.
    let other_reads = asked(&pms, "/library/metadata/21").await;
    films.lock()[0].2 = "After";
    plex_sends(&live, EDIT);
    let changed = tokio::time::timeout(WAIT, screen.recv())
        .await
        .expect("no CatalogChanged within 5 s");
    assert_eq!(changed.map(|c| c.key), Some(CatalogKey::Item(film("1001"))));
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "After");
    alice.item(&film("21")).await.unwrap();
    assert!(asked(&pms, "/library/metadata/1001").await > other_reads);
    assert_eq!(
        asked(&pms, "/library/metadata/21").await,
        other_reads,
        "kept"
    );
    client.close().await;
    server.stop().await;
}

/// The cache keeps how to read each entry again, but not the client: an
/// app that drops every clone of it after a cached read, without
/// closing it, lets it go, and its link to the server closes.
#[tokio::test]
async fn a_client_dropped_after_a_cached_read_is_let_go() {
    let films: Films = Arc::new(Mutex::new(vec![("2", "21", "Old")]));
    let pms = pms(films).await;
    let (server, _live) = server("content-changed-drop", &pms).await;
    let (client, alice, id) = app(&server).await;
    alice.item(&film("21")).await.unwrap();
    let _screen = alice.catalog_changes();
    let mut link = client
        .state(&spoolframe_client_sdk::parse_server_key(&id).unwrap())
        .unwrap();
    let weak = client.downgrade();
    drop(alice);
    drop(client);
    tokio::time::timeout(WAIT, async {
        while weak.upgrade().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the client is kept alive");
    tokio::time::timeout(WAIT, async { while link.changed().await.is_some() {} })
        .await
        .expect("the link stayed open");
    server.stop().await;
}

/// RFC-007: what Plex changed while an app was away from the server was
/// told to no one; once the app is back, what its screen shows is read
/// again, and the screen told.
#[tokio::test]
async fn an_edit_made_while_the_app_was_away_shows_once_it_is_back() {
    use spoolframe_client_sdk::{CatalogKey, ConnectionState};
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Before")]));
    let pms = pms(films.clone()).await;
    let (server, live) = server("content-changed-away", &pms).await;
    let (client, alice, id) = app(&server).await;
    let mut screen = alice.catalog_changes();
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "Before");
    let mut link = client
        .state(&spoolframe_client_sdk::parse_server_key(&id).unwrap())
        .unwrap();
    let (dir, server_clock) = (server.dir.clone(), server.clock.clone());
    server.stop().await;
    while link.current() == ConnectionState::Connected {
        link.changed().await.expect("the client is gone");
    }
    films.lock()[0].2 = "After";
    plex_sends(&live, EDIT);
    let options = ServerOptions {
        catalog: Some(live.clone()),
        clock: Some(server_clock),
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(dir, options).await;
    client
        .add_address(
            &spoolframe_client_sdk::parse_server_key(&id).unwrap(),
            server.server.addr().ip_addrs().copied().collect(),
        )
        .unwrap();
    let changed = tokio::time::timeout(std::time::Duration::from_secs(30), screen.recv())
        .await
        .expect("no CatalogChanged within 30 s of the server coming back");
    assert_eq!(changed.map(|c| c.key), Some(CatalogKey::Item(film("1001"))));
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "After");
    client.close().await;
    server.stop().await;
}

/// The app's link replaced while the server was away (the user set its
/// addresses): the new link is dialled afresh, not by the old one's
/// supervisor, and what its screen shows is still read again, and the
/// screen told.
#[tokio::test]
async fn an_edit_made_before_the_app_s_link_was_replaced_shows_once_it_connects() {
    use spoolframe_client_sdk::{CatalogKey, ConnectionState};
    let films: Films = Arc::new(Mutex::new(vec![("2", "1001", "Before")]));
    let pms = pms(films.clone()).await;
    let (server, live) = server("content-changed-replaced", &pms).await;
    let (client, alice, id) = app(&server).await;
    let mut screen = alice.catalog_changes();
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "Before");
    let mut link = client
        .state(&spoolframe_client_sdk::parse_server_key(&id).unwrap())
        .unwrap();
    let (dir, server_clock) = (server.dir.clone(), server.clock.clone());
    server.stop().await;
    while link.current() == ConnectionState::Connected {
        link.changed().await.expect("the client is gone");
    }
    films.lock()[0].2 = "After";
    plex_sends(&live, EDIT);
    let options = ServerOptions {
        catalog: Some(live.clone()),
        clock: Some(server_clock),
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(dir, options).await;
    client
        .set_server_addresses(
            &spoolframe_client_sdk::parse_server_key(&id).unwrap(),
            server.server.addr().ip_addrs().copied().collect(),
        )
        .await
        .unwrap();
    client
        .connect(&spoolframe_client_sdk::parse_server_key(&id).unwrap())
        .await
        .unwrap();
    let changed = tokio::time::timeout(WAIT, screen.recv())
        .await
        .expect("no CatalogChanged within 5 s of the new link");
    assert_eq!(changed.map(|c| c.key), Some(CatalogKey::Item(film("1001"))));
    assert_eq!(title(alice.item(&film("1001")).await.unwrap()), "After");
    client.close().await;
    server.stop().await;
}
