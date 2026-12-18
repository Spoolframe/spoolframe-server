//! Tests: a pair this server holds no link to is dialled for a play
//! (FD-118). A pair whose sync failed plays again at the next play, by
//! every way a play or a download starts; one not reached answers
//! `OriginOffline` at the play's wait, and at once for a while after; a
//! dial runs to its end whoever stops waiting, and the plays meanwhile
//! share it; and the replica's syncs keep their schedule.

use std::pin::pin;
use std::time::Duration;

use spoolframe_protocol::downloads::DownloadDevice;
use spoolframe_protocol::{BitmapSubtitles, Error, Quality};
use spoolframe_types::Platform;

use super::pinning::{Answering, SA, alien, bob_s, bob_s_with, device, who};
use super::redial::{PLAY_DIAL_WAIT, UNREACHED_FOR};
use super::replica::{FIRST_RETRY, Tended};
use super::*;
use crate::store::users::LocalUserId;

/// No test waits on a play longer than this: one that does is stuck.
const STUCK: Duration = Duration::from_secs(10);

/// The play's wait in the tests that wait it out.
const SHORT_WAIT: Duration = Duration::from_millis(200);

fn sa() -> ServerId {
    SA.parse().unwrap()
}

/// Whether `future`, polled once, is still on its way.
fn pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> bool {
    let waker = std::task::Waker::noop();
    future
        .poll(&mut std::task::Context::from_waker(waker))
        .is_pending()
}

/// The ways a play or a download of a paired server's item starts here.
#[derive(Debug, Clone, Copy)]
enum Start {
    Hints,
    Grant,
    Proxy,
    DownloadOptions,
}

impl Start {
    /// Started for Bob of Alice's film: whatever SA then answers, the
    /// pair was asked for.
    async fn of(self, federation: &Federation, bob: LocalUserId) {
        let peer = federation.remote_peer(&alien()).await.unwrap();
        match self {
            Start::Hints => {
                federation.remote_hints(peer.peer()).await;
            }
            Start::Grant => {
                let _ = federation.grant_play(&who(bob), &alien(), device()).await;
            }
            Start::Proxy => {
                let _ = federation.start_proxy(&who(bob), proxy_start()).await;
            }
            Start::DownloadOptions => {
                let options = DownloadDevice {
                    platform: Platform::Ios,
                    capabilities: None,
                };
                let _ = federation
                    .download_options(&who(bob), &alien(), options)
                    .await;
            }
        }
    }
}

/// A start of Alice's film through this server.
fn proxy_start() -> ProxyStart {
    ProxyStart {
        item: alien(),
        selection: None,
        start_ms: None,
        bitmap: BitmapSubtitles::default(),
        quality: Quality::Original,
        display: None,
        capabilities: None,
        onward_share: None,
        device: device(),
    }
}

/// A pair whose sync failed, its link dropped and the replica's wait far
/// from out, is dialled by the next play or download, however it starts:
/// online again. The replica does not sync it meanwhile.
#[tokio::test]
async fn a_pair_whose_sync_failed_is_dialled_by_each_way_a_play_starts() {
    for (key, start) in [
        (40, Start::Hints),
        (41, Start::Grant),
        (42, Start::Proxy),
        (43, Start::DownloadOptions),
    ] {
        let sa_s = Answering::start_with(key, SA, false).await;
        let (store, federation, peer, bob) = bob_s(&format!("fed-redial-start-{key}"), &sa_s).await;
        let mut state = Tended::at(store.clock().now());
        federation.tend(&peer, &mut state).await;
        assert_eq!(sa_s.heard(), ["hello", "libraries"]);
        assert!(
            !federation.online(&sa()),
            "the failed sync dropped the link"
        );
        tokio::time::timeout(STUCK, start.of(&federation, bob))
            .await
            .unwrap();
        assert!(federation.online(&sa()), "{start:?} dialled it");
        assert_eq!(
            sa_s.heard()[..3],
            ["hello", "libraries", "hello"],
            "{start:?}"
        );
        let heard = sa_s.heard().len();
        federation.tend(&peer, &mut state).await;
        assert_eq!(
            sa_s.heard().len(),
            heard,
            "{start:?}: the replica waits still"
        );
    }
}

/// A play waits for the pair's dial, and no longer than its wait: here
/// the dial is held, and the play is `OriginOffline` at its wait while
/// the dial is still on its way.
#[tokio::test]
async fn a_play_is_offline_at_its_wait_with_the_dial_still_on_its_way() {
    let sa_s = Answering::start(44, SA).await;
    let (_store, federation, _peer, bob) = bob_s_with("fed-redial-wait", &sa_s, SHORT_WAIT).await;
    let (held, _go) = federation.holds.dialing.next();
    let (bob, film) = (who(bob), alien());
    let began = std::time::Instant::now();
    let mut play = pin!(federation.grant_play(&bob, &film, device()));
    tokio::select! {
        granted = &mut play => panic!("answered before the dial was held: {granted:?}"),
        held = held => held.unwrap(),
    }
    let granted = tokio::time::timeout(STUCK, play).await.unwrap();
    assert!(
        matches!(granted, Err(ProxyError::Origin(Error::OriginOffline))),
        "{granted:?}"
    );
    assert!(
        began.elapsed() < PLAY_DIAL_WAIT,
        "the wait set, not the default"
    );
    assert!(
        federation.dial_on_way(&sa()),
        "the wait ended it, not the dial"
    );
    assert!(!federation.online(&sa()));
}

