//! FD-107: a paired server's film played from that server keeps where it
//! stopped. Its stop reaches only the paired server, which keeps nothing
//! for a caller from elsewhere, while the user's own server writes a
//! report at most every 10 s and keeps a later one unwritten until a stop
//! it never sees: the SDK saves where the player was there with no
//! playback. The pause its server ended is tested inside the crate
//! (`src/managed/routed_tests.rs`), which can run its keep-alive at once.

use std::time::Duration;

use spoolframe_client_sdk::{
    Client, ManagedPlayback, PlaybackOptions, PlayerState, RemoteMode, Session, Timeouts,
};
use spoolframe_protocol::{Features, Request};

use crate::paired_dial::{film, hints, signed_in, signed_in_with, within};
use crate::stub::Stub;

/// Where the playback is reported first, and where it stops 3 s later.
const FIRST: Duration = Duration::from_millis(181_200);
const LAST: Duration = Duration::from_millis(184_200);

/// `at` as the wire says it.
fn ms(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap()
}

/// Each position saved with no playback at `home`, in ms.
fn saved(home: &Stub) -> Vec<u64> {
    home.invocations("save_position")
        .into_iter()
        .filter_map(|wire| match wire.envelope.request {
            Request::SavePosition { position_ms, .. } => Some(position_ms),
            _ => None,
        })
        .collect()
}

/// Each position reported to `home` as a paired server's item's
/// progress, in ms, with its place in the order requests arrived in.
fn reported(home: &Stub) -> Vec<(u64, u64)> {
    home.stamped("update_watch_progress")
        .into_iter()
        .filter_map(|(at, wire)| match wire.envelope.request {
            Request::UpdateWatchProgress { position_ms, .. } => Some((at, position_ms)),
            _ => None,
        })
        .collect()
}

/// Wait, on the real clock, until `done` says so.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

/// A home stub with `features`, paired with a stub that answers.
struct Paired {
    home: Stub,
    paired: Stub,
    client: Client,
    alice: Session,
}

impl Paired {
    async fn start(features: Features, timeouts: Timeouts) -> Self {
        let home = Stub::start().await;
        home.have_features(features);
        let paired = Stub::start().await;
        // A keep-alive reads one byte.
        paired.body(1, &[0]);
        home.pair_with(hints(&paired.id(), &paired.server_id(), &paired.addrs()));
        let (client, alice) = signed_in_with(&home, timeouts).await;
        Self {
            home,
            paired,
            client,
            alice,
        }
    }

    /// Alice plays the paired server's film, directly from it.
    async fn play(&self) -> ManagedPlayback {
        let playback = self
            .alice
            .open_any_playback(
                &film(&self.paired.server_id()),
                None,
                PlaybackOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Direct));
        playback
    }

    async fn stop(self) {
        self.client.close().await;
        self.paired.stop().await;
        self.home.stop().await;
    }
}

/// Alice playing directly, reported at [`FIRST`].
async fn playing_directly(features: Features, timeouts: Timeouts) -> (Paired, ManagedPlayback) {
    let paired = Paired::start(features, timeouts).await;
    let playback = paired.play().await;
    playback.report_position(FIRST).unwrap();
    playback.flush().await.unwrap();
    (paired, playback)
}

/// Played directly, the stop goes to the paired server, and the last
/// position is saved at home: sf-ios stopped at 184.2 s and read back
/// 175.0 s, the last report written before the throttle held one.
#[tokio::test]
async fn a_direct_play_saves_its_last_position_home_at_stop() {
    within(async {
        let (p, playback) = playing_directly(Features::all(), Timeouts::default()).await;
        playback.report_position(LAST).unwrap();
        playback.close().await.unwrap();
        assert_eq!(
            p.paired.count("stop_playback"),
            1,
            "stopped where it played"
        );
        assert_eq!(p.home.count("stop_playback"), 0);
        assert_eq!(saved(&p.home), vec![ms(LAST)], "saved at home");
        p.stop().await;
    })
    .await;
}

