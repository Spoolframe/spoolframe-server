//! Taking a show off Next up (feature `spoolframe:next-up-remove`), over
//! the PMS of `watch::pms_with_a_show`: show 100, specials 201, season 1
//! (211, 212) and season 2 (221, 222).

use std::time::Duration;

use jsonrpsee::ws_client::WsClient;
use spoolframe_admin_api::MeApiClient;
use spoolframe_protocol::next_up::BlockedShow;
use spoolframe_protocol::{Error, Feature, Features, Reply, Request, Response, SessionId};
use spoolframe_server::principal::Principal;
use spoolframe_server::store::watch::WatchUpdate;
use spoolframe_types::{MediaId, MediaKind, Namespace};
use wiremock::MockServer;

use crate::support::TestClient;
use crate::support::TestServer;
use crate::watch::home;

fn episode(key: u32) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Episode, key.to_string()).unwrap()
}

fn show() -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Show, "100").unwrap()
}

/// A server over the show's PMS, with alice and bob. The PMS answers
/// while it is held.
async fn server(test: &str) -> (TestServer, MockServer) {
    let (server, pms) = crate::next_episode::server(test).await;
    server.add_user("bob", "battery staple", None).await;
    (server, pms)
}

/// `username` on a device whose `Hello` named `features`.
async fn on_a_device(
    server: &TestServer,
    username: &str,
    features: Features,
) -> (TestClient, SessionId) {
    let tv = server.client().await;
    tv.hello_with_features(spoolframe_types::Platform::Linux, features)
        .await;
    let password = match username {
        "alice" => "correct horse",
        _ => "battery staple",
    };
    let session = tv.login(username, password).await;
    (tv, session)
}

async fn with_the_feature(server: &TestServer, username: &str) -> (TestClient, SessionId) {
    on_a_device(server, username, Features::only(Feature::NextUpRemove)).await
}

async fn done(tv: &TestClient, session: &SessionId, request: Request) {
    let response = tv.call(Some(session), request.clone()).await;
    assert_eq!(response, Response::Ok(Reply::Done), "{request:?}");
}

/// Mark `key` watched, a moment after whatever came before it: the store
/// keeps seconds, and a run is judged by what was watched after it was
/// removed.
async fn finish(server: &TestServer, tv: &TestClient, session: &SessionId, key: u32) {
    server.clock.advance(Duration::from_secs(2));
    done(tv, session, Request::MarkWatched { id: episode(key) }).await;
}

/// Next up's episodes, by id.
async fn next_up(tv: &TestClient, session: &SessionId) -> Vec<String> {
    home(tv, session)
        .await
        .next_up
        .iter()
        .map(|item| item.id().to_string())
        .collect()
}

fn ids(keys: &[u32]) -> Vec<String> {
    keys.iter().map(|&key| episode(key).to_string()).collect()
}

/// Progress in episode `key`, not watched: what playing it a while writes.
async fn start(server: &TestServer, username: &str, key: u32) {
    at(server, username, key, Some(600_000)).await;
}

/// Episode `key` not watched, at `position_ms` (none: not started), as a
/// write the server's watch state did not make: its kept Next up is not
/// dropped, so a test moves the clock past it before reading Home.
async fn at(server: &TestServer, username: &str, key: u32, position_ms: Option<i64>) {
    let user = server
        .store
        .list_users()
        .await
        .unwrap()
        .into_iter()
        .find(|u| u.username == username)
        .unwrap()
        .id;
    let id = episode(key).to_string();
    let show = show().to_string();
    let progress = WatchUpdate {
        media_id: &id,
        show_id: Some(&show),
        external_ids: &[],
        show_ids: &[],
        position_ms,
        duration_ms: Some(1_200_000),
        watched: false,
        unhide: true,
    };
    server.clock.advance(Duration::from_secs(2));
    server
        .store
        .save_watch(Principal::LocalUser(user), progress)
        .await
        .unwrap();
}

async fn blocked(tv: &TestClient, session: &SessionId) -> Vec<BlockedShow> {
    match tv
        .call(Some(session), Request::ShowsBlockedFromNextUp)
        .await
    {
        Response::Ok(Reply::ShowsBlockedFromNextUp { shows }) => shows,
        other => panic!("{other:?}"),
    }
}

