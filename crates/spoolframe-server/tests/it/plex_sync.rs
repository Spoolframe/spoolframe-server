//! Watch state sync per library and per linked user (P3-12), against a
//! stand-in Plex server that keeps each account's state apart, as a PMS
//! does, and a stand-in plex.tv.

use std::net::SocketAddr;

use serde_json::json;
use spoolframe_admin_api::{
    AdminApiClient, MeApiClient, NewUser, PlexSyncReport, Role, SyncDirection, error_code,
};
use spoolframe_server::principal::Principal;
use spoolframe_server::store::Store;
use spoolframe_server::store::watch::WatchUpdate;
use wiremock::matchers::{header, method, path, path_regex, query_param};
use wiremock::{Match, Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::admin::code;
use crate::plex_link::{link, mount_pin, reaching, root_and_alice, signed_in};
use crate::settings::serve_syncing;

/// One film an account has seen on the stand-in Plex server. Its key's
/// first digit is its section: `11` is in section 1.
#[derive(Clone, Copy)]
pub(crate) struct Seen {
    key: &'static str,
    /// When it was last viewed, Unix seconds.
    at: i64,
    /// Where it stopped, for one in progress; watched without.
    position_ms: Option<u64>,
}

const fn watched(key: &'static str, at: i64) -> Seen {
    Seen {
        key,
        at,
        position_ms: None,
    }
}

fn section(key: &str) -> &str {
    &key[..1]
}

fn metadata(key: &str) -> serde_json::Value {
    json!({
        "ratingKey": key, "type": "movie", "title": format!("Film {key}"),
        "guid": format!("plex://movie/film-{key}"),
        "librarySectionID": section(key).parse::<u32>().unwrap(), "duration": 3_600_000,
    })
}

/// Requests without a token: the owner's, on a PMS that lets LAN clients
/// in without one.
struct NoToken;

impl Match for NoToken {
    fn matches(&self, request: &Request) -> bool {
        !request.headers.contains_key("x-plex-token")
    }
}

/// `/library/metadata/<key>`: the film, in its section; none in section 9,
/// which is films Plex no longer has.
struct Item;

impl Respond for Item {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let key = request.url.path().rsplit('/').next().unwrap_or_default();
        if key.starts_with('9') {
            return ResponseTemplate::new(404);
        }
        ResponseTemplate::new(200)
            .set_body_json(json!({ "MediaContainer": { "Metadata": [metadata(key)] } }))
    }
}

/// A stand-in Plex server called Tower, with three movie sections; each
/// account (by the token it uses there, `None` for no token) has seen
/// what it is given.
pub(crate) async fn tower(accounts: &[(Option<&str>, &[Seen])]) -> MockServer {
    let pms = MockServer::start().await;
    let json = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/identity"))
        .respond_with(json(
            json!({ "MediaContainer": { "machineIdentifier": "tower-machine" } }),
        ))
        .mount(&pms)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(json(
            json!({ "MediaContainer": { "friendlyName": "Tower", "version": "1.41.0" } }),
        ))
        .mount(&pms)
        .await;
    Mock::given(method("GET"))
        .and(path("/library/sections"))
        .respond_with(json(json!({ "MediaContainer": { "Directory": [
            { "key": "1", "type": "movie", "title": "Movies" },
            { "key": "2", "type": "movie", "title": "Kids" },
            { "key": "3", "type": "movie", "title": "Docs" },
        ] } })))
        .mount(&pms)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/library/metadata/\d+$"))
        .respond_with(Item)
        .mount(&pms)
        .await;
    for at in ["/:/scrobble", "/:/unscrobble", "/:/progress"] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200))
            .mount(&pms)
            .await;
    }
    for &(token, seen) in accounts {
        for s in ["1", "2", "3"] {
            for (filter, in_progress) in [("unwatched", false), ("inProgress", true)] {
                let listed: Vec<serde_json::Value> = seen
                    .iter()
                    .filter(|f| section(f.key) == s && f.position_ms.is_some() == in_progress)
                    .map(|f| {
                        let mut m = metadata(f.key);
                        m["lastViewedAt"] = json!(f.at);
                        match f.position_ms {
                            Some(p) => m["viewOffset"] = json!(p),
                            None => m["viewCount"] = json!(1),
                        }
                        m
                    })
                    .collect();
                let mock = Mock::given(method("GET"))
                    .and(path(format!("/library/sections/{s}/all")))
                    .and(query_param(filter, if in_progress { "1" } else { "0" }));
                let mock = match token {
                    Some(token) => mock.and(header("X-Plex-Token", token)),
                    None => mock.and(NoToken),
                };
                mock.respond_with(json(json!({ "MediaContainer": {
                    "totalSize": listed.len(), "Metadata": listed,
                } })))
                .mount(&pms)
                .await;
            }
        }
    }
    pms
}