/// The save says how long ago the player was there (`ago_ms`), counted
/// from when it said so, not from the close: the user's own server
/// refuses one older than the item's state, so an end sent late never
/// lands over what was watched since.
#[tokio::test]
async fn a_direct_play_s_save_says_how_long_ago_the_player_was_there() {
    within(async {
        let (p, playback) = playing_directly(Features::all(), Timeouts::default()).await;
        playback.report_position(LAST).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        playback.close().await.unwrap();
        let ages: Vec<_> = p
            .home
            .invocations("save_position")
            .into_iter()
            .filter_map(|wire| match wire.envelope.request {
                Request::SavePosition {
                    position_ms,
                    ago_ms,
                    ..
                } => Some((position_ms, ago_ms.unwrap_or(0) >= 400)),
                _ => None,
            })
            .collect();
        assert_eq!(ages, [(ms(LAST), true)]);
        p.stop().await;
    })
    .await;
}

/// The player's own position is saved, not the last report the cadence
/// sent: a player that says where it is (`set_state`, as the FFI's
/// players do) moves on between reports, 10 s apart.
#[tokio::test]
async fn a_direct_play_saves_where_the_player_was_not_its_last_report() {
    within(async {
        let p = Paired::start(Features::all(), Timeouts::default()).await;
        let playback = p.play().await;
        playback
            .set_state(PlayerState::Playing { pos: FIRST })
            .unwrap();
        playback.flush().await.unwrap();
        // Within the cadence: no report of it goes.
        playback
            .set_state(PlayerState::Playing { pos: LAST })
            .unwrap();
        playback.close().await.unwrap();
        assert_eq!(saved(&p.home), vec![ms(LAST)]);
        p.stop().await;
    })
    .await;
}

/// Played through the user's own server (the paired server has no
/// address to dial), its stop there writes the position held already:
/// nothing else is saved.
#[tokio::test]
async fn a_proxied_play_saves_nothing_besides_its_stop() {
    within(async {
        let home = Stub::start().await;
        home.have_features(Features::all());
        let key = iroh::SecretKey::generate();
        let server_id = crate::stub::server_id_for(key.public());
        home.pair_with(hints(&key.public().to_string(), &server_id, &[]));
        let (client, alice) = signed_in(&home).await;
        let playback = alice
            .open_any_playback(&film(&server_id), None, PlaybackOptions::default())
            .await
            .unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Proxied));
        playback.report_position(FIRST).unwrap();
        playback.flush().await.unwrap();
        playback.report_position(LAST).unwrap();
        playback.close().await.unwrap();
        client.close().await;
        assert_eq!(home.count("stop_playback"), 1, "stopped at home");
        assert_eq!(saved(&home), Vec::<u64>::new());
        home.stop().await;
    })
    .await;
}

/// A save the home server refuses does not fail the close: the stop went
/// through, and the save is only the user's own server's copy.
#[tokio::test]
async fn a_refused_save_does_not_fail_the_close() {
    within(async {
        let (p, playback) = playing_directly(Features::all(), Timeouts::default()).await;
        p.home.refuse("save_position");
        playback.report_position(LAST).unwrap();
        playback.close().await.unwrap();
        assert_eq!(p.home.count("save_position"), 1, "the save was tried");
        assert_eq!(p.paired.count("stop_playback"), 1);
        p.stop().await;
    })
    .await;
}

/// On a home that saves by item, a `finish`'s last place goes as the
/// save alone, with its age: no report of it goes by item first, which
/// that server would write whatever was watched since. A home that does
/// not answer reports does not hold the finish up.
#[tokio::test]
async fn a_finish_sends_its_last_place_home_as_the_save_alone() {
    within(async {
        let timeouts = Timeouts {
            request: Duration::from_secs(1),
            ..Timeouts::default()
        };
        let (p, playback) = playing_directly(Features::all(), timeouts).await;
        p.home.stall("update_watch_progress");
        playback.finish(LAST).await.unwrap();
        assert!(playback.is_closed());
        assert_eq!(saved(&p.home), vec![ms(LAST)]);
        let positions: Vec<u64> = reported(&p.home).into_iter().map(|(_, at)| at).collect();
        assert_eq!(positions, vec![ms(FIRST)], "no report of the last place");
        p.home.release("update_watch_progress");
        p.stop().await;
    })
    .await;
}