/// A dial slower than the play's wait goes on to its end: the play that
/// set it off is offline, and the next play uses the link it kept.
#[tokio::test]
async fn a_dial_slower_than_the_play_s_wait_is_kept_for_the_next_play() {
    let sa_s = Answering::start(45, SA).await;
    let (_store, federation, _peer, bob) = bob_s_with("fed-redial-slow", &sa_s, SHORT_WAIT).await;
    let (held, go) = federation.holds.dialing.next();
    let mut changes = federation.links.changes();
    let (bob, film) = (who(bob), alien());
    let first = tokio::time::timeout(STUCK, async {
        tokio::join!(federation.grant_play(&bob, &film, device()), held).0
    })
    .await
    .unwrap();
    assert!(
        matches!(first, Err(ProxyError::Origin(Error::OriginOffline))),
        "{first:?}"
    );
    go.send(()).unwrap();
    tokio::time::timeout(STUCK, async {
        while !federation.online(&sa()) {
            changes.recv().await.unwrap();
        }
    })
    .await
    .expect("the dial kept its link");
    let second = federation.grant_play(&bob, &film, device()).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(sa_s.heard(), ["hello", "assertion"], "dialled once");
}

/// A dial's connection is not used, nor the pair online, until its pin
/// is checked (C8-01): held there, nothing sees it.
#[tokio::test]
async fn a_dial_s_link_is_not_used_before_its_pin_is_checked() {
    let sa_s = Answering::start(46, SA).await;
    let (_store, federation, peer, _) = bob_s("fed-redial-unchecked", &sa_s).await;
    let (held, go) = federation.holds.dialing.next();
    let check = async {
        held.await.unwrap();
        assert_eq!(sa_s.heard(), ["hello"], "the pair answered");
        assert!(!federation.online(&sa()));
        assert!(federation.links.pinned(&peer).is_none());
        go.send(()).unwrap();
    };
    let (connected, ()) = tokio::join!(federation.connect(&peer), check);
    connected.unwrap();
    assert!(federation.online(&sa()), "kept once checked");
}

/// A play that gives up does not end the dial: another play waiting on
/// it is reached, and the pair was dialled once.
#[tokio::test]
async fn a_play_that_gives_up_leaves_the_dial_to_the_others() {
    let sa_s = Answering::start(47, SA).await;
    let (_store, federation, peer, _) = bob_s("fed-redial-gives-up", &sa_s).await;
    let (held, go) = federation.holds.dialing.next();
    {
        let mut first = pin!(federation.link_for_play(&peer));
        tokio::select! {
            linked = &mut first => panic!("answered before the dial was held: {linked:?}"),
            held = held => held.unwrap(),
        }
    }
    let mut second = pin!(federation.link_for_play(&peer));
    assert!(pending(second.as_mut()), "it waits on the dial on its way");
    go.send(()).unwrap();
    let linked = tokio::time::timeout(STUCK, second).await.unwrap();
    assert!(linked.is_some());
    assert_eq!(sa_s.heard(), ["hello"], "dialled once");
}

/// A play that comes while a dial is on its way takes that dial's
/// outcome, and dials nothing itself: here the dial fails, as the pair's
/// key moves meanwhile, and the new key, though it answers, is not
/// dialled for the play.
#[tokio::test]
async fn plays_that_come_while_a_dial_is_on_its_way_share_its_failure() {
    let (old, new) = (
        Answering::start(48, SA).await,
        Answering::start(49, SA).await,
    );
    let (store, federation, peer, _) = bob_s("fed-redial-shared", &old).await;
    store.hold_peer_key(&peer.id, &new.key()).await.unwrap();
    let (held, go) = federation.holds.dialing.next();
    let first = federation.link_for_play(&peer);
    let second = async {
        held.await.unwrap();
        let mut second = pin!(federation.link_for_play(&peer));
        assert!(pending(second.as_mut()), "it waits on the first's dial");
        federation
            .confirm_key(&peer.id, &new.key(), "bob")
            .await
            .unwrap();
        new.reached_for(&store, &peer).await;
        go.send(()).unwrap();
        second.await
    };
    let (first, second) = tokio::time::timeout(STUCK, async { tokio::join!(first, second) })
        .await
        .expect("no play is stuck");
    assert!(first.is_none(), "the dial was of the old key");
    assert!(second.is_none(), "the second took its outcome");
    assert_eq!(old.heard(), ["hello"]);
    assert!(new.heard().is_empty(), "dialled by neither");
}