/// What was written to Plex: each write's endpoint, item and token.
async fn writes(pms: &MockServer) -> Vec<(String, String, Option<String>)> {
    pms.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().starts_with("/:/"))
        .map(|r| {
            let key = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "key")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            let token = r
                .headers
                .get("x-plex-token")
                .map(|v| v.to_str().unwrap().to_owned());
            (r.url.path().to_owned(), key, token)
        })
        .collect()
}

fn scrobble(key: &str, token: Option<&str>) -> (String, String, Option<String>) {
    ("/:/scrobble".into(), key.into(), token.map(Into::into))
}

/// plex.tv's list of the servers each of these accounts reaches: Tower,
/// with that account's own token there.
pub(crate) async fn mount_resources(
    tv: &MockServer,
    tower: &MockServer,
    accounts: &[(&str, &str)],
) {
    for &(account, on_tower) in accounts {
        Mock::given(method("GET"))
            .and(path("/api/v2/resources"))
            .and(header("X-Plex-Token", account))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "name": "Tower", "provides": "server", "clientIdentifier": "tower-machine",
                  "owned": false, "accessToken": on_tower,
                  "connections": [{ "uri": tower.uri(), "local": true, "relay": false }] },
            ])))
            .mount(tv)
            .await;
    }
}

/// `username`'s principal.
async fn principal(store: &Store, username: &str) -> Principal {
    let user = store
        .password_login(username)
        .await
        .unwrap()
        .expect(username);
    Principal::LocalUser(user.id)
}

/// Mark `key` watched for `username` in Spoolframe, as of `at`.
async fn seen_here(store: &Store, username: &str, key: &str, at: i64) {
    seen_here_as(store, username, key, at, &[]).await;
}

/// [`seen_here`], of the film with `external_ids` that had `key` then.
async fn seen_here_as(
    store: &Store,
    username: &str,
    key: &str,
    at: i64,
    external_ids: &[spoolframe_types::ExternalId],
) {
    let media_id: spoolframe_types::MediaId = format!("plex:movie:{key}").parse().unwrap();
    store
        .save_watch_at(
            principal(store, username).await,
            WatchUpdate {
                media_id: &media_id,
                show_id: None,
                external_ids,
                show_ids: &[],
                position_ms: None,
                duration_ms: Some(3_600_000),
                watched: true,
                unhide: false,
            },
            at,
        )
        .await
        .unwrap();
}

/// Now, Unix seconds.
fn now() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(now.as_secs()).unwrap()
}

/// `username`'s state of `key` in Spoolframe: watched, and as of when.
async fn state_here(store: &Store, username: &str, key: &str) -> Option<(bool, Option<i64>, i64)> {
    store
        .all_watch(principal(store, username).await)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.media_id.to_string() == format!("plex:movie:{key}"))
        .map(|r| (r.watched, r.position_ms, r.updated_at))
}

fn of<'a>(reports: &'a [PlexSyncReport], username: &str) -> &'a PlexSyncReport {
    reports
        .iter()
        .find(|r| r.username == username)
        .unwrap_or_else(|| panic!("no report for {username}: {reports:?}"))
}

pub(crate) fn library(name: &str, section: &str, sync: &str) -> String {
    format!(
        r#"{{ name = "{name}"; kind = "movies"; plex {{ server = "plex"; section = "{section}"; sync = "{sync}"; }} }}"#
    )
}

async fn add_user(root: &jsonrpsee::ws_client::WsClient, addr: SocketAddr, name: &str) {
    root.user_add(NewUser {
        username: name.into(),
        display_name: None,
        password: format!("{name}'s horse"),
        role: Role::Consumer,
    })
    .await
    .unwrap();
    let _ = signed_in(addr, name, &format!("{name}'s horse")).await;
}

/// After a Plex rebuild, a key can be another film's. A state saved here
/// for the film that had it is not sent to the one that has it now; one
/// whose film still has its key is.
#[tokio::test]
async fn a_state_is_not_sent_to_another_film_that_has_its_key_now() {
    let pms = tower(&[(None, &[])]).await;
    let tv = MockServer::start().await;
    let file = format!(
        "plex {{ url = \"{}\"; watch_sync {{ user = \"root\"; }} }}",
        pms.uri()
    );
    let dir = crate::admin::state_dir("sync-reused-key").await;
    let (addr, _) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let _ = root_and_alice(addr).await;
    // Started again: root is the owner.
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let root = signed_in(addr, "root", "correct horse").await;
    let before: [spoolframe_types::ExternalId; 1] = ["plex://movie/before-the-rebuild".into()];
    seen_here_as(&store, "root", "11", 2_000, &before).await;
    seen_here_as(
        &store,
        "root",
        "12",
        2_000,
        &["plex://movie/film-12".into()],
    )
    .await;

    let reports = root.plex_watch_sync(None, false).await.unwrap();
    let run = of(&reports, "root");
    assert_eq!(run.pushed, ["plex:movie:12: watched"], "{run:?}");
    assert_eq!(writes(&pms).await, [scrobble("12", None)]);
    assert_eq!(run.failed.len(), 1, "{run:?}");
    // Its state here is left as it was, for the film to take with it.
    assert_eq!(
        state_here(&store, "root", "11").await,
        Some((true, None, 2_000))
    );
}