/// A save the home server refuses fails no `finish` and leaves none open:
/// the stop went through, and the playback is closed.
#[tokio::test]
async fn a_refused_save_leaves_no_finish_open() {
    within(async {
        let (p, playback) = playing_directly(Features::all(), Timeouts::default()).await;
        p.home.refuse("save_position");
        assert_eq!(playback.finish(LAST).await, Ok(()));
        assert!(playback.is_closed());
        assert_eq!(p.home.count("save_position"), 1, "the save was tried");
        assert_eq!(p.paired.count("stop_playback"), 1);
        p.stop().await;
    })
    .await;
}

/// A home server without `spoolframe:save-position` is sent where the
/// player was at the end as a report, when the last report the cadence
/// sent was older: a player that says where it is (`set_state`) moves
/// on between reports 10 s apart.
#[tokio::test]
async fn a_home_without_save_position_is_reported_where_the_player_was_at_the_end() {
    within(async {
        let p = Paired::start(Features::empty(), Timeouts::default()).await;
        let playback = p.play().await;
        playback
            .set_state(PlayerState::Playing { pos: FIRST })
            .unwrap();
        playback.flush().await.unwrap();
        playback
            .set_state(PlayerState::Playing { pos: LAST })
            .unwrap();
        playback.close().await.unwrap();
        let positions: Vec<u64> = reported(&p.home).into_iter().map(|(_, at)| at).collect();
        assert_eq!(positions.last(), Some(&ms(LAST)), "{positions:?}");
        assert_eq!(p.home.count("save_position"), 0);
        p.stop().await;
    })
    .await;
}

/// The last report took the end's position already: a home without
/// `spoolframe:save-position` is not sent it twice.
#[tokio::test]
async fn a_home_without_save_position_is_not_reported_the_end_s_position_twice() {
    within(async {
        let (p, playback) = playing_directly(Features::empty(), Timeouts::default()).await;
        playback.report_position(LAST).unwrap();
        playback.close().await.unwrap();
        let positions: Vec<u64> = reported(&p.home).into_iter().map(|(_, at)| at).collect();
        assert_eq!(positions, vec![ms(FIRST), ms(LAST)]);
        p.stop().await;
    })
    .await;
}

/// The save's age is read as it goes out, once home's connection is
/// there: the wait for a home that was away when the playback ended is
/// time the place got older in, and what was watched meanwhile on another
/// device must stay newer than it.
#[tokio::test]
async fn a_save_that_waited_for_home_s_connection_is_as_old_as_the_wait() {
    within(async {
        let timeouts = Timeouts {
            request: Duration::from_secs(1),
            ..Timeouts::default()
        };
        let (p, playback) = playing_directly(Features::all(), timeouts).await;
        playback.report_position(LAST).unwrap();
        // Home restarts, and takes a while to greet anyone.
        p.home.freeze();
        p.home.close_open_connections();
        let closing = {
            let playback = playback.clone();
            tokio::spawn(async move { playback.close().await })
        };
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(saved(&p.home).is_empty(), "the save waits for home");
        p.home.thaw();
        closing.await.unwrap().unwrap();
        until("the save went", || !saved(&p.home).is_empty()).await;
        let ago = p
            .home
            .invocations("save_position")
            .into_iter()
            .find_map(|wire| match wire.envelope.request {
                Request::SavePosition { ago_ms, .. } => ago_ms,
                _ => None,
            });
        assert!(ago.is_some_and(|ago| ago >= 1200), "{ago:?}");
        p.stop().await;
    })
    .await;
}