/// A dial that failed is remembered for a while: the plays meanwhile are
/// offline at once, and dial nothing. Here the pair's key answers as
/// another server (C8-06), which is told the Federation page once, not
/// at each play. Once the while is out, a play dials again.
#[tokio::test]
async fn a_pair_not_reached_is_offline_at_once_for_a_while() {
    let other = Answering::start(50, "cccccccccccccccc").await;
    let (store, federation, peer, bob) = bob_s("fed-redial-remembered", &other).await;
    assert!(!federation.remote_hints(&peer).await.online);
    assert_eq!(other.heard(), ["hello"]);
    let granted = federation.grant_play(&who(bob), &alien(), device()).await;
    assert!(
        matches!(granted, Err(ProxyError::Origin(Error::OriginOffline))),
        "{granted:?}"
    );
    let started = federation.start_proxy(&who(bob), proxy_start()).await;
    assert!(
        matches!(started, Err(ProxyError::Assert(AssertError::Offline))),
        "{started:?}"
    );
    assert_eq!(other.heard(), ["hello"], "not dialled again");
    store.clock().advance(UNREACHED_FOR);
    assert!(!federation.remote_hints(&peer).await.online);
    assert_eq!(other.heard(), ["hello", "hello"], "dialled again");
}

/// A play whose wait ran out leaves the pair offline at once to the next
/// asks, the dial still on its way: a play through this server, after
/// the device's hints, does not wait a second time.
#[tokio::test]
async fn a_play_through_this_server_after_the_hints_waits_once() {
    let sa_s = Answering::start(51, SA).await;
    let (_store, federation, peer, bob) = bob_s_with("fed-redial-once", &sa_s, SHORT_WAIT).await;
    let (_held, _go) = federation.holds.dialing.next();
    let hints = tokio::time::timeout(STUCK, federation.remote_hints(&peer))
        .await
        .unwrap();
    assert!(!hints.online);
    assert!(federation.dial_on_way(&sa()));
    let mut next = pin!(federation.link_for_play(&peer));
    assert!(
        !pending(next.as_mut()),
        "answered at once, not after another wait"
    );
    let started = federation.start_proxy(&who(bob), proxy_start()).await;
    assert!(
        matches!(started, Err(ProxyError::Assert(AssertError::Offline))),
        "{started:?}"
    );
}

/// The replica's schedule is its own: a sync owed since one failed, the
/// pair dialled again by a play meanwhile, is made once its wait is out,
/// not at the play, and on the play's link.
#[tokio::test]
async fn a_sync_owed_since_one_failed_keeps_its_schedule_after_a_play_s_dial() {
    let sa_s = Answering::start(52, SA).await;
    let (store, federation, peer, _) = bob_s("fed-redial-schedule", &sa_s).await;
    let clock = store.clock().clone();
    let mut state = Tended::at(clock.now());
    federation.tend(&peer, &mut state).await;
    assert_eq!(sa_s.heard(), ["hello", "libraries"]);
    // The pair says what it shares changed: synced at once, and the sync
    // fails, its link dropped.
    sa_s.lists(false);
    federation.notices.noticed(&peer.id);
    federation.tend(&peer, &mut state).await;
    assert_eq!(sa_s.heard(), ["hello", "libraries", "libraries"]);
    assert!(!federation.online(&sa()));
    sa_s.lists(true);
    assert!(federation.remote_hints(&peer).await.online);
    federation.tend(&peer, &mut state).await;
    assert_eq!(
        sa_s.heard(),
        ["hello", "libraries", "libraries", "hello"],
        "not synced at the play"
    );
    clock.advance(FIRST_RETRY);
    federation.tend(&peer, &mut state).await;
    assert_eq!(
        sa_s.heard(),
        ["hello", "libraries", "libraries", "hello", "libraries"],
        "synced once the wait is out, on the play's link"
    );
    assert_eq!(state.failures, 0);
}

/// A sync that failed outside the replica's look (an admin's Refresh),
/// its link then made again by a play before the replica looks, is still
/// owed: the replica makes it at its next look, not when the pair is
/// next due.
#[tokio::test]
async fn a_refresh_that_failed_is_owed_though_a_play_dialled_the_pair_since() {
    let sa_s = Answering::start(53, SA).await;
    let (store, federation, peer, _) = bob_s("fed-redial-owed", &sa_s).await;
    let mut state = Tended::at(store.clock().now());
    federation.tend(&peer, &mut state).await;
    assert_eq!(sa_s.heard(), ["hello", "libraries"]);
    sa_s.lists(false);
    let refreshed = federation.refresh(&peer.id).await;
    assert!(refreshed.is_err(), "{refreshed:?}");
    sa_s.lists(true);
    assert!(federation.remote_hints(&peer).await.online);
    assert_eq!(sa_s.heard(), ["hello", "libraries", "libraries", "hello"]);
    federation.tend(&peer, &mut state).await;
    assert_eq!(
        sa_s.heard(),
        ["hello", "libraries", "libraries", "hello", "libraries"],
        "the failed sync is made at the replica's next look"
    );
}