#[tokio::test]
async fn two_linked_users_each_sync_their_own_plex_account_and_an_unlinked_one_is_not() {
    let pms = tower(&[
        (Some("alice-on-tower"), &[watched("11", 1_000)]),
        (Some("bob-on-tower"), &[]),
    ])
    .await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_pin(&tv, 78, "tok-bob", "bob").await;
    mount_resources(
        &tv,
        &pms,
        &[("tok-alice", "alice-on-tower"), ("tok-bob", "bob-on-tower")],
    )
    .await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "both")
    );
    let dir = crate::admin::state_dir("sync-per-user").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    add_user(&root, addr, "bob").await;
    add_user(&root, addr, "carol").await;
    let bob = signed_in(addr, "bob", "bob's horse").await;
    link(&alice).await;
    link(&bob).await;
    // bob and carol watched films here that Plex has not seen.
    seen_here(&store, "bob", "12", 2_000).await;
    seen_here(&store, "carol", "13", 2_000).await;

    let reports = root.plex_watch_sync(None, false).await.unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    let (a, b) = (of(&reports, "alice"), of(&reports, "bob"));
    assert_eq!(a.pulled, ["Film 11: watched"]);
    assert!(a.pushed.is_empty(), "{a:?}");
    assert_eq!(b.pushed, ["plex:movie:12: watched"]);
    assert!(b.pulled.is_empty(), "{b:?}");
    // Each in their own account, with their own token for Tower; carol's
    // film went nowhere.
    assert_eq!(writes(&pms).await, [scrobble("12", Some("bob-on-tower"))]);
    // alice's state is Plex's, as of Plex's time; bob's is his own.
    assert_eq!(
        state_here(&store, "alice", "11").await,
        Some((true, None, 1_000))
    );
    assert_eq!(state_here(&store, "bob", "11").await, None);

    // The newer side won, and nothing comes back: no ping-pong.
    let again = root
        .plex_watch_sync(Some("alice".into()), false)
        .await
        .unwrap();
    assert!(
        again[0].pulled.is_empty() && again[0].pushed.is_empty(),
        "{again:?}"
    );
    assert_eq!(again[0].skipped, 1);

    let overview = root.plex_sync_overview().await.unwrap();
    let user = |name: &str| overview.users.iter().find(|u| u.username == name).unwrap();
    let last = |name: &str| user(name).last_run.clone().unwrap();
    assert_eq!((last("alice").pulled, last("alice").libraries), (0, 1));
    assert_eq!(last("bob").pushed, 1);
    assert_eq!(user("carol").link, None);
    assert_eq!(user("carol").last_run, None);
    assert_eq!(overview.interval_secs, 120);
    assert_eq!(
        code(
            root.plex_watch_sync(Some("carol".into()), false)
                .await
                .unwrap_err()
        ),
        error_code::NOT_CONFIGURED
    );
}

/// P9-12: which way is the person's, on each Plex server: From Plex
/// never writes to Plex, To Plex never writes here; a library left out
/// does neither, whichever way they chose.
#[tokio::test]
async fn a_person_s_direction_holds_on_every_library_but_one_left_out() {
    let pms = tower(&[(
        Some("alice-on-tower"),
        &[
            watched("11", 1_000),
            watched("21", 1_000),
            watched("31", 1_000),
        ],
    )])
    .await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {}, {}, {} ]",
        pms.uri(),
        library("Movies", "1", "both"),
        library("Kids", "2", "to_plex"),
        library("Docs", "3", "off"),
    );
    let dir = crate::admin::state_dir("sync-directions").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    for key in ["12", "22", "32"] {
        seen_here(&store, "alice", key, 2_000).await;
    }
    let id = store.user_by_name("alice").await.unwrap().unwrap().id;
    let set = async |way| {
        store
            .set_plex_sync_direction(Principal::LocalUser(id), &"plex".into(), way)
            .await
            .unwrap();
    };
    let run = async || {
        root.plex_watch_sync(Some("alice".into()), false)
            .await
            .unwrap()
            .remove(0)
    };

    set(SyncDirection::FromPlex).await;
    let from = run().await;
    let mut pulled = from.pulled.clone();
    pulled.sort();
    assert_eq!(pulled, ["Film 11: watched", "Film 21: watched"]);
    assert!(from.pushed.is_empty(), "{from:?}");
    assert!(writes(&pms).await.is_empty());
    // Docs is left out: neither.
    assert_eq!(state_here(&store, "alice", "31").await, None);
    assert_eq!(from.skipped, 2);

    set(SyncDirection::ToPlex).await;
    let to = run().await;
    assert!(to.pulled.is_empty(), "{to:?}");
    let mut pushed = to.pushed.clone();
    pushed.sort();
    assert_eq!(pushed, ["plex:movie:12: watched", "plex:movie:22: watched"]);

    set(SyncDirection::Off).await;
    let off = run().await;
    assert!(off.pulled.is_empty() && off.pushed.is_empty(), "{off:?}");
}