/// Removing the show takes its episode off Next up, and leaves its
/// watched state as it was.
#[tokio::test]
async fn a_removed_show_leaves_next_up() {
    let (server, _pms) = server("next-up-remove").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));

    done(&tv, &alice, Request::HideShowFromNextUp { show: show() }).await;

    assert_eq!(next_up(&tv, &alice).await, ids(&[]));
    assert!(
        crate::watch::state_of(&tv, &alice, &episode(211))
            .await
            .watched
    );
    tv.close().await;
    server.stop().await;
}

/// Another episode started does not bring the show back; finished, it
/// does, with the episode after it: a new run.
#[tokio::test]
async fn finishing_another_episode_brings_the_next_one_back() {
    let (server, _pms) = server("next-up-new-run").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    done(&tv, &alice, Request::HideShowFromNextUp { show: show() }).await;

    start(&server, "alice", 212).await;
    finish(&server, &tv, &alice, 212).await;

    assert_eq!(next_up(&tv, &alice).await, ids(&[221]));
    tv.close().await;
    server.stop().await;
}

/// Starting an episode does not end a removed run: with its progress
/// cleared again, nothing finished, the show is still off Next up; the
/// undo puts it back, so the row was out by the remove alone.
#[tokio::test]
async fn starting_an_episode_leaves_the_run_removed() {
    let (server, _pms) = server("next-up-started").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    done(&tv, &alice, Request::HideShowFromNextUp { show: show() }).await;

    start(&server, "alice", 212).await;
    at(&server, "alice", 212, None).await;
    // Past the kept Next up: the writes above were the store's own.
    server.clock.advance(Duration::from_secs(10 * 60));

    assert_eq!(next_up(&tv, &alice).await, ids(&[]));
    done(&tv, &alice, Request::UnhideShowFromNextUp { show: show() }).await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));
    tv.close().await;
    server.stop().await;
}

/// Undo puts the run back at once.
#[tokio::test]
async fn unhiding_restores_the_run() {
    let (server, _pms) = server("next-up-unhide").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    done(&tv, &alice, Request::HideShowFromNextUp { show: show() }).await;

    done(&tv, &alice, Request::UnhideShowFromNextUp { show: show() }).await;

    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));
    tv.close().await;
    server.stop().await;
}

/// A blocked show stays off Next up though more of it is watched;
/// unblocked, its next episode is back.
#[tokio::test]
async fn a_blocked_show_stays_out_until_unblocked() {
    let (server, _pms) = server("next-up-block").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    done(&tv, &alice, Request::BlockShowFromNextUp { show: show() }).await;
    finish(&server, &tv, &alice, 212).await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[]));

    done(&tv, &alice, Request::UnblockShowFromNextUp { show: show() }).await;

    assert_eq!(next_up(&tv, &alice).await, ids(&[221]));
    tv.close().await;
    server.stop().await;
}

/// The list names each blocked show with the show as the catalog has
/// it; unblocked, it is gone from the list.
#[tokio::test]
async fn the_list_shows_the_blocked_shows() {
    let (server, _pms) = server("next-up-list").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    assert_eq!(blocked(&tv, &alice).await, []);
    done(&tv, &alice, Request::BlockShowFromNextUp { show: show() }).await;

    let listed = blocked(&tv, &alice).await;

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, show());
    assert_eq!(
        listed[0].show.as_ref().map(|s| s.title.as_str()),
        Some("The Show")
    );
    done(&tv, &alice, Request::UnblockShowFromNextUp { show: show() }).await;
    assert_eq!(blocked(&tv, &alice).await, []);
    tv.close().await;
    server.stop().await;
}

/// One person's remove and block leave another's Next up and list alone.
#[tokio::test]
async fn another_person_is_unaffected() {
    let (server, _pms) = server("next-up-per-person").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    let (bobs_tv, bob) = with_the_feature(&server, "bob").await;
    finish(&server, &tv, &alice, 211).await;
    finish(&server, &bobs_tv, &bob, 211).await;

    done(&tv, &alice, Request::HideShowFromNextUp { show: show() }).await;
    done(&tv, &alice, Request::BlockShowFromNextUp { show: show() }).await;

    assert_eq!(next_up(&bobs_tv, &bob).await, ids(&[212]));
    assert_eq!(blocked(&bobs_tv, &bob).await, []);
    tv.close().await;
    bobs_tv.close().await;
    server.stop().await;
}

