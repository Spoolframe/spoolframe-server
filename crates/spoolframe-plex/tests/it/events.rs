//! A Plex server's event stream followed (RFC-007): what an event changes
//! is read again at the next read, and nothing else is.
//!
//! The fake PMS serves `/:/eventsource/notifications` from a channel per
//! connection, and films by key from a table the test changes. The events
//! sent are `src/events/fixtures/`, made from production recordings with
//! every title, id and uuid replaced.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use spoolframe_catalog::Catalog;
use spoolframe_plex::events::EventKind;
use spoolframe_plex::{Changes, EventStats, Listener, PlexCatalog, Tag};
use spoolframe_types::{MediaId, MediaKind, Namespace};
use tokio::sync::mpsc;

const EDIT: &str = include_str!("../../src/events/fixtures/edit.sse");
const DELETE: &str = include_str!("../../src/events/fixtures/delete.sse");
const SCAN_EPISODES: &str = include_str!("../../src/events/fixtures/scan-episodes.sse");

const TOKEN: &str = "secret-token-1234";

type Stream = mpsc::UnboundedReceiver<String>;

#[derive(Default)]
struct Pms {
    /// One per connection, in order; none left is a stream that says
    /// nothing.
    streams: Mutex<VecDeque<Stream>>,
    /// Each film's title by key; a key without one is not found.
    titles: Mutex<HashMap<String, String>>,
    /// Each episode's season and show by key.
    parents: Mutex<HashMap<String, (String, String)>>,
    /// Each request's path, and its token header.
    asked: Mutex<Vec<(String, Option<String>)>>,
}

impl Pms {
    fn asked(&self) -> Vec<String> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn title(&self, key: &str, title: Option<&str>) {
        let mut titles = self.titles.lock().unwrap();
        match title {
            Some(title) => titles.insert(key.into(), title.into()),
            None => titles.remove(key),
        };
    }

    /// Episode `key` is of season `season` of show `show`.
    fn episode(&self, key: &str, season: &str, show: &str) {
        self.parents
            .lock()
            .unwrap()
            .insert(key.into(), (season.into(), show.into()));
    }

    /// The reads of items by key.
    fn metadata_reads(&self) -> Vec<String> {
        self.asked()
            .into_iter()
            .filter(|p| p.starts_with("/library/metadata/"))
            .collect()
    }

    /// A connection's events: what the test sends on the returned end.
    fn stream(&self) -> mpsc::UnboundedSender<String> {
        let (send, receive) = mpsc::unbounded_channel();
        self.streams.lock().unwrap().push_back(receive);
        send
    }
}

