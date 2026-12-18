//! Watch rules, and watch state and Home (P1-14, P1-22) through [`Watch`]
//! itself: a store, the fake catalog and the stand-in ffprobe, no
//! connection. `tests/it/watch.rs` keeps the requests' wiring.

use std::time::Duration;

use spoolframe_catalog::Catalog;
use spoolframe_protocol::HomeScreen;
use spoolframe_types::{Item, Marker, MarkerKind, MediaId, MediaKind, Namespace, PlaybackState};

use super::test_helpers::{Harness, harness};
use super::*;
use crate::principal::Principal;
use crate::store::watch::WatchUpdate;
use crate::test_support::{
    FED_ORIGIN, OldKey, episode, fed_copy, movie, second_copy, show, write_episode,
};

#[test]
fn without_credits_an_item_is_watched_at_ninety_five_percent() {
    let rules = WatchRules::default();
    // 95% of 2 h is 114 min.
    let movie = Some(Duration::from_secs(7200));
    assert!(!rules.is_watched(Duration::from_secs(6839), movie, None));
    assert!(rules.is_watched(Duration::from_secs(6840), movie, None));
}

#[test]
fn time_left_does_not_make_an_item_watched() {
    let rules = WatchRules::default();
    // 44 min, with 4 minutes left: 91%.
    let episode = Some(Duration::from_secs(2640));
    assert!(!rules.is_watched(Duration::from_secs(2400), episode, None));
    // A 4-minute clip always has less than 5 minutes left.
    let clip = Some(Duration::from_secs(240));
    assert!(!rules.is_watched(Duration::from_secs(10), clip, None));
    assert!(!rules.is_watched(Duration::from_secs(227), clip, None));
    assert!(rules.is_watched(Duration::from_secs(228), clip, None));
}

#[test]
fn without_a_duration_nothing_is_watched_by_progress() {
    assert!(!WatchRules::default().is_watched(Duration::from_secs(99_999), None, None));
}

#[test]
fn with_credits_that_run_to_the_end_watched_is_at_their_start_exactly() {
    let rules = WatchRules::default();
    let episode = Some(Duration::from_secs(2640));
    // Short credits, from 98%: 95% (41:48) is not the point.
    let credits = Some(Duration::from_secs(2590));
    assert!(!rules.is_watched(Duration::from_secs(2589), episode, credits));
    assert!(rules.is_watched(Duration::from_secs(2590), episode, credits));
    // Long credits: before 95%.
    let long = Some(Duration::from_secs(1800));
    assert!(rules.is_watched(Duration::from_secs(1800), episode, long));
}

#[test]
fn credits_that_run_to_the_end_need_no_duration() {
    let rules = WatchRules::default();
    let credits = Some(Duration::from_secs(2400));
    assert!(rules.is_watched(Duration::from_secs(2400), None, credits));
    assert!(!rules.is_watched(Duration::from_secs(2399), None, credits));
}

fn marker(kind: MarkerKind, start_ms: u64, to_end: bool) -> Marker {
    Marker {
        kind,
        start: Duration::from_millis(start_ms),
        end: Duration::from_millis(start_ms + 60_000),
        to_end,
    }
}

#[test]
fn only_credits_that_run_to_the_end_give_the_watched_point() {
    // An intro, and credits with a scene after them, do not.
    assert_eq!(
        credits_to_end(&[
            marker(MarkerKind::Intro, 30_000, false),
            marker(MarkerKind::Credits, 2_000_000, false),
        ]),
        None
    );
    assert_eq!(
        credits_to_end(&[
            marker(MarkerKind::Credits, 2_000_000, false),
            marker(MarkerKind::Credits, 2_400_000, true),
        ]),
        Some(Duration::from_secs(2400))
    );
}

impl Harness {
    /// `who` played `id` up to `secs`, as a progress report says: its
    /// file written first, as a playback needs it.
    async fn progress(&self, who: Principal, id: &MediaId, secs: u64) {
        // The fixtures' files, off the test's runtime.
        let (media, key) = (self.media.clone(), id.key().to_owned());
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(media.parent().unwrap()).unwrap();
            std::fs::write(&media, b"stand-in").unwrap();
            write_episode(&media, &key);
        })
        .await
        .unwrap();
        self.watch
            .progress(who, id, Duration::from_secs(secs), None)
            .await
            .unwrap();
    }

    async fn mark(&self, who: Principal, id: &MediaId, watched: bool) {
        self.watch.mark(who, id, watched, None).await.unwrap();
    }

    /// `who`'s state on `id` as a client looking at it gets it: re-linked,
    /// then filled in.
    async fn state_of(&self, who: Principal, id: &MediaId) -> PlaybackState {
        let mut found = self.catalog.item(id).await.unwrap();
        self.watch
            .relink(who, id, &found.external_ids)
            .await
            .unwrap();
        self.watch.fill(who, &mut [&mut found.item]).await.unwrap();
        match found.item {
            Item::Movie(m) => m.playback,
            Item::Episode(e) => e.playback,
            other => panic!("no state: {other:?}"),
        }
    }

    async fn home(&self, who: Principal) -> HomeScreen {
        self.watch.home(who).await.unwrap()
    }

    async fn hide(&self, who: Principal, id: &MediaId) {
        self.watch.hide(who, id, None).await.unwrap();
    }
}

fn ids(items: &[Item]) -> Vec<String> {
    items.iter().map(|i| i.id().to_string()).collect()
}

fn season_id(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Season, key).unwrap()
}

#[tokio::test]
async fn progress_past_the_threshold_marks_watched() {
    crate::catalog::scope::as_person(async move {
        let h = harness("threshold").await;
        let id = movie().id().clone();
        // The fake movie is 7020 s long: 95% is 6669 s.
        h.progress(h.alice, &id, 6669).await;
        let state = h.state_of(h.alice, &id).await;
        assert!(state.watched);
        assert_eq!(state.position, None);
    })
    .await
}

#[tokio::test]
async fn under_a_minute_is_not_in_progress() {
    crate::catalog::scope::as_person(async move {
        let h = harness("not-started").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 30).await;
        assert_eq!(h.state_of(h.alice, &id).await.position, None);
        assert!(h.home(h.alice).await.continue_watching.is_empty());
    })
    .await
}

#[tokio::test]
async fn fast_updates_are_coalesced() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        // Within the throttle: not written.
        h.progress(h.alice, &id, 610).await;
        h.progress(h.alice, &id, 620).await;
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
        // Crossing into watched is always written.
        h.progress(h.alice, &id, 6900).await;
        assert!(h.state_of(h.alice, &id).await.watched);
    })
    .await
}

/// Once the throttle interval has passed, the next report is written.
#[tokio::test]
async fn an_update_after_the_throttle_interval_is_written() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-over").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        h.clock
            .advance(h.watch.rules().throttle - Duration::from_secs(1));
        h.progress(h.alice, &id, 610).await;
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
        h.clock.advance(Duration::from_secs(1));
        h.progress(h.alice, &id, 620).await;
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(620))
        );
    })
    .await
}

/// A play shorter than the throttle stops where it stopped: the report
/// the throttle held is written at the stop, not lost with the playback.
#[tokio::test]
async fn a_stop_writes_the_report_the_throttle_held() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-stop").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 1800).await;
        h.progress(h.alice, &id, 1806).await;
        h.watch.stopped(h.alice, &id, None).await.unwrap();
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(1806))
        );
    })
    .await
}

/// A position save refused (the item is in a library now hidden from the
/// person) changes nothing: the report the throttle held is still the
/// stop's to write.
#[tokio::test]
async fn a_refused_saved_position_keeps_the_held_report() {
    crate::catalog::scope::as_person(async move {
        let h = harness("save-refused").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 1800).await;
        h.progress(h.alice, &id, 1806).await;
        let hidden = spoolframe_types::LibraryId::new(Namespace::Plex, "9").unwrap();
        h.catalog.move_to(&id, hidden.clone());
        let save = h
            .watch
            .save_position(h.alice, &id, Duration::from_secs(2400), None, None);
        assert!(
            crate::catalog::scope::within([hidden].into(), save)
                .await
                .is_err()
        );
        h.watch.stopped(h.alice, &id, None).await.unwrap();
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(1806))
        );
    })
    .await
}

