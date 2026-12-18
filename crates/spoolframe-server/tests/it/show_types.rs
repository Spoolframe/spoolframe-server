//! How a show's episodes are listed (follow-up to P9-12): its type, set
//! by an admin per show, and the order each person reads it in, over the
//! PMS of `watch::pms_with_a_show`: specials 201, season 1 (211, 212)
//! and season 2 (221, 222).

use std::sync::Arc;

use spoolframe_client_ffi::SpoolSession;
use spoolframe_client_sdk::{Client, ClientOptions, Device, MemoryStorage};
use spoolframe_plex::PlexCatalog;
use spoolframe_protocol::{Error, Feature, Features, Reply, Request, Response, SessionId};
use spoolframe_server::catalog::{Composite, LiveCatalog};
use spoolframe_types::{EpisodeOrder, MediaId, MediaKind, Namespace, Numbering, ShowType};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use crate::support::{self, ServerOptions, TestClient, TestServer};

pub(crate) fn episode(key: u32) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key.to_string()).unwrap()
}

pub(crate) fn show() -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Show, "100").unwrap()
}

/// A server over the show's PMS, with alice and bob.
pub(crate) async fn server(test: &str) -> (TestServer, MockServer) {
    let pms = crate::watch::pms_with_a_show().await;
    let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
    let live = LiveCatalog::new(Some(Arc::new(Composite::single("fulcrum-ng", plex))));
    let options = ServerOptions {
        catalog: Some(Arc::new(live)),
        ..ServerOptions::default()
    };
    let server = TestServer::start_with(support::fresh_dir(test).await, options).await;
    server.add_user("alice", "correct horse", None).await;
    server.add_user("bob", "correct horse", None).await;
    (server, pms)
}

/// `name` on a device whose `Hello` named `spoolframe:meta-libraries`.
pub(crate) async fn signed_in(server: &TestServer, name: &str) -> (TestClient, SessionId) {
    let tv = server.client().await;
    tv.hello_with_features(
        spoolframe_types::Platform::Linux,
        Features::only(Feature::MetaLibraries),
    )
    .await;
    let session = tv.login(name, "correct horse").await;
    (tv, session)
}

async fn show_type_of(tv: &TestClient, session: &SessionId, id: MediaId) -> Option<ShowType> {
    match tv.call(Some(session), Request::Item { id }).await {
        Response::Ok(Reply::Item { show_type, .. }) => show_type,
        other => panic!("{other:?}"),
    }
}

async fn order_of(tv: &TestClient, session: &SessionId) -> EpisodeOrder {
    match tv
        .call(Some(session), Request::EpisodeOrder { show: show() })
        .await
    {
        Response::Ok(Reply::EpisodeOrder { order }) => order,
        other => panic!("{other:?}"),
    }
}

/// A show's type, set by an admin, comes with the show (and only the
/// show); the order each person reads it in is theirs alone, Seasons
/// until they choose.
#[tokio::test]
async fn a_show_s_type_comes_with_it_and_its_order_is_each_person_s() {
    let (server, _pms) = server("show-type-order").await;
    let (tv, alice) = signed_in(&server, "alice").await;
    assert_eq!(
        show_type_of(&tv, &alice, show()).await,
        Some(ShowType::Regular)
    );
    server
        .store
        .set_show_type(&show(), ShowType::Anime, "root")
        .await
        .unwrap();
    assert_eq!(
        show_type_of(&tv, &alice, show()).await,
        Some(ShowType::Anime)
    );
    assert_eq!(show_type_of(&tv, &alice, episode(211)).await, None);

    assert_eq!(order_of(&tv, &alice).await, EpisodeOrder::Seasons);
    let set = Request::SetEpisodeOrder {
        show: show(),
        order: EpisodeOrder::Absolute,
    };
    assert_eq!(tv.call(Some(&alice), set).await, Response::Ok(Reply::Done));
    assert_eq!(order_of(&tv, &alice).await, EpisodeOrder::Absolute);
    // The show's page needs one request: its episodes carry the order.
    let Response::Ok(Reply::ShowEpisodes(listed)) = tv
        .call(Some(&alice), Request::ShowEpisodes { show: show() })
        .await
    else {
        panic!("no episodes")
    };
    assert_eq!(listed.order, EpisodeOrder::Absolute);
    let (other, bob) = signed_in(&server, "bob").await;
    assert_eq!(order_of(&other, &bob).await, EpisodeOrder::Seasons);

    for wrong in [
        Request::EpisodeOrder { show: episode(211) },
        Request::SetEpisodeOrder {
            show: show(),
            order: EpisodeOrder::Unknown,
        },
    ] {
        assert!(matches!(
            tv.call(Some(&alice), wrong).await,
            Response::Err(Error::InvalidInput { .. })
        ));
    }
    other.close().await;
    tv.close().await;
    server.stop().await;
}