/// A connection whose `Hello` did not name the feature is answered
/// `Unsupported`, and nothing changes.
#[tokio::test]
async fn without_the_feature_each_request_is_unsupported() {
    let (server, _pms) = server("next-up-off").await;
    let (tv, alice) = on_a_device(&server, "alice", Features::empty()).await;
    finish(&server, &tv, &alice, 211).await;
    for request in [
        Request::HideShowFromNextUp { show: show() },
        Request::UnhideShowFromNextUp { show: show() },
        Request::BlockShowFromNextUp { show: show() },
        Request::UnblockShowFromNextUp { show: show() },
        Request::ShowsBlockedFromNextUp,
    ] {
        let response = tv.call(Some(&alice), request.clone()).await;
        assert!(
            matches!(response, Response::Err(Error::Unsupported { .. })),
            "{request:?}: {response:?}"
        );
    }
    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));
    tv.close().await;
    server.stop().await;
}

/// The server names the feature to an app that asks for it.
#[tokio::test]
async fn the_server_names_the_feature() {
    let (server, _pms) = server("next-up-named").await;
    let tv = server.client().await;
    let info = tv
        .hello_with_features(
            spoolframe_types::Platform::Linux,
            Features::only(Feature::NextUpRemove),
        )
        .await;
    assert!(info.features.contains(Feature::NextUpRemove));
    tv.close().await;
    server.stop().await;
}

/// An id that is not a show's is refused, as `ShowNext` refuses one.
#[tokio::test]
async fn an_episode_s_id_is_refused() {
    let (server, _pms) = server("next-up-not-a-show").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    for request in [
        Request::HideShowFromNextUp { show: episode(211) },
        Request::BlockShowFromNextUp { show: episode(211) },
    ] {
        let response = tv.call(Some(&alice), request.clone()).await;
        assert!(
            matches!(response, Response::Err(Error::InvalidInput { .. })),
            "{request:?}: {response:?}"
        );
    }
    tv.close().await;
    server.stop().await;
}

/// The card-by-card remove of before still works beside the feature: the
/// Next up episode removed stays out, and its undo puts it back.
#[tokio::test]
async fn hide_from_continue_watching_still_removes_a_next_up_episode() {
    let (server, _pms) = server("next-up-old-hide").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;

    done(
        &tv,
        &alice,
        Request::HideFromContinueWatching { id: episode(212) },
    )
    .await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[]));
    done(
        &tv,
        &alice,
        Request::UnhideFromContinueWatching { id: episode(212) },
    )
    .await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));
    tv.close().await;
    server.stop().await;
}

/// The PMS's one library.
const SHOWS: &str = "plex:1";

/// A server over the show's PMS with alice and bob, and its web UI's API
/// with the server's own watch state and catalog, as the server runs it.
async fn server_and_web(test: &str) -> (TestServer, MockServer, std::net::SocketAddr) {
    use spoolframe_plex::PlexCatalog;
    use spoolframe_server::admin::{self, Admin, Origins, TrustedProxies};
    use spoolframe_server::catalog::{Composite, LiveCatalog, PlexSource, Served};
    use std::sync::Arc;

    let pms = crate::watch::pms_with_a_show().await;
    // The PMS's section 1 as a library of its own (`plex:1`), so it can
    // be shared with fewer people (P9-12).
    let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
    let source = PlexSource {
        id: spoolframe_server::config::FIRST_PLEX_SERVER.into(),
        name: "Tower".into(),
        named: true,
        catalog: Arc::new(plex.serving(Some(["1".to_owned()].into()))),
    };
    let served = Served {
        library: spoolframe_types::Library {
            id: SHOWS.parse().unwrap(),
            title: "Shows".into(),
            kind: spoolframe_types::LibraryKind::Shows,
            server: None,
            sources: Vec::new(),
        },
        server: spoolframe_server::config::FIRST_PLEX_SERVER.into(),
        section: "1".into(),
        sync: spoolframe_admin_api::SyncDirection::Off,
    };
    let live = Arc::new(LiveCatalog::new(Some(Arc::new(Composite::new(
        vec![source],
        Some(vec![served]),
    )))));
    let options = crate::support::ServerOptions {
        catalog: Some(live.clone()),
        ..crate::support::ServerOptions::default()
    };
    let server = TestServer::start_with(crate::support::fresh_dir(test).await, options).await;
    server.add_user("alice", "correct horse", None).await;
    server.add_user("bob", "battery staple", None).await;
    let origins = Origins::Exactly("https://media.example.org".to_owned());
    let (web, handle) = admin::serve(
        "127.0.0.1:0".parse().unwrap(),
        Admin {
            passkeys: Arc::new(spoolframe_server::passkeys::Passkeys::new(
                &origins,
                &server.server_id,
            )),
            watch: Some(server.watch.clone()),
            sharing: Some(server.sharing.clone()),
            plex: live,
            ..crate::admin::admin(server.auth.clone(), None)
        },
        origins,
        TrustedProxies::default(),
    )
    .await
    .unwrap();
    std::mem::forget(handle);
    (server, pms, web)
}