/// A new playback started soon after the last one's write has all its
/// reports held, its first too: its stop still writes where it stopped,
/// not the last playback's place.
#[tokio::test]
async fn a_short_play_right_after_another_keeps_its_own_stop() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-next").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 3008).await;
        h.watch.stopped(h.alice, &id, None).await.unwrap();
        h.progress(h.alice, &id, 1800).await;
        h.progress(h.alice, &id, 1806).await;
        h.watch.stopped(h.alice, &id, None).await.unwrap();
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(1806))
        );
    })
    .await
}

/// A held report outlives the throttle until its stop: another item's
/// write meanwhile does not let it go.
#[tokio::test]
async fn a_held_report_is_kept_for_its_stop_past_the_throttle() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-held").await;
        let id = movie().id().clone();
        let other = episode("15", "14", 2, 1).id().clone();
        h.progress(h.alice, &id, 1800).await;
        h.progress(h.alice, &id, 1806).await;
        h.clock.advance(h.watch.rules().throttle);
        h.progress(h.alice, &other, 600).await;
        h.watch.stopped(h.alice, &id, None).await.unwrap();
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(1806))
        );
    })
    .await
}

/// What judged the throttle is let go once the throttle has passed:
/// the server does not remember every item ever played (Review
/// 2026-10-11 N7.2).
#[tokio::test]
async fn writes_past_the_throttle_are_forgotten() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-forgotten").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        h.progress(h.bob, &id, 600).await;
        assert_eq!(h.watch.written.lock().len(), 2);
        h.clock.advance(h.watch.rules().throttle);
        h.progress(h.alice, &id, 700).await;
        // Bob's write is past the throttle and gone; Alice's new one stays.
        assert_eq!(h.watch.written.lock().len(), 1);
    })
    .await
}

/// The end of an item is throttled like the rest of it: one write at the
/// crossing into watched, not one per report after it.
#[tokio::test]
async fn fast_updates_after_the_crossing_into_watched_are_coalesced() {
    crate::catalog::scope::as_person(async move {
        let h = harness("throttle-watched").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 6900).await;
        h.progress(h.alice, &id, 6910).await;
        h.progress(h.alice, &id, 6920).await;
        let rows = h.store.all_watch(h.alice).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].watched);
        assert_eq!(rows[0].position_ms, Some(6_900_000));
    })
    .await
}

/// Episode 15 is 2640 s long, with credits from 2400 s to its end: without
/// them it would be watched at 95%, 2508 s.
#[tokio::test]
async fn an_item_is_watched_at_the_start_of_credits_that_run_to_its_end() {
    crate::catalog::scope::as_person(async move {
        let h = harness("credits").await;
        let id = episode("15", "14", 2, 1).id().clone();
        h.progress(h.alice, &id, 2399).await;
        let state = h.state_of(h.alice, &id).await;
        assert!(!state.watched);
        assert_eq!(state.position, Some(Duration::from_secs(2399)));
        h.progress(h.bob, &id, 2400).await;
        assert!(h.state_of(h.bob, &id).await.watched);
    })
    .await
}

/// The crossing into watched is written inside the throttle interval, and
/// is judged there by the same credits as the write before it.
#[tokio::test]
async fn the_crossing_at_the_credits_is_written_within_the_throttle() {
    crate::catalog::scope::as_person(async move {
        let h = harness("credits-throttle").await;
        let id = episode("15", "14", 2, 1).id().clone();
        h.progress(h.alice, &id, 2380).await;
        // Before the credits: no crossing, so not written.
        h.progress(h.alice, &id, 2390).await;
        let state = h.state_of(h.alice, &id).await;
        assert!(!state.watched);
        assert_eq!(state.position, Some(Duration::from_secs(2380)));
        h.progress(h.alice, &id, 2400).await;
        assert!(h.state_of(h.alice, &id).await.watched);
    })
    .await
}

/// An item with no such credits is watched at 95% and not before: episode
/// 12 is probed as 1309.472 seconds: 95% falls between 1243 and 1244 seconds.
#[tokio::test]
async fn an_item_without_credits_that_run_to_its_end_is_watched_at_95_percent() {
    crate::catalog::scope::as_person(async move {
        let h = harness("no-credits").await;
        let id = episode("12", "11", 1, 1).id().clone();
        h.progress(h.alice, &id, 1243).await;
        let state = h.state_of(h.alice, &id).await;
        assert!(!state.watched);
        assert_eq!(state.position, Some(Duration::from_secs(1243)));
        h.progress(h.bob, &id, 1244).await;
        assert!(h.state_of(h.bob, &id).await.watched);
    })
    .await
}

#[tokio::test]
async fn continue_watching_is_newest_first() {
    crate::catalog::scope::as_person(async move {
        let h = harness("continue").await;
        let movie_id = movie().id().clone();
        let episode_id = episode("13", "11", 1, 2).id().clone();
        h.progress(h.alice, &movie_id, 600).await;
        // updated_at has one-second resolution.
        h.clock.advance(Duration::from_secs(1));
        h.progress(h.alice, &episode_id, 300).await;
        let home = h.home(h.alice).await;
        assert_eq!(
            ids(&home.continue_watching),
            [episode_id.to_string(), movie_id.to_string()]
        );
        let Item::Episode(e) = &home.continue_watching[0] else {
            panic!("not an episode");
        };
        assert_eq!(e.playback.position, Some(Duration::from_secs(300)));
    })
    .await
}

#[tokio::test]
async fn marking_a_season_watched_marks_its_episodes() {
    crate::catalog::scope::as_person(async move {
        let h = harness("mark-season").await;
        h.mark(h.alice, &season_id("11"), true).await;
        for e in [episode("12", "11", 1, 1), episode("13", "11", 1, 2)] {
            assert!(h.state_of(h.alice, e.id()).await.watched, "{}", e.id());
        }
        // Only that season, and only for alice.
        assert!(
            !h.state_of(h.alice, episode("15", "14", 2, 1).id())
                .await
                .watched
        );
        assert!(
            !h.state_of(h.bob, episode("12", "11", 1, 1).id())
                .await
                .watched
        );
    })
    .await
}

#[tokio::test]
async fn marking_a_show_watched_marks_every_episode_and_unmarking_clears_them() {
    crate::catalog::scope::as_person(async move {
        let h = harness("mark-show").await;
        let all = [
            episode("21", "20", 0, 1),
            episode("12", "11", 1, 1),
            episode("13", "11", 1, 2),
            episode("15", "14", 2, 1),
        ];
        h.mark(h.alice, show().id(), true).await;
        for e in &all {
            assert!(h.state_of(h.alice, e.id()).await.watched, "{}", e.id());
        }
        h.mark(h.alice, &season_id("11"), false).await;
        assert!(!h.state_of(h.alice, all[1].id()).await.watched);
        assert!(!h.state_of(h.alice, all[2].id()).await.watched);
        assert!(h.state_of(h.alice, all[3].id()).await.watched);
    })
    .await
}

#[tokio::test]
async fn next_up_crosses_a_season_boundary() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        h.mark(h.alice, episode("13", "11", 1, 2).id(), true).await;
        // Season 2, episode 1; specials (season 0) are skipped.
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
    })
    .await
}

#[tokio::test]
async fn next_up_is_after_the_latest_watched_episode() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-gap").await;
        // Watched E2 but not E1: next up is what follows E2.
        h.mark(h.alice, episode("13", "11", 1, 2).id(), true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
    })
    .await
}