/// A client that did not name the feature gets no type and cannot ask
/// for the order.
#[tokio::test]
async fn an_older_client_gets_neither() {
    let (server, _pms) = server("show-type-older").await;
    server
        .store
        .set_show_type(&show(), ShowType::Periodic, "root")
        .await
        .unwrap();
    let older = server.client().await;
    older.hello().await;
    let session = older.login("alice", "correct horse").await;
    assert_eq!(show_type_of(&older, &session, show()).await, None);
    assert_eq!(
        older
            .call(Some(&session), Request::EpisodeOrder { show: show() })
            .await,
        Response::Err(Error::Unsupported {
            request: "episode_order".into()
        })
    );
    older.close().await;
    server.stop().await;
}

/// An app that opted in to meta libraries, signed in as alice.
pub(crate) async fn meta_app(server: &TestServer) -> (Client, spoolframe_client_sdk::Session) {
    let options = ClientOptions {
        lan_discovery: false,
        ..ClientOptions::default()
    }
    .meta_libraries();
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
    let session = client
        .sign_in(&id, "alice", "correct horse", false)
        .await
        .unwrap();
    (client, session)
}

/// The SDK's item carries the type, and the app sets and reads the order
/// through the feature's object.
#[tokio::test]
async fn the_sdk_and_the_ffi_read_the_type_and_keep_the_order() {
    let (server, _pms) = server("show-type-sdk").await;
    server
        .store
        .set_show_type(&show(), ShowType::Anime, "root")
        .await
        .unwrap();
    let (client, alice) = meta_app(&server).await;
    let detail = alice.item(&show()).await.unwrap();
    assert_eq!(detail.show_type, Some(ShowType::Anime));
    let alice = SpoolSession::from(alice);
    let meta = alice.meta_libraries().expect("the feature is on");
    let listed = meta.show_episodes(show()).await.unwrap();
    assert_eq!(listed.episodes.len(), 5);
    assert_eq!(listed.numbered_by, Numbering::Counted);
    meta.set_episode_order(show(), EpisodeOrder::Absolute)
        .await
        .unwrap();
    assert_eq!(
        meta.episode_order(show()).await.unwrap(),
        EpisodeOrder::Absolute
    );
    client.close().await;
    server.stop().await;
}

/// A show's episodes, and the absolute number of each that has one.
async fn numbered(tv: &TestClient, session: &SessionId) -> (Vec<(String, Option<u32>)>, Numbering) {
    let Response::Ok(Reply::ShowEpisodes(listed)) = tv
        .call(Some(session), Request::ShowEpisodes { show: show() })
        .await
    else {
        panic!("no episodes")
    };
    let mut numbers: Vec<(String, Option<u32>)> = listed
        .episodes
        .iter()
        .map(|e| {
            let number = listed
                .absolute
                .iter()
                .find(|a| a.episode == *e.id())
                .map(|a| a.number);
            (e.id().to_string(), number)
        })
        .collect();
    numbers.sort();
    (numbers, listed.numbered_by)
}

fn plex(key: u32, number: Option<u32>) -> (String, Option<u32>) {
    (episode(key).to_string(), number)
}

/// Plex gives no absolute number here, so they are counted: one running
/// number across the regular seasons in order, specials left out.
#[tokio::test]
async fn absolute_numbers_are_counted_across_the_regular_seasons() {
    let (server, _pms) = server("show-absolute-counted").await;
    let (tv, alice) = signed_in(&server, "alice").await;
    assert_eq!(
        numbered(&tv, &alice).await,
        (
            vec![
                plex(201, None),
                plex(211, Some(1)),
                plex(212, Some(2)),
                plex(221, Some(3)),
                plex(222, Some(4)),
            ],
            Numbering::Counted
        )
    );
    assert!(matches!(
        tv.call(Some(&alice), Request::ShowEpisodes { show: episode(211) })
            .await,
        Response::Err(Error::InvalidInput { .. })
    ));
    tv.close().await;
    server.stop().await;
}