async fn on_the_web(web: std::net::SocketAddr, user: &str, password: &str) -> WsClient {
    let login = crate::admin::anonymous(web)
        .await
        .login(crate::admin::creds(user, password))
        .await
        .unwrap();
    crate::admin::with_token(web, &login.token).await
}

/// The web UI lists the person's own blocked shows, by title, and
/// unblocking one there puts its next episode back in Next up on their
/// devices at once; another person's list and blocks are not theirs to
/// see or lift.
#[tokio::test]
async fn the_web_lists_and_unblocks_the_person_s_own_blocks() {
    let (server, _pms, web) = server_and_web("next-up-web").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    let (bobs_tv, bob) = with_the_feature(&server, "bob").await;
    finish(&server, &tv, &alice, 211).await;
    done(&tv, &alice, Request::BlockShowFromNextUp { show: show() }).await;
    done(
        &bobs_tv,
        &bob,
        Request::BlockShowFromNextUp { show: show() },
    )
    .await;
    assert_eq!(next_up(&tv, &alice).await, ids(&[]));
    let alices_web = on_the_web(web, "alice", "correct horse").await;
    let bobs_web = on_the_web(web, "bob", "battery staple").await;

    let listed = alices_web.next_up_blocks().await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, show().to_string());
    assert_eq!(listed[0].title.as_deref(), Some("The Show"));

    alices_web
        .unblock_next_up(show().to_string())
        .await
        .unwrap();

    assert_eq!(alices_web.next_up_blocks().await.unwrap(), []);
    assert_eq!(next_up(&tv, &alice).await, ids(&[212]));
    assert_eq!(bobs_web.next_up_blocks().await.unwrap().len(), 1);
    assert_eq!(blocked(&bobs_tv, &bob).await.len(), 1);
    let refused = alices_web.unblock_next_up(episode(211).to_string()).await;
    assert_eq!(
        crate::admin::code(refused.unwrap_err()),
        spoolframe_admin_api::error_code::INVALID_INPUT
    );
    tv.close().await;
    bobs_tv.close().await;
    server.stop().await;
}

/// A block on a show in a library no longer shared with the person is
/// still listed, so it can be lifted, but by its id alone: its title is
/// the library's, which they no longer see.
#[tokio::test]
async fn a_block_in_a_library_no_longer_shared_is_listed_without_its_title() {
    let (server, _pms, web) = server_and_web("next-up-web-unshared").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    done(&tv, &alice, Request::BlockShowFromNextUp { show: show() }).await;
    let bob = server.store.user_by_name("bob").await.unwrap().unwrap();
    let only_bob = [Principal::LocalUser(bob.id).to_string()].into();
    server
        .sharing
        .set(&SHOWS.parse().unwrap(), false, &only_bob, "root")
        .await
        .unwrap();
    let alices_web = on_the_web(web, "alice", "correct horse").await;

    let listed = alices_web.next_up_blocks().await.unwrap();

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, show().to_string());
    assert_eq!(listed[0].title, None);
    let on_the_tv = blocked(&tv, &alice).await;
    assert_eq!(on_the_tv.len(), 1);
    assert_eq!(on_the_tv[0].show, None);
    tv.close().await;
    server.stop().await;
}

