//! FD-107, a paired server's film played directly that its server ended
//! under a pause: found so by the playback's keep-alive, a minute after
//! the last use, which these tests run at once
//! ([`ManagedPlayback::keep_alive_now`], this crate's tests only) rather
//! than wait a minute of real time on real links a paused clock would
//! break. The rest of FD-107 is tested from outside
//! (`tests/it/paired_stop.rs`), against the same stub servers.

use std::sync::Arc;
use std::time::Duration;

use spoolframe_protocol::federation::RemoteHints;
use spoolframe_protocol::{Features, Request};

use crate::types::{ClientCapabilities, MediaId, Platform};
use crate::{
    Client, ClientOptions, Device, Experimental, ManagedPlayback, MemoryStorage, PlaybackOptions,
    PlayerState, RemoteMode, Session, Timeouts,
};

// The integration tests' stand-in servers, the same file: only what these
// tests ask of them is used here.
#[allow(dead_code)]
#[path = "../../tests/it/stub.rs"]
mod stub;

use stub::Stub;

/// Where the playback is reported first, and where it is paused.
const FIRST: Duration = Duration::from_millis(181_200);
const LAST: Duration = Duration::from_millis(184_200);

/// `at` as the wire says it.
fn ms(at: Duration) -> u64 {
    u64::try_from(at.as_millis()).unwrap()
}

/// `test`, failing instead of hanging.
async fn within<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), test)
        .await
        .expect("the test hung")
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