/// A panic while the next-up cache is locked (PX-10) does not break Home
/// for everyone after it: the lock does not poison.
#[tokio::test]
async fn next_up_works_after_a_panic_while_its_cache_was_locked() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-after-panic").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let panicked = std::thread::scope(|s| {
            s.spawn(|| {
                let _held = h.watch.next_up.lock();
                panic!("a bug while the next-up cache is held");
            })
            .join()
            .is_err()
        });
        assert!(panicked);
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// A rewatch: the whole show was watched once, and the person is back at
/// the start. Next up follows what they watched last, not the finale.
#[tokio::test]
async fn next_up_follows_the_most_recently_watched_episode() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-rewatch").await;
        h.mark(h.alice, episode("15", "14", 2, 1).id(), true).await;
        // updated_at has one-second resolution.
        h.clock.advance(Duration::from_secs(1));
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// The same film in two libraries: two items with the same external ids.
/// Each keeps its own state.
#[tokio::test]
async fn a_second_copy_of_a_film_does_not_take_the_first_copy_s_state() {
    crate::catalog::scope::as_person(async move {
        let h = harness("two-copies").await;
        let first = movie().id().clone();
        let second = second_copy().id().clone();
        h.progress(h.alice, &first, 600).await;
        assert_eq!(h.state_of(h.alice, &second).await, PlaybackState::default());
        assert_eq!(
            h.state_of(h.alice, &first).await.position,
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            ids(&h.home(h.alice).await.continue_watching),
            [first.to_string()]
        );
    })
    .await
}

/// `id`'s state as an app that names the federation feature is shown it
/// on its Item page: its title's newest, whichever copy played.
async fn title_state_of(h: &Harness, who: Principal, id: &MediaId) -> PlaybackState {
    let mut found = h.catalog.item(id).await.unwrap();
    let title = h.watch.title_key(&found).await;
    h.watch.relink(who, id, &title).await.unwrap();
    h.watch
        .fill_title(who, &mut found.item, &title)
        .await
        .unwrap();
    match found.item {
        Item::Movie(m) => m.playback,
        Item::Episode(e) => e.playback,
        other => panic!("no state: {other:?}"),
    }
}

/// The keys `who` has a state under.
async fn rows(h: &Harness, who: Principal) -> Vec<String> {
    let mut rows: Vec<String> = h
        .store
        .all_watch(who)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.media_id.to_string())
        .collect();
    rows.sort();
    rows
}

/// P8-03's one progress per title: 40 minutes of a paired server's copy
/// of the film, and this server's own copy resumes at 40 minutes; 30 on
/// this one, and the paired server's resumes at 30. The state is kept
/// once, under this server's own copy once it played: one card in
/// Continue watching.
#[tokio::test]
async fn a_title_s_progress_is_shared_by_its_copies_across_servers() {
    crate::catalog::scope::as_person(async move {
        let h = harness("one-per-title").await;
        let theirs = fed_copy().id().clone();
        let own = movie().id().clone();
        h.progress(h.alice, &theirs, 2400).await;
        assert_eq!(
            title_state_of(&h, h.alice, &own).await.position,
            Some(Duration::from_secs(2400))
        );
        h.clock.advance(Duration::from_secs(60));
        h.progress(h.alice, &own, 1800).await;
        assert_eq!(
            title_state_of(&h, h.alice, &theirs).await.position,
            Some(Duration::from_secs(1800))
        );
        assert_eq!(rows(&h, h.alice).await, [own.to_string()], "folded");
        let home = h.watch.home_as(h.alice, true).await.unwrap();
        assert_eq!(ids(&home.continue_watching), [own.to_string()]);
    })
    .await
}

/// MCP's watch history names no feature: a paired server's items are not
/// in it, nor counted (L2).
#[tokio::test]
async fn watch_history_leaves_a_paired_server_s_items_out() {
    crate::catalog::scope::as_person(async move {
        let h = harness("fed-history").await;
        h.progress(h.alice, fed_copy().id(), 2400).await;
        let (items, total) = h.watch.history(h.alice, 0, 10).await.unwrap();
        assert_eq!((items.len(), total), (0, 0));
    })
    .await
}

/// This server's own copy keeps its state when a paired server's copy of
/// the same title turns up and is looked at and played (M1): that copy's
/// progress is written to this server's row, which keeps its key.
#[tokio::test]
async fn a_paired_server_s_copy_never_takes_the_own_copy_s_state() {
    crate::catalog::scope::as_person(async move {
        let h = harness("own-copy-kept").await;
        let theirs = fed_copy().id().clone();
        let own = movie().id().clone();
        h.progress(h.alice, &own, 600).await;
        assert_eq!(
            title_state_of(&h, h.alice, &theirs).await.position,
            Some(Duration::from_secs(600))
        );
        assert_eq!(rows(&h, h.alice).await, [own.to_string()], "not moved");
        h.clock.advance(Duration::from_secs(60));
        h.progress(h.alice, &theirs, 2400).await;
        assert_eq!(rows(&h, h.alice).await, [own.to_string()]);
        assert_eq!(
            h.state_of(h.alice, &own).await.position,
            Some(Duration::from_secs(2400))
        );
    })
    .await
}

/// A paired server's copy of a title played here reaches watched within
/// the throttle: the crossing is judged on the row its progress is
/// written to, this server's own copy's, not on its own `fed:` id, which
/// holds no row.
#[tokio::test]
async fn a_paired_copy_s_progress_reaches_watched_within_the_throttle() {
    crate::catalog::scope::as_person(async move {
        let h = harness("fed-copy-watched").await;
        let theirs = fed_copy().id().clone();
        let own = movie().id().clone();
        h.progress(h.alice, &own, 600).await;
        h.clock.advance(Duration::from_secs(60));
        h.progress(h.alice, &theirs, 2400).await;
        // Within the throttle, at 98% of the 7020 s film.
        h.progress(h.alice, &theirs, 6900).await;
        assert!(h.state_of(h.alice, &own).await.watched);
    })
    .await
}