/// A track override on a show in a library no longer shared with the
/// person is listed on the web, so it can be reset, but by its id alone,
/// as a block is: its title is the library's, which they no longer see.
#[tokio::test]
async fn an_override_in_a_library_no_longer_shared_is_listed_without_its_title() {
    let (server, _pms, web) = server_and_web("overrides-web-unshared").await;
    let alice = server.store.user_by_name("alice").await.unwrap().unwrap();
    let override_ = spoolframe_policy::tracks::TrackOverride {
        audio: None,
        subtitle: Some(spoolframe_policy::tracks::SubtitleChoice::Off),
    };
    server
        .store
        .set_track_override(
            Principal::LocalUser(alice.id),
            &show().to_string(),
            &override_,
        )
        .await
        .unwrap();
    let alices_web = on_the_web(web, "alice", "correct horse").await;
    let shared = alices_web.track_overrides().await.unwrap();
    assert_eq!(shared[0].title.as_deref(), Some("The Show"), "{shared:?}");
    let bob = server.store.user_by_name("bob").await.unwrap().unwrap();
    let only_bob = [Principal::LocalUser(bob.id).to_string()].into();
    server
        .sharing
        .set(&SHOWS.parse().unwrap(), false, &only_bob, "root")
        .await
        .unwrap();

    let listed = alices_web.track_overrides().await.unwrap();

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, show().to_string());
    assert_eq!(listed[0].title, None);
    server.stop().await;
}

/// `request` by `session` on `tv`, with `operation` (none: as an SDK
/// from before these went with one).
async fn with_operation(
    tv: &TestClient,
    session: &SessionId,
    request: Request,
    operation: Option<spoolframe_protocol::rpc::Operation>,
) -> Response {
    tv.wire(&spoolframe_protocol::rpc::RpcRequest {
        envelope: spoolframe_protocol::RequestEnvelope {
            session: Some(session.clone()),
            request,
        },
        operation,
        expected_revision: None,
        trace: None,
    })
    .await
    .reply
    .response
}

/// A block whose answer was lost, sent again after another device
/// unblocked the show, is answered as the first was: it does not block
/// the show again over the later choice.
#[tokio::test]
async fn a_block_sent_again_does_not_undo_a_later_unblock() {
    let (server, _pms) = server("next-up-block-retry").await;
    let (phone, alice) = with_the_feature(&server, "alice").await;
    let (tv, alice_tv) = with_the_feature(&server, "alice").await;
    finish(&server, &phone, &alice, 211).await;
    let block = Request::BlockShowFromNextUp { show: show() };
    let operation = phone.operation();
    let first = with_operation(&phone, &alice, block.clone(), Some(operation.clone())).await;
    assert_eq!(first, Response::Ok(Reply::Done));
    done(
        &tv,
        &alice_tv,
        Request::UnblockShowFromNextUp { show: show() },
    )
    .await;

    let again = with_operation(&phone, &alice, block, Some(operation)).await;

    assert_eq!(again, Response::Ok(Reply::Done));
    assert_eq!(blocked(&phone, &alice).await, Vec::new());
    phone.close().await;
    tv.close().await;
    server.stop().await;
}

/// A block, an unblock and an unhide sent with no operation id, as SDKs
/// sent them before, are still done.
#[tokio::test]
async fn a_choice_without_an_operation_id_is_still_done() {
    let (server, _pms) = server("next-up-no-operation").await;
    let (tv, alice) = with_the_feature(&server, "alice").await;
    finish(&server, &tv, &alice, 211).await;
    for request in [
        Request::BlockShowFromNextUp { show: show() },
        Request::UnblockShowFromNextUp { show: show() },
        Request::UnhideShowFromNextUp { show: show() },
    ] {
        let answer = with_operation(&tv, &alice, request.clone(), None).await;
        assert_eq!(answer, Response::Ok(Reply::Done), "{request:?}");
    }
    tv.close().await;
    server.stop().await;
}

/// `username` on a device that named `spoolframe:save-position`.
async fn saving_positions(server: &TestServer, username: &str) -> (TestClient, SessionId) {
    on_a_device(server, username, Features::only(Feature::SavePosition)).await
}