/// Codex P2-2 (0.22 final): a save whose first send died with its
/// connection is sent again as old as it is then, not with the first
/// send's age: the new connection took at least the request's timeout to
/// come, and a save from another device meanwhile must stay newer. The
/// changed request goes under a new operation, as the server refuses an
/// id it saw with another body.
#[tokio::test]
async fn a_save_sent_again_on_a_new_connection_is_as_old_as_it_is_then() {
    within(async {
        let timeouts = Timeouts {
            request: Duration::from_secs(1),
            ..Timeouts::default()
        };
        let (p, playback) = playing_directly(Features::all(), timeouts).await;
        playback.report_position(LAST).unwrap();
        // Home's connection stops answering: the save sent on it is
        // never answered, and is sent again on a new one.
        p.home.kill_open_connections();
        playback.close().await.unwrap();
        let sent: Vec<(Option<u64>, Option<String>)> = p
            .home
            .invocations("save_position")
            .into_iter()
            .filter_map(|wire| match wire.envelope.request {
                Request::SavePosition { ago_ms, .. } => {
                    Some((ago_ms, wire.operation.map(|o| o.id.to_string())))
                }
                _ => None,
            })
            .collect();
        let [(first_ago, first_id), (again_ago, again_id)] = sent.as_slice() else {
            panic!("sent once on each connection: {sent:?}");
        };
        let first_ago = first_ago.unwrap_or(0);
        assert!(
            again_ago.is_some_and(|again| again >= first_ago + 1000),
            "{sent:?}"
        );
        assert_ne!(first_id, again_id);
        p.stop().await;
    })
    .await;
}

/// A stop the link could not carry is sent again later, to the server
/// its handle plays on: the handle keeps its route until then. Played
/// through home first, then from the paired server (home's playback had
/// ended), its stop there times out; sent again, it goes to the paired
/// server, not to home, where the route before it led.
#[tokio::test]
async fn a_stop_sent_again_goes_to_its_own_handle_s_server() {
    within(async {
        let home = Stub::start().await;
        home.have_features(Features::all());
        let paired = Stub::start().await;
        paired.body(1, &[0]);
        let film = film(&paired.server_id());
        home.pair_with(hints(&paired.id(), &paired.server_id(), &[]));
        let timeouts = Timeouts {
            request: Duration::from_secs(1),
            ..Timeouts::default()
        };
        let (client, alice) = signed_in_with(&home, timeouts).await;
        let playback = alice
            .open_any_playback(&film, None, PlaybackOptions::default())
            .await
            .unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Proxied));

        // Reachable now, and home's playback gone: a read starts it again,
        // from the paired server.
        home.pair_with(hints(&paired.id(), &paired.server_id(), &paired.addrs()));
        home.end_playbacks();
        playback.read(0, 1).await.unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Direct));
        let at_home = home.count("stop_playback");

        paired.stall("stop_playback");
        assert!(playback.close().await.is_err(), "the stop timed out");
        paired.release("stop_playback");
        until("the stop is sent again where it plays", || {
            paired.count("stop_playback") >= 2
        })
        .await;
        assert_eq!(home.count("stop_playback"), at_home, "never to home");
        client.close().await;
        paired.stop().await;
        home.stop().await;
    })
    .await;
}

/// A resume that would play another file is refused, and the playback
/// ends there: its route is not the one the refused start took. Played
/// through the user's own server at first (the paired server had no
/// address), it is ended there, and saves nothing by item, though the
/// refused start had played from the paired server directly.
#[tokio::test]
async fn a_refused_resume_s_route_does_not_end_the_playback() {
    within(async {
        let home = Stub::start().await;
        home.have_features(Features::all());
        let paired = Stub::start().await;
        let film = film(&paired.server_id());
        home.pair_with(hints(&paired.id(), &paired.server_id(), &[]));
        let (client, alice) = signed_in(&home).await;
        let playback = alice
            .open_any_playback(&film, None, PlaybackOptions::default())
            .await
            .unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Proxied));
        playback.report_position(LAST).unwrap();
        playback.flush().await.unwrap();

        // Reachable now, at an address home tells, with another file.
        home.pair_with(hints(&paired.id(), &paired.server_id(), &paired.addrs()));
        paired.playback_size(2000);
        home.end_playbacks();
        assert_eq!(
            playback.read(0, 1).await,
            Err(spoolframe_client_sdk::SdkError::PlaybackChanged)
        );
        assert_eq!(
            paired.playbacks_started(),
            1,
            "the refused start went direct"
        );

        playback.close().await.unwrap();
        assert_eq!(home.count("stop_playback"), 1, "ended where it played");
        assert_eq!(saved(&home), Vec::<u64>::new());
        client.close().await;
        paired.stop().await;
        home.stop().await;
    })
    .await;
}