/// Review of P9-12: upgraded, a person linked before syncs as the config
/// did. A library set to `from_plex` never writes to Plex, though the
/// direction is now each person's and Both until they choose.
#[tokio::test]
async fn a_from_plex_library_never_writes_to_plex_after_the_upgrade() {
    let pms = tower(&[(Some("alice-on-tower"), &[watched("11", 1_000)])]).await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "from_plex"),
    );
    let dir = crate::admin::state_dir("sync-seeded").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    // Linked before the upgrade.
    link(&alice).await;
    seen_here(&store, "alice", "12", 2_000).await;
    // The upgraded server's first start seeds the directions.
    let config = spoolframe_server::config::ServerConfig::parse(&format!(
        "schema = \"spoolframe.server.v1\";\n{file}"
    ))
    .unwrap();
    let accounts = spoolframe_server::plex_accounts::PlexAccounts::new(
        spoolframe_server::config::secrets::Secrets::new(dir.as_ref()),
        store.clone(),
        reaching(&tv).plex_site(),
        None,
    );
    assert!(
        spoolframe_server::plex_sync_seed::seed(&config, &accounts)
            .await
            .unwrap()
    );
    let run = root
        .plex_watch_sync(Some("alice".into()), false)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(run.pulled, ["Film 11: watched"]);
    assert!(run.pushed.is_empty(), "{run:?}");
    assert!(writes(&pms).await.is_empty());
    // Once: a choice made since is kept.
    let id = store.user_by_name("alice").await.unwrap().unwrap().id;
    store
        .set_plex_sync_direction(
            Principal::LocalUser(id),
            &"plex".into(),
            SyncDirection::Both,
        )
        .await
        .unwrap();
    assert!(
        !spoolframe_server::plex_sync_seed::seed(&config, &accounts)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .plex_sync_direction(Principal::LocalUser(id), &"plex".into())
            .await
            .unwrap(),
        SyncDirection::Both
    );
}

/// The user's dev server, as PX-04 left it: `watch_sync { user = … }` on a
/// LAN PMS without a token, no libraries chosen. It keeps syncing as it
/// did, with nothing to do: every library of the server both ways, no
/// token sent, and plex.tv never asked.
#[tokio::test]
async fn the_owner_s_px_04_setup_keeps_syncing_as_before() {
    let pms = tower(&[(
        None,
        &[
            watched("11", 1_000),
            watched("21", 1_000),
            Seen {
                key: "31",
                at: 1_500,
                position_ms: Some(600_000),
            },
        ],
    )])
    .await;
    let tv = MockServer::start().await;
    let file = format!(
        "plex {{ url = \"{}\"; watch_sync {{ user = \"root\"; }} }}",
        pms.uri()
    );
    let dir = crate::admin::state_dir("sync-owner").await;
    let (addr, _) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let _ = root_and_alice(addr).await;
    // The server started again, as after setting up: root is the owner.
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let root = signed_in(addr, "root", "correct horse").await;
    seen_here(&store, "root", "12", 2_000).await;
    // Gone from Plex: nothing to send it to.
    seen_here(&store, "root", "91", 2_000).await;

    let reports = root.plex_watch_sync(None, false).await.unwrap();
    assert_eq!(reports.len(), 1, "{reports:?}");
    let run = of(&reports, "root");
    assert_eq!(
        run.pulled,
        [
            "Film 11: watched",
            "Film 21: watched",
            "Film 31: at 0:10:00"
        ]
    );
    assert_eq!(run.pushed, ["plex:movie:12: watched"]);
    assert_eq!(writes(&pms).await, [scrobble("12", None)]);
    assert_eq!(
        state_here(&store, "root", "31").await,
        Some((false, Some(600_000), 1_500))
    );
    assert!(tv.received_requests().await.unwrap().is_empty());
    let overview = root.plex_sync_overview().await.unwrap();
    let owner = overview
        .users
        .iter()
        .find(|u| u.username == "root")
        .unwrap();
    assert!(owner.link.as_ref().unwrap().by_config);
    assert_eq!(owner.last_run.as_ref().unwrap().libraries, 3);
}