fn save(key: u32, secs: u64) -> Request {
    Request::SavePosition {
        id: episode(key),
        position_ms: secs * 1000,
        ago_ms: None,
    }
}

/// Continue watching's episodes, by id.
async fn continue_watching(tv: &TestClient, session: &SessionId) -> Vec<String> {
    home(tv, session)
        .await
        .continue_watching
        .iter()
        .map(|item| item.id().to_string())
        .collect()
}

/// A position saved with no playback is the person's, as a playback's
/// stop there would leave it: the episode is in their Continue watching
/// at it, and not in another person's.
#[tokio::test]
async fn a_saved_position_lands_in_continue_watching() {
    let (server, _pms) = server("save-position").await;
    let (tv, alice) = saving_positions(&server, "alice").await;
    let (bobs_tv, bob) = saving_positions(&server, "bob").await;
    done(&tv, &alice, save(211, 600)).await;
    assert_eq!(continue_watching(&tv, &alice).await, ids(&[211]));
    assert_eq!(continue_watching(&bobs_tv, &bob).await, ids(&[]));
    tv.close().await;
    bobs_tv.close().await;
    server.stop().await;
}

/// FD-107: a position saved late, with how long ago the person was there,
/// is not written over one saved since; with no newer state, it is.
#[tokio::test]
async fn a_saved_position_older_than_the_state_there_is_is_done_and_not_written() {
    let (server, _pms) = server("save-position-late").await;
    let (tv, alice) = saving_positions(&server, "alice").await;
    let at = |home: spoolframe_protocol::HomeScreen| {
        home.continue_watching.iter().find_map(|item| match item {
            spoolframe_types::Item::Episode(e) => e.playback.position,
            _ => None,
        })
    };
    let late = |secs: u64, ago_ms: u64| Request::SavePosition {
        id: episode(211),
        position_ms: secs * 1000,
        ago_ms: Some(ago_ms),
    };
    // As of an hour ago, with nothing saved yet: written.
    done(&tv, &alice, late(100, 3_600_000)).await;
    assert_eq!(at(home(&tv, &alice).await), Some(Duration::from_secs(100)));
    done(&tv, &alice, save(211, 600)).await;
    // As of a minute ago, with the one just saved: kept.
    done(&tv, &alice, late(200, 60_000)).await;
    assert_eq!(at(home(&tv, &alice).await), Some(Duration::from_secs(600)));
    tv.close().await;
    server.stop().await;
}

/// A connection whose `Hello` did not name `spoolframe:save-position` is
/// answered `Unsupported`, and nothing is saved.
#[tokio::test]
async fn a_saved_position_without_the_feature_is_unsupported_and_continue_watching_unchanged() {
    let (server, _pms) = server("save-position-off").await;
    let (tv, alice) = on_a_device(&server, "alice", Features::empty()).await;
    let response = tv.call(Some(&alice), save(211, 600)).await;
    assert!(
        matches!(response, Response::Err(Error::Unsupported { .. })),
        "{response:?}"
    );
    assert_eq!(continue_watching(&tv, &alice).await, ids(&[]));
    tv.close().await;
    server.stop().await;
}

/// A position for an item in a library no longer shared with the person
/// is refused as not there, and nothing is saved: shared again, their
/// Continue watching is as it was.
#[tokio::test]
async fn a_saved_position_in_a_library_no_longer_shared_is_refused_and_continue_watching_unchanged()
{
    let (server, _pms, _web) = server_and_web("save-position-unshared").await;
    let (tv, alice) = saving_positions(&server, "alice").await;
    let bob = server.store.user_by_name("bob").await.unwrap().unwrap();
    let only_bob = [Principal::LocalUser(bob.id).to_string()].into();
    server
        .sharing
        .set(&SHOWS.parse().unwrap(), false, &only_bob, "root")
        .await
        .unwrap();
    let response = tv.call(Some(&alice), save(211, 600)).await;
    assert!(
        matches!(response, Response::Err(Error::NotFound { .. })),
        "{response:?}"
    );
    server
        .sharing
        .set(&SHOWS.parse().unwrap(), true, &Default::default(), "root")
        .await
        .unwrap();
    assert_eq!(continue_watching(&tv, &alice).await, ids(&[]));
    tv.close().await;
    server.stop().await;
}