/// An episode played here and its copy on a paired server are one title,
/// by their show's ids, season and number: the paired copy's progress
/// lands on the row the episode's own play wrote.
#[tokio::test]
async fn an_episode_s_copies_land_on_one_row() {
    crate::catalog::scope::as_person(async move {
        let h = harness("episode-one-row").await;
        let own = episode("12", "11", 1, 1).id().clone();
        let theirs = MediaId::federated(&FED_ORIGIN.parse().unwrap(), &own);
        h.progress(h.alice, &own, 300).await;
        h.clock.advance(Duration::from_secs(60));
        h.progress(h.alice, &theirs, 600).await;
        assert_eq!(rows(&h, h.alice).await, [own.to_string()]);
        assert_eq!(
            h.state_of(h.alice, &own).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

/// Offline (PX-38), a paired server's film is synced as the server's own
/// are (P8-03).
#[tokio::test]
async fn a_paired_server_s_film_watched_offline_is_synced() {
    crate::catalog::scope::as_person(async move {
        let h = harness("fed-offline").await;
        let theirs = fed_copy().id().clone();
        let now = h.store.now();
        let synced = h
            .watch
            .offline(
                h.alice,
                vec![(
                    theirs.clone(),
                    Offline {
                        position: Some(Duration::from_secs(1200)),
                        watched: None,
                        at: now,
                        device_now: now,
                    },
                )],
                None,
            )
            .await
            .unwrap();
        assert_eq!(synced, [Synced::Applied]);
        assert_eq!(
            h.state_of(h.alice, &theirs).await.position,
            Some(Duration::from_secs(1200))
        );
    })
    .await
}

#[tokio::test]
async fn a_second_copy_of_a_film_does_not_take_the_first_copy_s_hide() {
    crate::catalog::scope::as_person(async move {
        let h = harness("two-copies-hide").await;
        let first = movie().id().clone();
        h.progress(h.alice, &first, 600).await;
        h.hide(h.alice, &first).await;
        h.state_of(h.alice, second_copy().id()).await;
        let hidden = h.store.hidden(h.alice).await.unwrap();
        assert_eq!(hidden, [first.clone()].into());
    })
    .await
}

/// The key the film had before Plex gave it a new one.
fn old_key() -> MediaId {
    "plex:movie:99".parse().unwrap()
}

/// Alice is 10 minutes into the film, under its old key.
async fn started_under_the_old_key(h: &Harness) {
    let external_ids = [spoolframe_types::ExternalId::from(format!(
        "test://{}",
        movie().id().key()
    ))];
    h.store
        .save_watch(
            h.alice,
            WatchUpdate {
                media_id: &old_key(),
                show_id: None,
                external_ids: &external_ids,
                show_ids: &[],
                position_ms: Some(600_000),
                duration_ms: Some(7_020_000),
                watched: false,
                unhide: true,
            },
        )
        .await
        .unwrap();
}

/// Plex rebuilt its database and the keys started over: the film's old
/// key is another film's now.
#[tokio::test]
async fn state_under_a_key_that_now_holds_another_film_moves_to_the_new_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("relink-other-film").await;
        let id = movie().id().clone();
        started_under_the_old_key(&h).await;
        h.catalog.set_old_key(
            &old_key(),
            OldKey::AnotherItem(vec!["test://another-film".into()]),
        );
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

/// The old key is a show's now: the item still opens, with its state.
#[tokio::test]
async fn state_under_a_key_that_now_holds_another_kind_moves_to_the_new_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("relink-other-kind").await;
        let id = movie().id().clone();
        started_under_the_old_key(&h).await;
        h.catalog.set_old_key(&old_key(), OldKey::AnotherKind);
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

/// The old key is one this catalog does not serve (the state was written
/// with another catalog, P9).
#[tokio::test]
async fn state_under_another_catalog_s_key_moves_to_the_new_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("relink-foreign").await;
        let id = movie().id().clone();
        started_under_the_old_key(&h).await;
        h.catalog.set_old_key(&old_key(), OldKey::Foreign);
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

/// A catalog that cannot say what the old key holds: the item opens
/// without the state, the state stays where it is, and it moves at the
/// next look once the catalog answers.
#[tokio::test]
async fn state_stays_while_the_catalog_cannot_answer_for_the_old_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("relink-unreachable").await;
        let id = movie().id().clone();
        started_under_the_old_key(&h).await;
        h.catalog.set_old_key(&old_key(), OldKey::Unreachable);
        assert_eq!(h.state_of(h.alice, &id).await, PlaybackState::default());
        let rows = h.store.all_watch(h.alice).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].media_id, old_key().clone());

        h.catalog.forget_old_key(&old_key());
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

/// The second copy has no state, so each look at it asks whether the
/// first copy's key still holds the film: with the narrow call, and the
/// answer is kept for the next look.
#[tokio::test]
async fn looks_at_a_second_copy_ask_about_the_first_copy_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("two-copies-asked-once").await;
        let first = movie().id().clone();
        let second = second_copy().id().clone();
        h.progress(h.alice, &first, 600).await;
        h.catalog.take_calls(&first);
        h.state_of(h.alice, &second).await;
        h.state_of(h.alice, &second).await;
        assert_eq!(h.catalog.take_calls(&first), ["external_ids"]);
    })
    .await
}

/// The answer is kept for [`SAME_ITEM_CACHE`] only: a real re-key is
/// seen at most that long after it.
#[tokio::test]
async fn a_look_at_a_second_copy_after_the_cache_asks_again() {
    crate::catalog::scope::as_person(async move {
        let h = harness("two-copies-asked-again").await;
        let first = movie().id().clone();
        let second = second_copy().id().clone();
        h.progress(h.alice, &first, 600).await;
        h.state_of(h.alice, &second).await;
        h.catalog.take_calls(&first);
        h.clock.advance(SAME_ITEM_CACHE);
        h.state_of(h.alice, &second).await;
        assert_eq!(h.catalog.take_calls(&first), ["external_ids"]);
    })
    .await
}

/// Continue watching, Next up and Recently added are read from the
/// catalog at once: each one's first catalog call is held until all
/// three are in flight. One after another, there is never more than one.
#[tokio::test]
async fn home_reads_its_three_rows_at_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("home-at-once").await;
        let film = movie().id().clone();
        h.progress(h.alice, &film, 600).await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let gate = crate::test_support::Gate::new(3);
        h.catalog.hold(gate.clone());
        let home = h.home(h.alice).await;
        assert_eq!(gate.most(), 3);
        assert_eq!(ids(&home.continue_watching), [film.to_string()]);
        assert_eq!(ids(&home.next_up), ["plex:episode:13"]);
        assert_eq!(ids(&home.recently_added), [film.to_string()]);
    })
    .await
}

#[tokio::test]
async fn home_lists_recently_added() {
    crate::catalog::scope::as_person(async move {
        let h = harness("recent").await;
        assert_eq!(
            ids(&h.home(h.alice).await.recently_added),
            [movie().id().to_string()]
        );
    })
    .await
}

#[tokio::test]
async fn a_hidden_movie_leaves_only_that_user_s_home_and_keeps_its_state() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-movie").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        h.progress(h.bob, &id, 600).await;
        h.hide(h.alice, &id).await;
        assert!(h.home(h.alice).await.continue_watching.is_empty());
        assert_eq!(
            ids(&h.home(h.bob).await.continue_watching),
            [id.to_string()]
        );
        // Resume still resumes.
        assert_eq!(
            h.state_of(h.alice, &id).await.position,
            Some(Duration::from_secs(600))
        );
    })
    .await
}

#[tokio::test]
async fn playing_a_hidden_movie_brings_it_back() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-play").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        h.hide(h.alice, &id).await;
        // Within the write throttle of the last update: not written, but played.
        h.progress(h.alice, &id, 610).await;
        assert_eq!(
            ids(&h.home(h.alice).await.continue_watching),
            [id.to_string()]
        );
    })
    .await
}

/// Removing an episode removes that card only: playing another episode of
/// the show does not bring it back, as playing it does.
#[tokio::test]
async fn a_removed_episode_stays_removed_when_another_episode_is_played() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-episode").await;
        let watched = episode("12", "11", 1, 1).id().clone();
        let started = episode("13", "11", 1, 2).id().clone();
        h.mark(h.alice, &watched, true).await;
        h.progress(h.alice, &started, 300).await;
        h.hide(h.alice, &started).await;
        let hidden = h.home(h.alice).await;
        assert!(hidden.continue_watching.is_empty());
        // Recently added is not Continue watching.
        assert!(!hidden.recently_added.is_empty());

        h.mark(h.alice, &watched, true).await;
        assert!(h.home(h.alice).await.continue_watching.is_empty());
    })
    .await
}

/// Lanterns S1E8 and Banshee S3E9, on the user's server: the episode after
/// the one watched is started, and was in both rows.
#[tokio::test]
async fn an_episode_in_progress_is_in_continue_watching_and_not_in_next_up() {
    crate::catalog::scope::as_person(async move {
        let h = harness("one-row-started").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let started = episode("13", "11", 1, 2).id().clone();
        h.progress(h.alice, &started, 300).await;
        let home = h.home(h.alice).await;
        assert_eq!(ids(&home.continue_watching), [started.to_string()]);
        assert!(home.next_up.is_empty(), "{:?}", ids(&home.next_up));
    })
    .await
}

/// Vigil, on the user's server: S2E3 in progress, and Next up showed S1E2,
/// the episode after an older one watched.
#[tokio::test]
async fn a_show_with_a_later_episode_in_progress_has_nothing_in_next_up() {
    crate::catalog::scope::as_person(async move {
        let h = harness("one-row-later").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        h.progress(h.alice, episode("15", "14", 2, 1).id(), 300)
            .await;
        assert!(h.home(h.alice).await.next_up.is_empty());
    })
    .await
}

