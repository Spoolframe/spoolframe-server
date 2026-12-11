//! Taking a show off Next up (feature `spoolframe:next-up-remove`), over
//! the PMS of `watch::pms_with_a_show`: show 100, specials 201, season 1
//! (211, 212) and season 2 (221, 222).

use std::time::Duration;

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