/// A Plex server that cannot be reached skips its libraries with a note,
/// and the others sync.
#[tokio::test]
async fn a_server_out_of_reach_is_a_note_and_the_others_sync() {
    let pms = tower(&[(Some("alice-on-tower"), &[watched("11", 1_000)])]).await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    // Held to the end: a port let go at once can be another test's
    // stand-in by the time the sync reaches it, one that answers.
    let cabin = crate::support::Refusing::bound();
    let file = format!(
        r#"plex {{ url = "{}"; servers [ {{ id = "cabin"; name = "Cabin"; url = "{}"; }} ] }}
           libraries [ {}, {{ name = "Cabin movies"; kind = "movies"; plex {{ server = "cabin"; section = "1"; sync = "both"; }} }} ]"#,
        pms.uri(),
        cabin.url(),
        library("Movies", "1", "both"),
    );
    let dir = crate::admin::state_dir("sync-cabin-down").await;
    let (addr, _store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    let run = root
        .plex_watch_sync(Some("alice".into()), false)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(run.pulled, ["Film 11: watched"]);
    assert_eq!(run.notes, ["Cabin movies skipped: Cabin can't be reached"]);
    let overview = root.plex_sync_overview().await.unwrap();
    let alice = overview.users.iter().find(|u| u.username == "alice");
    assert_eq!(alice.unwrap().last_run.as_ref().unwrap().notes, run.notes);
}

/// A link starts the user's runs at once; unlinking stops them.
#[tokio::test]
async fn a_new_link_is_synced_at_once_and_an_unlinked_user_no_more() {
    let pms = tower(&[(Some("alice-on-tower"), &[watched("11", 1_000)])]).await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "both")
    );
    let dir = crate::admin::state_dir("sync-scheduled").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), true).await;
    let (_root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    let mut synced = None;
    for _ in 0..100 {
        synced = alice.plex_link().await.unwrap().last_run;
        if synced.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(synced.expect("synced after linking").pulled, 1);
    assert_eq!(
        state_here(&store, "alice", "11").await,
        Some((true, None, 1_000))
    );
    alice.plex_unlink().await.unwrap();
    let mut user = alice.plex_link().await.unwrap();
    for _ in 0..100 {
        if user.last_run.is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        user = alice.plex_link().await.unwrap();
    }
    assert_eq!((user.link, user.last_run), (None, None));
}

/// Tower's owner, `root`, syncing with no token as PX-04 set up, on a
/// server started again since setup: what is synced is the PMS's own
/// account.
async fn owner_syncing(
    pms: &MockServer,
    test: &str,
) -> (
    jsonrpsee::ws_client::WsClient,
    Store,
    spoolframe_test_dir::TestDir,
) {
    let dir = crate::admin::state_dir(test).await;
    let (addr, _) = serve_syncing(
        dir.as_ref(),
        &owner_file(pms),
        reaching(&MockServer::start().await),
        false,
    )
    .await;
    let _ = root_and_alice(addr).await;
    let (root, store) = owner_restarted(pms, &dir).await;
    (root, store, dir)
}

fn owner_file(pms: &MockServer) -> String {
    format!(
        "plex {{ url = \"{}\"; watch_sync {{ user = \"root\"; }} }}",
        pms.uri()
    )
}

/// [`owner_syncing`]'s server started again: a new sync, on the same
/// database.
async fn owner_restarted(
    pms: &MockServer,
    dir: &spoolframe_test_dir::TestDir,
) -> (jsonrpsee::ws_client::WsClient, Store) {
    let tv = MockServer::start().await;
    let (addr, store) = serve_syncing(dir.as_ref(), &owner_file(pms), reaching(&tv), false).await;
    (signed_in(addr, "root", "correct horse").await, store)
}

/// Every user here now as the upgrade to kept baselines finds them: what
/// their accounts listed before is unknown.
async fn upgraded(dir: &spoolframe_test_dir::TestDir) {
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.as_ref().join("spoolframe.db")),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plex_sync_links (user_id, generation, unknown) SELECT id, 0, 1 FROM users",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

/// From now on, Tower lists nothing in section 1 for the account behind
/// `token` (`None`: no token).
async fn lists_nothing(pms: &MockServer, token: Option<&str>) {
    for (filter, value) in [("unwatched", "0"), ("inProgress", "1")] {
        let mock = Mock::given(method("GET"))
            .and(path("/library/sections/1/all"))
            .and(query_param(filter, value));
        let mock = match token {
            Some(token) => mock.and(header("X-Plex-Token", token)),
            None => mock.and(NoToken),
        };
        mock.respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "MediaContainer": { "totalSize": 0, "Metadata": [] } })),
        )
        .with_priority(1)
        .mount(pms)
        .await;
    }
}