#[tokio::test]
async fn finishing_the_episode_in_progress_puts_the_next_one_in_next_up() {
    crate::catalog::scope::as_person(async move {
        let h = harness("one-row-finished").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let started = episode("13", "11", 1, 2).id().clone();
        h.progress(h.alice, &started, 300).await;
        assert!(h.home(h.alice).await.next_up.is_empty());
        // Probed as 1309.472 s: watched at 95%.
        h.progress(h.alice, &started, 1300).await;
        let home = h.home(h.alice).await;
        assert!(home.continue_watching.is_empty());
        assert_eq!(ids(&home.next_up), ["plex:episode:15"]);
    })
    .await
}

/// More items in progress than Continue watching shows: a show whose
/// episode in progress is past the row is still kept out of Next up.
#[tokio::test]
async fn a_show_in_progress_past_the_row_is_kept_out_of_next_up() {
    crate::catalog::scope::as_person(async move {
        let h = harness("one-row-past-the-row").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        h.progress(h.alice, episode("15", "14", 2, 1).id(), 300)
            .await;
        // updated_at has one-second resolution.
        h.clock.advance(Duration::from_secs(1));
        for n in 0..ROW {
            let media_id: MediaId = format!("plex:movie:{}", 100 + n).parse().unwrap();
            h.store
                .save_watch(
                    h.alice,
                    WatchUpdate {
                        media_id: &media_id,
                        show_id: None,
                        external_ids: &[],
                        show_ids: &[],
                        position_ms: Some(600_000),
                        duration_ms: Some(7_000_000),
                        watched: false,
                        unhide: true,
                    },
                )
                .await
                .unwrap();
        }
        assert!(h.home(h.alice).await.next_up.is_empty());
    })
    .await
}

/// "Remove" on a Next up card removes that episode, not the show; once it
/// is watched, the one after it is next up.
#[tokio::test]
async fn removing_a_next_up_episode_removes_only_that_episode() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-next-up").await;
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let next = episode("13", "11", 1, 2).id().clone();
        assert_eq!(ids(&h.home(h.alice).await.next_up), [next.to_string()]);
        h.hide(h.alice, &next).await;
        assert!(h.home(h.alice).await.next_up.is_empty());
        assert_eq!(
            h.store.hidden(h.alice).await.unwrap(),
            [next.clone()].into()
        );

        h.mark(h.alice, &next, true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
    })
    .await
}

/// "Remove" on a Continue watching episode removes that card: another
/// episode of the show in progress stays, and playing the removed one
/// brings it back.
#[tokio::test]
async fn removing_an_episode_in_progress_leaves_the_show_s_others() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-in-progress").await;
        let first = episode("13", "11", 1, 2).id().clone();
        let second = episode("15", "14", 2, 1).id().clone();
        h.progress(h.alice, &first, 300).await;
        // updated_at has one-second resolution.
        h.clock.advance(Duration::from_secs(1));
        h.progress(h.alice, &second, 300).await;
        h.hide(h.alice, &first).await;
        assert_eq!(
            ids(&h.home(h.alice).await.continue_watching),
            [second.to_string()]
        );

        // Within the write throttle: not written, but played.
        h.progress(h.alice, &first, 310).await;
        assert_eq!(
            ids(&h.home(h.alice).await.continue_watching),
            [second.to_string(), first.to_string()]
        );
    })
    .await
}

/// Only a card that shows keeps its show out of Next up.
#[tokio::test]
async fn a_removed_episode_in_progress_does_not_keep_its_show_out_of_next_up() {
    crate::catalog::scope::as_person(async move {
        let h = harness("hide-in-progress-next-up").await;
        let started = episode("15", "14", 2, 1).id().clone();
        h.progress(h.alice, &started, 300).await;
        h.hide(h.alice, &started).await;
        h.clock.advance(Duration::from_secs(1));
        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
        let home = h.home(h.alice).await;
        assert!(home.continue_watching.is_empty());
        assert_eq!(ids(&home.next_up), ["plex:episode:13"]);
    })
    .await
}

#[tokio::test]
async fn unhide_restores_at_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("unhide").await;
        let id = movie().id().clone();
        h.progress(h.alice, &id, 600).await;
        h.hide(h.alice, &id).await;
        h.watch.unhide(h.alice, &id, None).await.unwrap();
        assert_eq!(
            ids(&h.home(h.alice).await.continue_watching),
            [id.to_string()]
        );
    })
    .await
}

/// PX-52: one counted play of `media_id`, by `who`, with the film's
/// external id.
async fn played_under(h: &Harness, who: Principal, media_id: &MediaId) {
    let external_ids = [spoolframe_types::ExternalId::from(format!(
        "test://{}",
        movie().id().key()
    ))];
    let row = h
        .store
        .open_play(
            who,
            crate::store::plays::NewPlay {
                media_id,
                kind: crate::store::plays::PlayedKind::Movie,
                show_id: None,
                album_id: None,
                artist_id: None,
                external_ids: &external_ids,
                duration_ms: Some(7_020_000),
                endpoint_id: None,
                device_name: None,
                playback_id: None,
                source: None,
                season_id: None,
            },
        )
        .await
        .unwrap();
    let closed = crate::store::plays::PlayUpdate {
        played_ms: 7_000_000,
        counted: true,
        over_http: false,
        close: true,
    };
    h.store.update_play(row, closed).await.unwrap();
}

/// `who`'s play count of `item`, re-linked first as a client's look is.
async fn play_count(h: &Harness, who: Principal, item: Item) -> u32 {
    let mut item = item;
    let found = h.catalog.item(item.id()).await.unwrap();
    h.watch
        .relink(who, item.id(), &found.external_ids)
        .await
        .unwrap();
    h.watch.fill_plays(who, &mut [&mut item]).await.unwrap();
    match item {
        Item::Movie(m) => m.playback.play_count,
        other => panic!("not a film: {other:?}"),
    }
}

/// Plex gave the film a new key: its plays follow it by its external id,
/// as its watch state does.
#[tokio::test]
async fn plays_under_an_old_key_move_to_the_new_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("plays-relink").await;
        played_under(&h, h.alice, &old_key()).await;
        h.catalog.set_old_key(
            &old_key(),
            OldKey::AnotherItem(vec!["test://another-film".into()]),
        );
        assert_eq!(play_count(&h, h.alice, movie()).await, 1);
        assert_eq!(play_count(&h, h.bob, movie()).await, 0);
        let rows = h.store.all_plays(h.alice).await.unwrap();
        assert_eq!(rows[0].media_id, movie().id().clone());
    })
    .await
}

/// The same film in a second library shares its external ids: the copy
/// played is still there, so its plays stay its own.
#[tokio::test]
async fn a_copy_s_plays_stay_with_it() {
    crate::catalog::scope::as_person(async move {
        let h = harness("plays-copy").await;
        played_under(&h, h.alice, movie().id()).await;
        assert_eq!(play_count(&h, h.alice, second_copy()).await, 0);
        assert_eq!(play_count(&h, h.alice, movie()).await, 1);
    })
    .await
}

// Taking a show off Next up (`spoolframe:next-up-remove`).

fn the_show() -> MediaId {
    show().id().clone()
}

/// The show as the paired server [`FED_ORIGIN`] shares it: the same
/// external ids as this server's copy.
fn the_show_s_fed_copy() -> MediaId {
    MediaId::federated(&FED_ORIGIN.parse().unwrap(), &the_show())
}

/// Episode `media_id` of show `show_id`, watched, as a sync or another
/// device writes it: no ids, no position.
fn watched_episode<'a>(media_id: &'a MediaId, show_id: &'a MediaId) -> WatchUpdate<'a> {
    WatchUpdate {
        media_id,
        show_id: Some(show_id),
        external_ids: &[],
        show_ids: &[],
        position_ms: None,
        duration_ms: None,
        watched: true,
        unhide: true,
    }
}