/// Each position saved at `p`'s home after the paired server's first read
/// of an ended playback: the keep-alive's, which found it ended.
fn saved_once_ended(p: &Paired) -> Vec<u64> {
    let Some(&ended) = p.paired.expired_reads().first() else {
        return Vec::new();
    };
    p.home
        .stamped("save_position")
        .into_iter()
        .filter(|(at, _)| *at > ended)
        .filter_map(|(_, wire)| match wire.envelope.request {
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

/// A home stub with `features`, paired with a stub that answers, and
/// Alice signed in at home on a device naming federation.
struct Paired {
    home: Stub,
    paired: Stub,
    client: Client,
    alice: Session,
}

impl Paired {
    async fn start(features: Features) -> Self {
        Self::start_with(features, Timeouts::default()).await
    }

    /// [`Paired::start`], whose requests wait as `timeouts` say.
    async fn start_with(features: Features, timeouts: Timeouts) -> Self {
        let home = Stub::start().await;
        home.have_features(features);
        let paired = Stub::start().await;
        // A keep-alive reads one byte.
        paired.body(1, &[0]);
        home.pair_with(RemoteHints {
            server_id: paired.server_id().parse().unwrap(),
            endpoint_id: paired.id().parse().unwrap(),
            addrs: paired.addrs().iter().map(ToString::to_string).collect(),
            relays: Vec::new(),
            online: true,
        });
        let options = ClientOptions {
            timeouts,
            experimental: Experimental {
                federation: true,
                ..Experimental::default()
            },
            lan_discovery: false,
            ..ClientOptions::default()
        };
        let device = Device {
            name: "tv".into(),
            client_name: "sdk-routed-test".into(),
            client_version: "0".into(),
            platform: Platform::AndroidTv,
            capabilities: ClientCapabilities::default(),
        };
        let client = Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
            .await
            .unwrap();
        client
            .add_address(
                &crate::client::parse_server_key(&home.id()).unwrap(),
                home.addrs(),
            )
            .unwrap();
        client
            .connect(&crate::client::parse_server_key(&home.id()).unwrap())
            .await
            .unwrap();
        client
            .pin(&crate::client::parse_server_key(&home.id()).unwrap(), true)
            .await
            .unwrap();
        let alice = client
            .sign_in(
                &crate::client::parse_server_key(&home.id()).unwrap(),
                "alice",
                "pw",
                false,
            )
            .await
            .unwrap();
        Self {
            home,
            paired,
            client,
            alice,
        }
    }

    /// Alice plays the paired server's film directly, reported at
    /// [`FIRST`], then paused at [`LAST`]. A home that saves by item
    /// refuses the pause's save (FD-110 saves a pause so), so the place is
    /// still to send; the
    /// paired server then ends the playback (it idled out), and the
    /// keep-alive finds so, and saves it.
    async fn paused_and_ended(&self) -> ManagedPlayback {
        self.paused_then(|_| {}).await
    }

    /// [`Paired::paused_and_ended`], `meanwhile` done to the paused
    /// playback before its server ends it.
    async fn paused_then(&self, meanwhile: impl FnOnce(&ManagedPlayback)) -> ManagedPlayback {
        let film = MediaId::federated(
            &self.paired.server_id().parse().unwrap(),
            &"plex:movie:1".parse().unwrap(),
        );
        let playback = self
            .alice
            .open_any_playback(&film, None, PlaybackOptions::default())
            .await
            .unwrap();
        assert_eq!(playback.route(), Some(RemoteMode::Direct));
        playback.report_position(FIRST).unwrap();
        playback.flush().await.unwrap();
        let saves = self.alice.feature::<crate::gate::SavePosition>().is_ok();
        if saves {
            self.home.refuse("save_position");
        }
        playback
            .set_state(PlayerState::Paused { pos: LAST })
            .unwrap();
        if saves {
            assert!(playback.flush().await.is_err(), "the pause's save refused");
            // The reporter's turn, woken by the pause, comes a cadence
            // (10 s) after that try: well after the keep-alive below.
            self.home.accept("save_position");
        } else {
            playback.flush().await.unwrap();
        }
        meanwhile(&playback);
        self.paired.end_playbacks();
        playback.keep_alive_now().await;
        playback
    }

    async fn stop(self) {
        self.client.close().await;
        self.paired.stop().await;
        self.home.stop().await;
    }
}

/// FD-113: a paired server's film, opened as the apps open every item
/// (`open_any_playback`), holds the read back of done downloads off the
/// disk until it is closed.
#[tokio::test]
async fn a_paired_playback_holds_the_read_back_of_downloads_until_closed() {
    within(async {
        let p = Paired::start(Features::all()).await;
        let film = MediaId::federated(
            &p.paired.server_id().parse().unwrap(),
            &"plex:movie:1".parse().unwrap(),
        );
        let downloads = p.client.inner.downloads.clone();
        let before = downloads.is_quiet();
        let playback = p
            .alice
            .open_any_playback(&film, None, PlaybackOptions::default())
            .await
            .unwrap();
        let while_open = downloads.is_quiet();
        playback.close().await.unwrap();
        assert_eq!(
            (before, while_open, downloads.is_quiet()),
            (true, false, true)
        );
        p.stop().await;
    })
    .await;
}

/// The SDK saves the paused position at home with no playback,
/// unthrottled, as a stop would. Its end then (`flush_and_close`, as
/// `PlayerSession::end`, the next item and `finish` end it) saves it
/// again neither as a report's nor as its own.
#[tokio::test]
async fn a_direct_play_the_server_ended_under_a_pause_saves_its_position_home_once() {
    within(async {
        let p = Paired::start(Features::all()).await;
        let playback = p.paused_and_ended().await;
        until("the paused position is saved at home", || {
            !saved_once_ended(&p).is_empty()
        })
        .await;
        playback.flush_and_close().await.unwrap();
        assert_eq!(saved_once_ended(&p), vec![ms(LAST)], "saved once");
        assert_eq!(p.paired.playbacks_started(), 1, "not started again");
        p.stop().await;
    })
    .await;
}

/// A home server without `spoolframe:save-position`: the position is
/// reported as progress, as before, and nothing is saved by item.
#[tokio::test]
async fn a_home_without_save_position_is_reported_the_ended_play_s_position() {
    within(async {
        let p = Paired::start(Features::empty()).await;
        let playback = p.paused_and_ended().await;
        until(
            "the position is reported home after the read found it ended",
            || {
                let Some(&ended) = p.paired.expired_reads().first() else {
                    return false;
                };
                reported(&p.home)
                    .iter()
                    .any(|&(at, position)| at > ended && position == ms(LAST))
            },
        )
        .await;
        playback.close().await.unwrap();
        assert_eq!(p.home.count("save_position"), 0);
        p.stop().await;
    })
    .await;
}

/// The player moved while paused with nothing sent of it (as a seek may
/// leave it): the keep-alive that finds the playback ended saves where
/// it is, not where it paused.
#[tokio::test]
async fn the_ended_pause_saves_the_latest_place_not_the_pause_s() {
    within(async {
        let p = Paired::start(Features::all()).await;
        let later = LAST + Duration::from_secs(5);
        let _playback = p
            .paused_then(|playback| playback.0.state.lock().set_position(later))
            .await;
        until("the position is saved at home", || {
            !saved_once_ended(&p).is_empty()
        })
        .await;
        assert_eq!(saved_once_ended(&p), vec![ms(later)]);
        p.stop().await;
    })
    .await;
}

/// The ended pause's place was saved by item; a `finish` there whose last
/// report then times out is done all the same, and closed, and saves it
/// no second time.
#[tokio::test]
async fn a_finish_at_the_ended_pause_s_saved_place_is_done_though_its_report_timed_out() {
    within(async {
        let timeouts = Timeouts {
            request: Duration::from_secs(1),
            ..Timeouts::default()
        };
        let p = Paired::start_with(Features::all(), timeouts).await;
        let playback = p.paused_and_ended().await;
        until("the paused position is saved at home", || {
            !saved_once_ended(&p).is_empty()
        })
        .await;
        p.home.stall("update_watch_progress");
        playback.finish(LAST).await.unwrap();
        assert!(playback.is_closed());
        assert_eq!(saved_once_ended(&p), vec![ms(LAST)], "saved once");
        p.home.release("update_watch_progress");
        p.stop().await;
    })
    .await;
}