/// From now on, Tower reads film `key` by its key as watched.
async fn reads_watched(pms: &MockServer, key: &str) {
    let mut m = metadata(key);
    m["viewCount"] = json!(1);
    m["lastViewedAt"] = json!(1_000);
    Mock::given(method("GET"))
        .and(path(format!("/library/metadata/{key}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "MediaContainer": { "Metadata": [m] } })),
        )
        .with_priority(1)
        .mount(pms)
        .await;
}

async fn sync_root(root: &jsonrpsee::ws_client::WsClient) -> PlexSyncReport {
    root.plex_watch_sync(Some("root".into()), false)
        .await
        .unwrap()
        .remove(0)
}

/// An item missing from Plex's listing is cleared here only once Plex,
/// asked for it by its key, has it neither watched nor started: a listing
/// that left out a watched film does not clear it.
#[tokio::test]
async fn an_item_left_out_of_a_listing_is_cleared_only_once_plex_says_it_is_unwatched() {
    let pms = tower(&[(None, &[watched("11", 1_000), watched("12", 1_000)])]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-clear-confirmed").await;
    assert_eq!(sync_root(&root).await.pulled.len(), 2);
    lists_nothing(&pms, None).await;
    // 11 is still watched, read by its key; 12 was marked unwatched.
    reads_watched(&pms, "11").await;
    let _ = sync_root(&root).await;
    assert_eq!(
        state_here(&store, "root", "11").await,
        Some((true, None, 1_000))
    );
    assert_eq!(
        state_here(&store, "root", "12").await.map(|s| s.0),
        Some(false)
    );
    assert!(writes(&pms).await.is_empty());
}

/// Films 1000 to 1024, each watched in Plex.
fn twenty_five() -> (Vec<&'static str>, Vec<Seen>) {
    let keys: Vec<&'static str> = (1000..1025)
        .map(|k| &*Box::leak(k.to_string().into_boxed_str()))
        .collect();
    let seen = keys.iter().map(|&k| watched(k, 1_000)).collect();
    (keys, seen)
}

/// Every film the last listing had gone from the next one at once, and
/// most of them still watched when Plex is asked for each by its key, is
/// a listing gone wrong, not a person unwatching their history: nothing
/// is cleared that run, not even the few Plex reads as unwatched.
#[tokio::test]
async fn a_listing_that_lost_most_of_its_films_clears_nothing() {
    let (keys, seen) = twenty_five();
    let pms = tower(&[(None, &seen)]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-mass-clear").await;
    assert_eq!(sync_root(&root).await.pulled.len(), 25);
    lists_nothing(&pms, None).await;
    for key in &keys[..15] {
        reads_watched(&pms, key).await;
    }
    let run = sync_root(&root).await;
    for key in &keys {
        assert_eq!(
            state_here(&store, "root", key).await,
            Some((true, None, 1_000)),
            "{key}: {run:?}"
        );
    }
    assert!(!run.notes.is_empty(), "{run:?}");
    // Nor is the history sent back.
    assert!(writes(&pms).await.is_empty());
}

/// A season unwatched in Plex at once is many items gone from the
/// listing, each of which Plex, asked by its key, has unwatched: it is
/// taken, a run's share at a time, and all of it arrives.
#[tokio::test]
async fn many_items_unwatched_in_plex_at_once_arrive_over_runs() {
    let (keys, seen) = twenty_five();
    let pms = tower(&[(None, &seen)]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-mass-unwatch").await;
    assert_eq!(sync_root(&root).await.pulled.len(), 25);
    lists_nothing(&pms, None).await;
    let first = sync_root(&root).await;
    assert_eq!(first.pulled.len(), 20, "{first:?}");
    let second = sync_root(&root).await;
    assert_eq!(second.pulled.len(), 5, "{second:?}");
    for key in &keys {
        assert_eq!(
            state_here(&store, "root", key).await.map(|s| s.0),
            Some(false),
            "{key}"
        );
    }
    assert!(writes(&pms).await.is_empty());
}

/// A push Plex acknowledged but did not keep is not in the next listing.
/// That is no unwatch in Plex: the state here is kept, and sent again.
#[tokio::test]
async fn a_push_plex_did_not_keep_is_not_taken_as_an_unwatch() {
    let pms = tower(&[(None, &[watched("11", 1_000)])]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-push-not-kept").await;
    seen_here(&store, "root", "12", 2_000).await;
    let first = sync_root(&root).await;
    assert_eq!(first.pushed, ["plex:movie:12: watched"], "{first:?}");
    let second = sync_root(&root).await;
    assert_eq!(
        state_here(&store, "root", "12").await,
        Some((true, None, 2_000)),
        "{second:?}"
    );
    assert_eq!(second.pushed, ["plex:movie:12: watched"], "{second:?}");
}

/// A listing that leaves out a film Plex has watched, read by its key,
/// sends no scrobble for it: Plex has it, and a scrobble would only add a
/// play to its history.
#[tokio::test]
async fn a_watch_plex_has_but_did_not_list_is_not_sent() {
    let pms = tower(&[(None, &[watched("11", 1_000)])]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-unlisted-watched").await;
    seen_here(&store, "root", "12", 2_000).await;
    reads_watched(&pms, "12").await;
    let run = sync_root(&root).await;
    assert!(run.pushed.is_empty(), "{run:?}");
    assert!(writes(&pms).await.is_empty(), "{run:?}");
}

/// What Plex listed is kept over a restart: a film unwatched in Plex
/// while the server was down is cleared here at the first run after, not
/// sent back.
#[tokio::test]
async fn what_plex_listed_is_kept_over_a_restart() {
    let pms = tower(&[(None, &[watched("11", 1_000)])]).await;
    let (root, store, dir) = owner_syncing(&pms, "sync-restart").await;
    assert_eq!(sync_root(&root).await.pulled, ["Film 11: watched"]);
    // Down; meanwhile 11 is marked unwatched in Plex.
    lists_nothing(&pms, None).await;
    let (root, _) = owner_restarted(&pms, &dir).await;
    let run = sync_root(&root).await;
    assert_eq!(run.pulled, ["plex:movie:11: unwatched"], "{run:?}");
    assert_eq!(
        state_here(&store, "root", "11").await.map(|s| s.0),
        Some(false)
    );
    assert!(writes(&pms).await.is_empty());
}

/// The first run after the upgrade to kept baselines knows nothing of
/// what Plex listed before: a film watched here long ago that Plex does
/// not list may have been marked unwatched there. Nothing is cleared, and
/// it is not sent back, then or after a restart; what Plex lists is
/// recorded, and a change made here since is sent.
#[tokio::test]
async fn the_first_run_after_the_upgrade_sends_and_clears_nothing_old() {
    let pms = tower(&[(None, &[watched("11", 1_000)])]).await;
    let (root, store, dir) = owner_syncing(&pms, "sync-upgrade").await;
    upgraded(&dir).await;
    seen_here(&store, "root", "12", 2_000).await;
    let first = sync_root(&root).await;
    assert_eq!(first.pulled, ["Film 11: watched"], "{first:?}");
    assert!(first.pushed.is_empty(), "{first:?}");
    assert!(sync_root(&root).await.pushed.is_empty());
    // Started again, 11 since marked unwatched in Plex: the baseline
    // recorded at the first run clears it, and 12 is still held back.
    lists_nothing(&pms, None).await;
    let (root, _) = owner_restarted(&pms, &dir).await;
    let run = sync_root(&root).await;
    assert_eq!(run.pulled, ["plex:movie:11: unwatched"], "{run:?}");
    assert!(writes(&pms).await.is_empty(), "{run:?}");
    assert_eq!(
        state_here(&store, "root", "12").await,
        Some((true, None, 2_000))
    );
    seen_here(&store, "root", "13", now()).await;
    let run = sync_root(&root).await;
    assert_eq!(run.pushed, ["plex:movie:13: watched"], "{run:?}");
}

/// A clear that could not be made is made at a later run: it is never
/// taken as state only Spoolframe has, and sent back to Plex.
#[tokio::test]
async fn a_clear_that_failed_is_not_sent_back_at_the_next_run() {
    let pms = tower(&[(None, &[watched("11", 1_000)])]).await;
    let (root, store, _dir) = owner_syncing(&pms, "sync-clear-failed").await;
    assert_eq!(sync_root(&root).await.pulled.len(), 1);
    lists_nothing(&pms, None).await;
    // Asked which library 11 is in, Plex answers; asked about 11 itself
    // after that, once, it cannot.
    let mut m = metadata("11");
    m["viewCount"] = json!(1);
    Mock::given(method("GET"))
        .and(path("/library/metadata/11"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "MediaContainer": { "Metadata": [m] } })),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&pms)
        .await;
    Mock::given(method("GET"))
        .and(path("/library/metadata/11"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&pms)
        .await;
    let failed = sync_root(&root).await;
    assert_eq!(failed.failed.len(), 1, "{failed:?}");
    let run = sync_root(&root).await;
    assert!(writes(&pms).await.is_empty(), "{run:?}");
    assert_eq!(
        state_here(&store, "root", "11").await.map(|s| s.0),
        Some(false)
    );
}

/// Film A moved from key 11 to 12 and film B took 11. The first run
/// sends nothing to B and pulls A at 12, which takes A's ids with it; at
/// the second run 11's state still is not B's to be given.
#[tokio::test]
async fn a_key_found_to_be_another_film_s_stays_so_at_the_next_run() {
    let pms = tower(&[(Some("alice-on-tower"), &[watched("12", 1_000)])]).await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "both")
    );
    let dir = crate::admin::state_dir("sync-recycled-key").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    // A, seen at 11 before the rebuild: its id is what Plex gives 12 now.
    seen_here_as(
        &store,
        "alice",
        "11",
        2_000,
        &["plex://movie/film-12".into()],
    )
    .await;
    let run = async || {
        root.plex_watch_sync(Some("alice".into()), false)
            .await
            .unwrap()
            .remove(0)
    };
    let first = run().await;
    assert_eq!(first.pulled, ["Film 12: watched"], "{first:?}");
    let second = run().await;
    assert!(writes(&pms).await.is_empty(), "{second:?}");
    assert_eq!(second.failed.len(), 1, "{second:?}");
}

/// The same, over a restart and into a To Plex library: the key found to
/// be another film's is still known to be, and nothing is sent to it.
#[tokio::test]
async fn a_key_found_to_be_another_film_s_stays_so_after_a_restart() {
    let pms = tower(&[(Some("alice-on-tower"), &[watched("12", 1_000)])]).await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(&tv, &pms, &[("tok-alice", "alice-on-tower")]).await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "both")
    );
    let dir = crate::admin::state_dir("sync-recycled-key-restart").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let (root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    // A, seen at 11 before the rebuild: its id is what Plex gives 12 now.
    seen_here_as(
        &store,
        "alice",
        "11",
        2_000,
        &["plex://movie/film-12".into()],
    )
    .await;
    let first = root
        .plex_watch_sync(Some("alice".into()), false)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(first.pulled, ["Film 12: watched"], "{first:?}");
    assert_eq!(first.failed.len(), 1, "{first:?}");

    // Started again, and alice now sends her state to Plex only.
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), false).await;
    let root = signed_in(addr, "root", "correct horse").await;
    let id = store.user_by_name("alice").await.unwrap().unwrap().id;
    store
        .set_plex_sync_direction(
            Principal::LocalUser(id),
            &"plex".into(),
            SyncDirection::ToPlex,
        )
        .await
        .unwrap();
    let run = root
        .plex_watch_sync(Some("alice".into()), false)
        .await
        .unwrap()
        .remove(0);
    assert!(writes(&pms).await.is_empty(), "{run:?}");
    assert_eq!(run.failed.len(), 1, "{run:?}");
}

/// A run under the old link that was going on when alice linked another
/// Plex account leaves nothing behind for the new one's runs: what the
/// old account listed does not clear her history under the new one.
#[tokio::test]
async fn a_run_going_on_at_a_relink_does_not_feed_the_new_account_s_runs() {
    let pms = tower(&[
        (Some("alice-on-tower"), &[watched("11", 1_000)]),
        (Some("alice2-on-tower"), &[]),
    ])
    .await;
    let tv = MockServer::start().await;
    mount_pin(&tv, 77, "tok-alice", "alice").await;
    mount_resources(
        &tv,
        &pms,
        &[
            ("tok-alice", "alice-on-tower"),
            ("tok-alice2", "alice2-on-tower"),
        ],
    )
    .await;
    let file = format!(
        "plex {{ url = \"{}\"; }} libraries [ {} ]",
        pms.uri(),
        library("Movies", "1", "both")
    );
    let dir = crate::admin::state_dir("sync-relink-in-flight").await;
    let (addr, store) = serve_syncing(dir.as_ref(), &file, reaching(&tv), true).await;
    let (root, alice) = root_and_alice(addr).await;
    link(&alice).await;
    for _ in 0..100 {
        if state_here(&store, "alice", "11").await.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        state_here(&store, "alice", "11").await,
        Some((true, None, 1_000))
    );
    // The old account's listing is slow from now on: a run of root's is
    // still reading it when alice links again.
    for (filter, value) in [("unwatched", "0"), ("inProgress", "1")] {
        let mut m = metadata("11");
        m["lastViewedAt"] = json!(1_000);
        m["viewCount"] = json!(1);
        let listed = if filter == "unwatched" {
            vec![m]
        } else {
            vec![]
        };
        Mock::given(method("GET"))
            .and(path("/library/sections/1/all"))
            .and(query_param(filter, value))
            .and(header("X-Plex-Token", "alice-on-tower"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "MediaContainer": {
                        "totalSize": listed.len(), "Metadata": listed,
                    } }))
                    .set_delay(std::time::Duration::from_millis(1_500)),
            )
            .with_priority(1)
            .mount(&pms)
            .await;
    }
    let root = std::sync::Arc::new(root);
    let in_flight = {
        let root = root.clone();
        tokio::spawn(async move { root.plex_watch_sync(Some("alice".into()), false).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    mount_pin(&tv, 78, "tok-alice2", "alice").await;
    link(&alice).await;
    in_flight.await.unwrap().unwrap();
    // The new account's run, which waited for that one.
    let sent = scrobble("11", Some("alice2-on-tower"));
    for _ in 0..100 {
        let cleared = state_here(&store, "alice", "11")
            .await
            .is_some_and(|s| !s.0);
        if cleared || writes(&pms).await.contains(&sent) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        state_here(&store, "alice", "11").await,
        Some((true, None, 1_000))
    );
    assert!(writes(&pms).await.contains(&sent));
}