/// Alice finished episode 12, so Next up offers 13.
async fn alice_finished_12(test: &str) -> Harness {
    let h = alice_watched_12(test).await;
    assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    h.clock.advance(Duration::from_secs(2));
    h
}

/// Progress on an episode watched already, in its credits, rewrites its
/// row as watched; so does marking it watched again. Neither is another
/// episode finished: the run stays removed.
#[tokio::test]
async fn a_rewrite_of_a_watched_episode_does_not_end_a_removed_run() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-rewrite").await;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        let twelve = episode("12", "11", 1, 1).id().clone();

        h.clock
            .advance(h.watch.rules().throttle + Duration::from_secs(2));
        // The stand-in probe makes an episode 1309 s long: 1300 s is watched.
        h.progress(h.alice, &twelve, 1300).await;
        assert!(h.state_of(h.alice, &twelve).await.watched);
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
        h.clock.advance(Duration::from_secs(2));
        h.mark(h.alice, &twelve, true).await;

        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
    })
    .await
}

/// An episode finished before the remove but written after it (a Plex
/// sync, an offline device) is not one finished after the remove.
#[tokio::test]
async fn a_watch_dated_before_the_remove_does_not_end_the_run() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-late-write").await;
        let before = h.store.clock().unix_secs() - 1;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        h.clock.advance(Duration::from_secs(2));

        let thirteen = episode("13", "11", 1, 2).id().clone();
        let show = the_show();
        let synced = WatchUpdate {
            unhide: false,
            ..watched_episode(&thirteen, &show)
        };
        h.store
            .save_watch_at(h.alice, synced, before)
            .await
            .unwrap();

        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
    })
    .await
}

/// An episode finished after the remove does end the run: the one after
/// it is offered.
#[tokio::test]
async fn an_episode_finished_after_the_remove_ends_the_run() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-new-run").await;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        h.clock.advance(Duration::from_secs(2));
        h.mark(h.alice, episode("13", "11", 1, 2).id(), true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
    })
    .await
}

/// A block on a paired server's copy of the show keeps this server's
/// copy out too: the person blocked the show, whichever copy they saw.
#[tokio::test]
async fn a_block_on_another_copy_keeps_the_show_out() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-block-copy").await;
        h.watch
            .block_show(h.alice, &the_show_s_fed_copy(), None)
            .await
            .unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
        h.watch
            .unblock_show(h.alice, &the_show_s_fed_copy(), None)
            .await
            .unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// So does a remove on another copy, until an episode is finished after
/// it, on either copy.
#[tokio::test]
async fn a_remove_on_another_copy_takes_the_show_s_run_out() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-hide-copy").await;
        h.watch
            .hide_show(h.alice, &the_show_s_fed_copy(), None)
            .await
            .unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
        h.clock.advance(Duration::from_secs(2));
        h.mark(h.alice, episode("13", "11", 1, 2).id(), true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
    })
    .await
}

/// A block kept under the show's earlier key moves to its key now when
/// an episode of it is saved, as its state would.
#[tokio::test]
async fn a_block_follows_the_show_to_its_new_key() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-relink").await;
        let ids_now = h.catalog.external_ids(&the_show()).await.unwrap();
        h.store
            .block_next_up(h.alice, &"plex:show:9".parse().unwrap(), &ids_now)
            .await
            .unwrap();

        h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;

        let blocked: Vec<MediaId> = h
            .store
            .next_up_blocks(h.alice)
            .await
            .unwrap()
            .into_iter()
            .map(|(show, _)| show)
            .collect();
        assert_eq!(blocked, [the_show()]);
    })
    .await
}

/// Shows kept out leave room: with more shows watched lately than Next
/// up walks, the blocked ones do not crowd out one that is not.
#[tokio::test]
async fn blocked_shows_leave_room_in_next_up() {
    crate::catalog::scope::as_person(async move {
        // Home not read before the rows are made: nothing kept.
        let h = alice_watched_12("next-up-room").await;
        h.clock.advance(Duration::from_secs(2));
        for n in 0..NEXT_UP_SHOWS {
            let show: MediaId = format!("plex:show:{}", 200 + n).parse().unwrap();
            let episode: MediaId = format!("plex:episode:{}", 400 + n).parse().unwrap();
            h.store
                .save_watch(h.alice, watched_episode(&episode, &show))
                .await
                .unwrap();
            h.store.block_next_up(h.alice, &show, &[]).await.unwrap();
        }
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// Alice finished episode 12; Home not read yet, so nothing is kept.
async fn alice_watched_12(test: &str) -> Harness {
    let h = harness(test).await;
    h.mark(h.alice, episode("12", "11", 1, 1).id(), true).await;
    h
}

/// The end of a removed run is for good: the episode that ended it
/// marked unwatched again does not bring the old remove back.
#[tokio::test]
async fn a_run_once_ended_stays_ended() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-ended").await;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        h.clock.advance(Duration::from_secs(2));
        let thirteen = episode("13", "11", 1, 2).id().clone();
        h.mark(h.alice, &thirteen, true).await;
        h.mark(h.alice, &thirteen, false).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// Within one second: an episode finished after the remove ends it; a
/// remove after the finish takes the new run. Order is by the writes.
#[tokio::test]
async fn a_finish_and_a_remove_in_the_same_second_go_by_their_order() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-same-second").await;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        h.mark(h.alice, episode("13", "11", 1, 2).id(), true).await;
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);

        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
    })
    .await
}

/// A block on one copy keeps its ids when another copy is removed and put
/// back: the block still holds the show.
#[tokio::test]
async fn a_block_keeps_its_ids_when_another_copy_is_removed() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-block-ids").await;
        h.watch
            .block_show(h.alice, &the_show_s_fed_copy(), None)
            .await
            .unwrap();
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        h.watch
            .unhide_show(h.alice, &the_show(), None)
            .await
            .unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
    })
    .await
}

/// A block kept under a key Plex gave to another show, whose ids differ,
/// does not hold that show.
#[tokio::test]
async fn a_block_does_not_hold_another_show_under_its_old_key() {
    crate::catalog::scope::as_person(async move {
        let h = alice_watched_12("next-up-key-reused").await;
        h.store
            .block_next_up(h.alice, &the_show(), &["tvdb://elsewhere".into()])
            .await
            .unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// Home asks the catalog nothing more to judge which shows are kept out:
/// a show's ids are the ones kept as its episodes were saved.
#[tokio::test]
async fn home_asks_the_catalog_nothing_to_keep_shows_out() {
    crate::catalog::scope::as_person(async move {
        let h = alice_watched_12("next-up-no-lookups").await;
        h.store
            .block_next_up(
                h.alice,
                &"plex:show:77".parse().unwrap(),
                &["tvdb://77".into()],
            )
            .await
            .unwrap();
        let (episode, show) = (
            "plex:episode:300".parse().unwrap(),
            "plex:show:300".parse().unwrap(),
        );
        let unknown = watched_episode(&episode, &show);
        h.store.save_watch(h.alice, unknown).await.unwrap();
        h.catalog.take_every_call();
        h.home(h.alice).await;
        let asked: Vec<_> = h
            .catalog
            .take_every_call()
            .into_iter()
            .filter(|(method, _)| *method == "external_ids")
            .collect();
        assert_eq!(asked, []);
    })
    .await
}

/// Removing or blocking a show takes its ids from the lookup that found
/// it: one catalog call.
#[tokio::test]
async fn a_remove_looks_the_show_up_once() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-one-lookup").await;
        h.catalog.take_calls(&the_show());
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        assert_eq!(h.catalog.take_calls(&the_show()), ["item"]);
    })
    .await
}