async fn serve(State(pms): State<Arc<Pms>>, uri: Uri, headers: HeaderMap) -> Response {
    let token = headers
        .get("X-Plex-Token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    pms.asked
        .lock()
        .unwrap()
        .push((uri.path().to_owned(), token));
    // No query carries the token either.
    assert!(!uri.query().unwrap_or_default().contains(TOKEN));
    if uri.path() == "/:/eventsource/notifications" {
        let stream = pms.streams.lock().unwrap().pop_front();
        let body = match stream {
            Some(receive) => Body::from_stream(futures_util::stream::unfold(
                receive,
                |mut receive| async move {
                    let text = receive.recv().await?;
                    Some((Ok::<_, std::io::Error>(text), receive))
                },
            )),
            None => Body::from_stream(futures_util::stream::pending::<
                Result<String, std::io::Error>,
            >()),
        };
        return ([("content-type", "text/event-stream")], body).into_response();
    }
    let Some(keys) = uri.path().strip_prefix("/library/metadata/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let titles = pms.titles.lock().unwrap();
    let parents = pms.parents.lock().unwrap();
    let metadata: Vec<_> = keys
        .split(',')
        .filter_map(|key| {
            if let Some((season, show)) = parents.get(key) {
                return Some(json!({
                    "ratingKey": key, "key": format!("/library/metadata/{key}"),
                    "type": "episode", "title": "Episode", "librarySectionID": 3,
                    "parentRatingKey": season, "grandparentRatingKey": show,
                }));
            }
            let title = titles.get(key)?;
            Some(json!({
                "ratingKey": key, "key": format!("/library/metadata/{key}"),
                "type": "movie", "title": title, "librarySectionID": 2,
            }))
        })
        .collect();
    if metadata.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(json!({"MediaContainer": {"librarySectionID": 2, "Metadata": metadata}}))
        .into_response()
}

/// A fake PMS, and a catalog of it as server `server`, following
/// `changes`.
async fn pms(server: &str, changes: &Arc<Changes>) -> (Arc<Pms>, Arc<PlexCatalog>) {
    let pms = Arc::new(Pms::default());
    let app = axum::Router::new().fallback(serve).with_state(pms.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let catalog = PlexCatalog::new(
        format!("http://{address}").parse().unwrap(),
        Some(TOKEN.into()),
    )
    .unwrap()
    .following(changes.clone(), server);
    (pms, Arc::new(catalog))
}

/// Follow `catalog`'s stream on a task, noticing silence after `silent`,
/// gathering orphans for a fifth of a second.
fn listen(catalog: &Arc<PlexCatalog>, silent: Duration) -> Arc<EventStats> {
    let stats = Arc::new(EventStats::default());
    let listener = Listener::new(catalog, stats.clone())
        .unwrap()
        .timed(silent, Duration::from_millis(10))
        .gathering_orphans_for(Duration::from_millis(200));
    tokio::spawn(listener.run());
    stats
}

/// Wait until `done`, five seconds at most.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn timelines(stats: &EventStats) -> u64 {
    stats
        .counts()
        .events
        .iter()
        .find(|(kind, _)| *kind == EventKind::Timeline)
        .map_or(0, |(_, n)| *n)
}

fn films(keys: &[&str]) -> Vec<MediaId> {
    keys.iter()
        .map(|k| MediaId::new(Namespace::Plex, MediaKind::Movie, *k).unwrap())
        .collect()
}

fn titles(items: &[spoolframe_types::Item]) -> Vec<String> {
    items
        .iter()
        .map(|i| match i {
            spoolframe_types::Item::Movie(m) => m.title.clone(),
            other => panic!("not a film: {other:?}"),
        })
        .collect()
}

/// A fixture as sent on the wire: its `#` header left out.
fn wire(fixture: &str) -> String {
    fixture
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[tokio::test]
async fn an_edit_and_a_delete_show_on_the_next_read_and_the_rest_stay_kept() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    pms.title("1001", Some("Before"));
    pms.title("1002", Some("Other"));
    pms.title("2003", Some("Deleted soon"));
    let stream = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    let read = catalog
        .items_by_id(&films(&["1001", "1002", "2003"]))
        .await
        .unwrap();
    assert_eq!(titles(&read), ["Before", "Other", "Deleted soon"]);

    pms.title("1001", Some("After"));
    stream.send(wire(EDIT)).unwrap();
    until("the edit is read", || timelines(&stats) == 3).await;
    let asked = pms.asked().len();
    let read = catalog
        .items_by_id(&films(&["1001", "1002"]))
        .await
        .unwrap();
    assert_eq!(titles(&read), ["After", "Other"]);
    assert_eq!(
        pms.asked()[asked..],
        ["/library/metadata/1001".to_owned()],
        "only the edited film is read again"
    );

    pms.title("2003", None);
    stream.send(wire(DELETE)).unwrap();
    until("the delete is read", || timelines(&stats) == 4).await;
    let read = catalog
        .items_by_id(&films(&["2003", "1002"]))
        .await
        .unwrap();
    assert_eq!(titles(&read), ["Other"]);

    // The token went as a header, every time; never in a URL.
    let sent = pms.asked.lock().unwrap().clone();
    assert!(
        sent.iter()
            .all(|(_, token)| token.as_deref() == Some(TOKEN))
    );
    assert!(sent.iter().all(|(path, _)| !path.contains(TOKEN)));
}

#[tokio::test]
async fn a_reconnect_reads_its_server_again_and_not_another() {
    let changes = Changes::new();
    let (plex, first) = pms("plex", &changes).await;
    let (cabin, second) = pms("cabin", &changes).await;
    for pms in [&plex, &cabin] {
        pms.title("1001", Some("Film"));
    }
    let stream = cabin.stream();
    let _again = cabin.stream();
    let stats = listen(&second, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    for catalog in [&first, &second] {
        catalog.items_by_id(&films(&["1001"])).await.unwrap();
    }
    let asked = (plex.asked().len(), cabin.asked().len());

    assert!(changes.following("cabin") && !changes.following("plex"));
    drop(stream);
    until("reconnected", || {
        let counts = stats.counts();
        counts.reconnects == 1 && counts.connected
    })
    .await;
    for catalog in [&first, &second] {
        catalog.items_by_id(&films(&["1001"])).await.unwrap();
    }
    assert_eq!(plex.asked().len(), asked.0, "the other server's stay kept");
    assert_eq!(
        cabin.asked()[asked.1..],
        [
            "/:/eventsource/notifications".to_owned(),
            "/library/metadata/1001".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_silent_stream_is_dropped_and_followed_again() {
    let changes = Changes::new();
    let (_pms, catalog) = pms("plex", &changes).await;
    let stats = listen(&catalog, Duration::from_millis(100));
    until("reconnected after silence", || {
        stats.counts().reconnects >= 2
    })
    .await;
}

/// A PMS, or a proxy before it, that takes the connection and never
/// sends the headers: dropped once a silence is past, and followed again.
#[tokio::test]
async fn a_stream_whose_headers_never_come_is_dropped_and_followed_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Each connection held open, unanswered.
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let catalog = PlexCatalog::new(format!("http://{address}").parse().unwrap(), None)
        .unwrap()
        .following(Changes::new(), "plex");
    let catalog = Arc::new(catalog);
    let stats = listen(&catalog, Duration::from_millis(100));
    until("followed again after silence", || {
        stats.counts().reconnects >= 2
    })
    .await;
}

#[tokio::test]
async fn an_event_that_does_not_parse_is_counted_and_the_stream_goes_on() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    pms.title("1001", Some("Before"));
    let stream = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    catalog.items_by_id(&films(&["1001"])).await.unwrap();
    stream
        .send("event: timeline\ndata: {\"TimelineEntry\":\"Some Title\"}\n\n".into())
        .unwrap();
    stream
        .send("event: somethingNew\ndata: {}\n\n".into())
        .unwrap();
    pms.title("1001", Some("After"));
    stream.send(wire(EDIT)).unwrap();
    until("the edit is read", || timelines(&stats) == 4).await;
    let counts = stats.counts();
    assert_eq!(counts.unparsed, 1);
    assert!(counts.events.contains(&(EventKind::Other, 1)), "{counts:?}");
    let read = catalog.items_by_id(&films(&["1001"])).await.unwrap();
    assert_eq!(titles(&read), ["After"]);
}

/// A line past the cap drops the stream as unreachable, counted, rather
/// than being buffered without end; the next stream is followed.
#[tokio::test]
async fn a_stream_that_sends_too_long_a_line_is_dropped_and_counted() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    let stream = pms.stream();
    let _again = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    let line = "x".repeat(64 << 10);
    for _ in 0..=(spoolframe_plex::events::MOST_BYTES / line.len()) {
        if stream.send(line.clone()).is_err() {
            break;
        }
    }
    until("dropped and reconnected", || {
        let counts = stats.counts();
        counts.too_long == 1 && counts.reconnects == 1 && counts.connected
    })
    .await;
}

/// `fixture`'s events, each as sent on the wire, its header left out.
fn events_of(fixture: &str) -> Vec<String> {
    wire(fixture)
        .split("\n\n")
        .filter(|frame| !frame.trim().is_empty())
        .map(|frame| format!("{frame}\n\n"))
        .collect()
}

/// A timeline entry for episode `key` of section 3, done, with no parent
/// named, as production Plex sends one.
fn episode_done(key: u32) -> String {
    format!(
        "event: timeline\ndata: {{\"TimelineEntry\":{{\"identifier\":\"com.plexapp.plugins.library\",\"sectionID\":\"3\",\"itemID\":\"{key}\",\"type\":4,\"state\":5}}}}\n\n"
    )
}

/// Production Plex names no new episode's parents: the listener asks
/// Plex for them, the three at one go, and what is under their season
/// and their show changes, so an open show reads its episodes again. The
/// section waits for the scan's end.
#[tokio::test]
async fn a_scan_s_new_episodes_change_their_season_and_show_after_one_read() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    for key in ["2004", "2005", "2006"] {
        pms.episode(key, "2002", "2001");
    }
    let stream = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    let before = changes.stamp();
    let mut events = events_of(SCAN_EPISODES);
    let end = events.pop().unwrap();
    stream.send(events.concat()).unwrap();
    for parent in ["2002", "2001"] {
        until("what is under a parent changes", || {
            !changes.fresh(before, &[Tag::children("plex", parent)])
        })
        .await;
    }
    assert_eq!(
        pms.metadata_reads(),
        ["/library/metadata/2004,2005,2006".to_owned()]
    );
    assert!(
        changes.fresh(before, &[Tag::section("plex", "3")]),
        "the section changed before the scan's end"
    );
    stream.send(end).unwrap();
    until("the scan's end changes the section", || {
        !changes.fresh(before, &[Tag::section("plex", "3")])
    })
    .await;
}

/// An edited episode Plex then cannot name the parents of (not found,
/// or Plex failing): its show's and season's replies, tagged with what
/// is under them, not with its section, change with the whole server.
#[tokio::test]
async fn an_episode_whose_parents_are_not_found_changes_its_server() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    let stream = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    let before = changes.stamp();
    stream.send(episode_done(4004)).unwrap();
    until("its parents are asked for", || {
        !pms.metadata_reads().is_empty()
    })
    .await;
    until("the server changes", || {
        !changes.fresh(before, &[Tag::server("plex")])
    })
    .await;
}

/// A scan that adds a thousand episodes at once asks Plex the parents
/// of those before the fold only, a hundred a read: two reads.
#[tokio::test]
async fn a_thousand_episode_import_asks_plex_twice() {
    let changes = Changes::new();
    let (pms, catalog) = pms("plex", &changes).await;
    let episodes = 5000..6000;
    for key in episodes.clone() {
        let season = 6000 + (key - 5000) / 20;
        pms.episode(&key.to_string(), &season.to_string(), "7000");
    }
    let stream = pms.stream();
    let stats = listen(&catalog, Duration::from_secs(30));
    until("connected", || stats.counts().connected).await;
    let before = changes.stamp();
    let mut sent = events_of(SCAN_EPISODES)[..2].concat();
    sent.extend(episodes.map(episode_done));
    stream.send(sent).unwrap();
    let last_looked_up = 6000 + (spoolframe_plex::events::FOLD_AFTER as u32 - 1) / 20;
    until("the last season before the fold changes", || {
        !changes.fresh(
            before,
            &[Tag::children("plex", &last_looked_up.to_string())],
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(pms.metadata_reads().len(), 2);
}