/// Where Plex numbers every regular episode (`absoluteIndex`, as it does
/// for a show in absolute order), its numbers are the show's: here a
/// library that starts at the second cour.
#[tokio::test]
async fn plex_s_own_absolute_numbers_are_used_when_it_has_them() {
    let (server, pms) = server("show-absolute-plex").await;
    let numbered_by_plex = [
        (201, 0, 1, None),
        (211, 1, 1, Some(26)),
        (212, 1, 2, Some(27)),
        (221, 2, 1, Some(28)),
        (222, 2, 2, Some(29)),
    ]
    .into_iter()
    .map(|(key, s, e, absolute)| {
        let mut episode = crate::watch::plex_episode(key, s, e);
        if let Some(n) = absolute {
            episode["absoluteIndex"] = serde_json::json!(n);
        }
        episode
    })
    .collect();
    Mock::given(method("GET"))
        .and(path("/library/metadata/100/allLeaves"))
        .respond_with(crate::watch::plex_container(numbered_by_plex))
        .with_priority(1)
        .mount(&pms)
        .await;
    let (tv, alice) = signed_in(&server, "alice").await;
    assert_eq!(
        numbered(&tv, &alice).await,
        (
            vec![
                plex(201, None),
                plex(211, Some(26)),
                plex(212, Some(27)),
                plex(221, Some(28)),
                plex(222, Some(29)),
            ],
            Numbering::Plex
        )
    );
    tv.close().await;
    server.stop().await;
}

/// An admin sets a show's type from the admin API (the web's show page),
/// as the apps then get it; an id that is not a show's is refused.
#[tokio::test]
async fn an_admin_sets_a_show_s_type() {
    use spoolframe_admin_api::AdminApiClient;
    let pms = crate::watch::pms_with_a_show().await;
    let file = format!(r#"plex {{ url = "{}"; }}"#, pms.uri());
    let (_addr, root, _dir) = crate::settings::served("show-type-admin", &file).await;
    let id = show().to_string();
    assert_eq!(root.show_type(id.clone()).await.unwrap(), ShowType::Regular);
    root.show_type_set(id.clone(), ShowType::Periodic)
        .await
        .unwrap();
    assert_eq!(root.show_type(id).await.unwrap(), ShowType::Periodic);
    // Kept in the audit list, as who set what (review of PR #80).
    let audit = root.audit_list(0, 10).await.unwrap();
    let set = audit
        .events
        .iter()
        .find(|e| e.action == "show.type")
        .expect("audited");
    assert_eq!(
        (set.actor.as_str(), set.target.as_deref()),
        ("root", Some("plex:show:100 periodic"))
    );
    let refused = root
        .show_type_set(episode(211).to_string(), ShowType::Anime)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("is not a show"), "{refused}");
}

/// Review of PR #80: an order is kept only for a show the person can
/// see; one not in the catalog (or hidden from them) is not found, and
/// nothing is written.
#[tokio::test]
async fn an_order_is_kept_only_for_a_show_they_see() {
    let (server, _pms) = server("show-order-unseen").await;
    let (tv, alice) = signed_in(&server, "alice").await;
    let unseen = MediaId::new(Namespace::Plex, MediaKind::Show, "999").unwrap();
    let set = Request::SetEpisodeOrder {
        show: unseen.clone(),
        order: EpisodeOrder::Absolute,
    };
    assert!(matches!(
        tv.call(Some(&alice), set).await,
        Response::Err(Error::NotFound { .. })
    ));
    let alice_id = server
        .store
        .user_by_name("alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    assert_eq!(
        server
            .store
            .episode_order(
                spoolframe_server::principal::Principal::LocalUser(alice_id),
                &unseen
            )
            .await
            .unwrap(),
        EpisodeOrder::Seasons
    );
    tv.close().await;
    server.stop().await;
}

/// Review of PR #80: a show's episodes and Plex's numbers for them come
/// from one listing, asked once.
#[tokio::test]
async fn show_episodes_ask_plex_for_the_listing_once() {
    let (server, pms) = server("show-episodes-once").await;
    let (tv, alice) = signed_in(&server, "alice").await;
    numbered(&tv, &alice).await;
    let asked = pms
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/library/metadata/100/allLeaves")
        .count();
    assert_eq!(asked, 1);
    tv.close().await;
    server.stop().await;
}