/// The row stays full when the shows kept out outnumber the rows that
/// keep them: one block holding two copies, more shows behind them.
#[tokio::test]
async fn next_up_walks_past_every_show_kept_out() {
    crate::catalog::scope::as_person(async move {
        let h = alice_watched_12("next-up-refill").await;
        h.clock.advance(Duration::from_secs(2));
        let blocked_ids = [spoolframe_types::ExternalId::from("tvdb://blocked")];
        h.store
            .block_next_up(h.alice, &"plex:show:500".parse().unwrap(), &blocked_ids)
            .await
            .unwrap();
        // Newest first: two copies of the blocked show, then shows enough to
        // fill the row but one.
        let mut keys: Vec<(MediaId, MediaId, Vec<spoolframe_types::ExternalId>)> = (0
            ..NEXT_UP_SHOWS - 1)
            .map(|n| {
                (
                    format!("plex:show:{}", 200 + n).parse().unwrap(),
                    format!("plex:episode:{}", 400 + n).parse().unwrap(),
                    Vec::new(),
                )
            })
            .collect();
        keys.push((
            "plex:show:501".parse().unwrap(),
            "plex:episode:601".parse().unwrap(),
            blocked_ids.to_vec(),
        ));
        keys.push((
            "plex:show:500".parse().unwrap(),
            "plex:episode:600".parse().unwrap(),
            blocked_ids.to_vec(),
        ));
        for (show, episode, show_ids) in &keys {
            h.clock.advance(Duration::from_secs(1));
            // Saved with the show's ids, which keeps them as the show's.
            let watched = WatchUpdate {
                show_ids,
                ..watched_episode(episode, show)
            };
            h.store.save_watch(h.alice, watched).await.unwrap();
        }
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:13"]);
    })
    .await
}

/// A walk begun before a show was blocked, and done after, is not kept:
/// the next Home has the block.
#[tokio::test]
async fn a_walk_from_before_a_change_is_not_kept() {
    crate::catalog::scope::as_person(async move {
        let h = alice_watched_12("next-up-stale-walk").await;
        let gate = crate::test_support::Gate::new(3);
        h.catalog.hold(gate.clone());
        let watch = h.watch.clone();
        let alice = h.alice;
        let walking = tokio::spawn(crate::catalog::scope::carry(async move {
            watch.home(alice).await.unwrap()
        }));
        while gate.most() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h.store
            .block_next_up(h.alice, &the_show(), &[])
            .await
            .unwrap();
        h.watch.next_up_changed(h.alice, &the_show(), None);
        walking.await.unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
    })
    .await
}

/// A finish Plex's sync brings in ends a removed run on the next Home,
/// though Home was read since the remove; it is told as shown, not as a
/// state to sync back.
#[tokio::test]
async fn a_finish_pulled_from_plex_ends_the_run_at_once() {
    crate::catalog::scope::as_person(async move {
        let h = alice_finished_12("next-up-pulled").await;
        h.watch.hide_show(h.alice, &the_show(), None).await.unwrap();
        assert_eq!(ids(&h.home(h.alice).await.next_up), Vec::<String>::new());
        let mut told = h.watch.changes();
        h.clock.advance(Duration::from_secs(2));
        let thirteen = episode("13", "11", 1, 2).id().clone();
        let key = thirteen.clone();
        let show = the_show();
        let pulled = WatchUpdate {
            unhide: false,
            ..watched_episode(&key, &show)
        };
        h.store
            .save_watch_at(h.alice, pulled, h.store.clock().unix_secs())
            .await
            .unwrap();
        h.watch.pulled(h.alice, &thirteen);
        assert_eq!(ids(&h.home(h.alice).await.next_up), ["plex:episode:15"]);
        let change = told.try_recv().unwrap();
        assert!(change.shown && !change.written, "{change:?}");
    })
    .await
}

/// A connection without the federation feature is not listed a paired
/// server's show it blocked elsewhere.
#[tokio::test]
async fn a_paired_server_s_block_is_listed_only_to_a_federated_connection() {
    crate::catalog::scope::as_person(async move {
        let h = harness("next-up-list-fed").await;
        h.watch
            .block_show(h.alice, &the_show_s_fed_copy(), None)
            .await
            .unwrap();
        let listed = |federated| {
            let h = &h;
            async move {
                h.watch
                    .blocked_shows(h.alice, federated)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|b| b.id)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(listed(false).await, []);
        assert_eq!(listed(true).await, [the_show_s_fed_copy()]);
    })
    .await
}

/// FD-107: the end of a playback from a paired server, saved home by
/// item as of when the player was there ([`Watch::save_position`]'s
/// `ago`).
mod fd107 {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    impl Harness {
        async fn end(&self, id: &MediaId, at: u64, ago: u64) {
            let as_of = self.watch.as_of(S(ago));
            self.watch
                .save_position(self.alice, id, S(at), as_of, None)
                .await
                .unwrap();
        }
    }

    /// The bug: reports alone leave the tail in the throttle, with no
    /// stop to write it. The end save writes it.
    #[tokio::test]
    async fn the_end_of_a_direct_play_saves_what_the_throttle_held() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-tail").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 175).await;
            h.clock.advance(S(9));
            h.progress(h.alice, &theirs, 184).await;
            let held = title_state_of(&h, h.alice, &theirs).await.position;
            assert_eq!(held, Some(S(175)), "the bug, with reports alone");
            h.end(&theirs, 184, 0).await;
            assert_eq!(
                title_state_of(&h, h.alice, &theirs).await.position,
                Some(S(184))
            );
        })
        .await
    }

    /// A play, dropped with its end stalled; a newer play of the title
    /// (of this server's own copy, on any device); then the end, late.
    async fn late_end_after_a_newer_play(name: &str, ago: u64) -> Option<Duration> {
        let h = harness(name).await;
        let theirs = fed_copy().id().clone();
        let own = movie().id().clone();
        h.progress(h.alice, &theirs, 175).await;
        h.clock.advance(S(9));
        h.progress(h.alice, &theirs, 184).await;
        // Its end stalls. A minute on, the film plays elsewhere.
        h.clock.advance(S(60));
        h.progress(h.alice, &own, 600).await;
        h.clock.advance(S(30));
        h.end(&theirs, 184, ago).await;
        h.state_of(h.alice, &own).await.position
    }

    /// What the age is for: the same late end with none is written now,
    /// over the newer play.
    #[tokio::test]
    async fn a_late_end_with_no_age_writes_over_a_newer_play() {
        crate::catalog::scope::as_person(async move {
            let naive = late_end_after_a_newer_play("fd107-naive", 0).await;
            assert_eq!(naive, Some(S(184)));
        })
        .await
    }

    #[tokio::test]
    async fn a_late_end_never_writes_over_a_newer_play() {
        crate::catalog::scope::as_person(async move {
            let aged = late_end_after_a_newer_play("fd107-aged", 90).await;
            assert_eq!(aged, Some(S(600)));
        })
        .await
    }

    /// A newer play's report that the throttle only holds is newer than a
    /// late end all the same: nothing in the store says so. It is written
    /// in the end's place, not dropped with the throttle's entry.
    #[tokio::test]
    async fn a_late_end_never_writes_over_a_newer_report_the_throttle_holds() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-newer-held").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 100).await;
            // The player stops at 184 s here; its end stalls.
            h.clock.advance(S(2));
            // Another device plays on, within the throttle.
            h.clock.advance(S(3));
            h.progress(h.alice, &theirs, 500).await;
            h.clock.advance(S(2));
            h.end(&theirs, 184, 5).await;
            let after_end = title_state_of(&h, h.alice, &theirs).await.position;
            h.watch.stopped(h.alice, &theirs, None).await.unwrap();
            let after_stop = title_state_of(&h, h.alice, &theirs).await.position;
            assert_eq!((after_end, after_stop), (Some(S(500)), Some(S(500))));
        })
        .await
    }

    /// The held report written in a late end's place is written as of
    /// when it came, not now: a mark made after it stays.
    #[tokio::test]
    async fn a_held_report_written_for_a_late_end_never_undoes_a_mark_since() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-held-mark").await;
            let id = movie().id().clone();
            h.progress(h.alice, &id, 100).await;
            h.clock.advance(S(3));
            h.progress(h.alice, &id, 500).await;
            h.clock.advance(S(2));
            h.mark(h.alice, &id, true).await;
            h.clock.advance(S(2));
            h.end(&id, 184, 6).await;
            let state = h.state_of(h.alice, &id).await;
            assert_eq!((state.watched, state.position), (true, None));
        })
        .await
    }

    /// Nor does it put back a card removed after it came.
    #[tokio::test]
    async fn a_held_report_written_for_a_late_end_keeps_a_card_removed_since() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-held-hide").await;
            let id = movie().id().clone();
            h.progress(h.alice, &id, 100).await;
            h.clock.advance(S(3));
            h.progress(h.alice, &id, 500).await;
            h.clock.advance(S(2));
            h.watch.hide(h.alice, &id, None).await.unwrap();
            h.clock.advance(S(2));
            h.end(&id, 184, 6).await;
            let home = h.watch.home_as(h.alice, false).await.unwrap();
            assert_eq!(ids(&home.continue_watching), Vec::<String>::new());
            assert_eq!(h.state_of(h.alice, &id).await.position, Some(S(500)));
        })
        .await
    }

    /// The held report is the throttle's until it is written: a late end
    /// that fails (the item is in a library now hidden from the person)
    /// leaves it for a stop.
    #[tokio::test]
    async fn a_late_end_that_fails_leaves_the_held_report_for_a_stop() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-held-kept").await;
            let id = movie().id().clone();
            h.progress(h.alice, &id, 100).await;
            h.clock.advance(S(3));
            h.progress(h.alice, &id, 500).await;
            h.clock.advance(S(2));
            let hidden = spoolframe_types::LibraryId::new(Namespace::Plex, "9").unwrap();
            h.catalog.move_to(&id, hidden.clone());
            let as_of = h.watch.as_of(S(4));
            let save = h.watch.save_position(h.alice, &id, S(184), as_of, None);
            assert!(
                crate::catalog::scope::within([hidden].into(), save)
                    .await
                    .is_err()
            );
            h.watch.stopped(h.alice, &id, None).await.unwrap();
            assert_eq!(h.state_of(h.alice, &id).await.position, Some(S(500)));
        })
        .await
    }

    /// A write whose title's rows keep changing under it fails, to be
    /// asked again: it is not answered as made, nor as older than what is
    /// there. One that finds them still after a few reads is made.
    #[tokio::test]
    async fn a_mark_whose_rows_keep_moving_fails_and_is_not_made() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-busy").await;
            let id = movie().id().clone();
            *h.watch.moves.lock() = TITLE_TRIES + 1;
            let failed = h.watch.mark(h.alice, &id, true, None).await;
            let unmade = !h.state_of(h.alice, &id).await.watched;
            *h.watch.moves.lock() = TITLE_TRIES;
            let made = h.watch.mark(h.alice, &id, true, None).await;
            assert!(
                matches!(failed, Err(WatchError::Busy(_))) && unmade && made.is_ok(),
                "{failed:?} {unmade} {made:?}"
            );
            assert!(h.state_of(h.alice, &id).await.watched);
        })
        .await
    }

    /// The play's own last report, held, came after the player got to
    /// where it stopped (it was sent a moment later): the end as of then
    /// writes it, the same place, rather than lose the tail.
    #[tokio::test]
    async fn an_end_older_than_its_own_held_report_writes_that_report() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-own-held").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 175).await;
            h.clock.advance(S(9));
            h.progress(h.alice, &theirs, 184).await;
            h.clock.advance(S(1));
            h.end(&theirs, 184, 3).await;
            assert_eq!(
                title_state_of(&h, h.alice, &theirs).await.position,
                Some(S(184))
            );
        })
        .await
    }

    /// A card removed from Continue watching after the player stopped is
    /// not put back by that play's late end; one removed before it is.
    #[tokio::test]
    async fn a_late_end_keeps_a_card_removed_since_out_of_continue_watching() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-hide").await;
            let id = movie().id().clone();
            h.progress(h.alice, &id, 175).await;
            h.clock.advance(S(10));
            h.watch.hide(h.alice, &id, None).await.unwrap();
            h.clock.advance(S(10));
            h.end(&id, 184, 15).await;
            let kept = h.watch.home_as(h.alice, false).await.unwrap();
            h.end(&id, 190, 5).await;
            let back = h.watch.home_as(h.alice, false).await.unwrap();
            assert_eq!(
                (ids(&kept.continue_watching), ids(&back.continue_watching)),
                (Vec::<String>::new(), vec![id.to_string()])
            );
        })
        .await
    }

    /// The time a save is as of is fixed when its request comes: a mark
    /// made while it waits its turn is newer than it.
    #[tokio::test]
    async fn a_mark_made_while_a_save_waits_its_turn_is_newer_than_it() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-receipt").await;
            let id = movie().id().clone();
            h.progress(h.alice, &id, 175).await;
            h.clock.advance(S(10));
            let as_of = h.watch.as_of(S(2));
            h.clock.advance(S(5));
            h.mark(h.alice, &id, true).await;
            h.clock.advance(S(5));
            h.watch
                .save_position(h.alice, &id, S(184), as_of, None)
                .await
                .unwrap();
            assert!(h.state_of(h.alice, &id).await.watched);
        })
        .await
    }

    /// The age is bounded, and counted in milliseconds.
    #[tokio::test]
    async fn an_absurd_age_is_the_oldest_save_s() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-cap").await;
            let now = h.watch.store.now_ms();
            let oldest = i64::try_from(OLDEST_SAVE.as_millis()).unwrap();
            assert_eq!(
                (
                    h.watch.as_of(Duration::ZERO),
                    h.watch.as_of(Duration::from_millis(1_500)),
                    h.watch.as_of(Duration::MAX),
                ),
                (None, Some(now - 1_500), Some(now - oldest))
            );
        })
        .await
    }

    /// Refused, it leaves the newer play's throttle alone: the report it
    /// holds is still its stop's to write.
    #[tokio::test]
    async fn a_late_end_refused_keeps_the_newer_play_s_held_report() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-held").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 175).await;
            h.clock.advance(S(60));
            h.progress(h.alice, &theirs, 600).await;
            h.clock.advance(S(5));
            h.progress(h.alice, &theirs, 605).await;
            h.end(&theirs, 184, 65).await;
            h.watch.stopped(h.alice, &theirs, None).await.unwrap();
            assert_eq!(
                title_state_of(&h, h.alice, &theirs).await.position,
                Some(S(605))
            );
        })
        .await
    }

    /// A mark since is newer state too, and the store judges it after a
    /// restart as before one (nothing is kept in memory).
    #[tokio::test]
    async fn a_late_end_never_undoes_a_mark() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-mark").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 175).await;
            h.clock.advance(S(60));
            h.mark(h.alice, &theirs, true).await;
            h.clock.advance(S(30));
            h.end(&theirs, 184, 90).await;
            let state = title_state_of(&h, h.alice, &theirs).await;
            assert_eq!((state.watched, state.position), (true, None));
        })
        .await
    }

    /// The play's own report in the same second as its end does not
    /// refuse it, and a play that never reported is saved.
    #[tokio::test]
    async fn an_end_in_the_second_of_its_own_report_and_a_first_one_are_saved() {
        crate::catalog::scope::as_person(async move {
            let h = harness("fd107-tie").await;
            let theirs = fed_copy().id().clone();
            h.progress(h.alice, &theirs, 175).await;
            h.clock.advance(S(2));
            h.end(&theirs, 1200, 2).await;
            assert_eq!(
                title_state_of(&h, h.alice, &theirs).await.position,
                Some(S(1200))
            );
            let never = episode("12", "11", 1, 1).id().clone();
            h.progress(h.alice, &movie().id().clone(), 1).await;
            h.end(&never, 300, 40).await;
            assert_eq!(h.state_of(h.alice, &never).await.position, Some(S(300)));
        })
        .await
    }
}
