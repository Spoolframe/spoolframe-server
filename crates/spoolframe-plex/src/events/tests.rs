//! The events of `fixtures/`, read and followed. Each fixture is a
//! recording's structure with every title, id and uuid replaced; its
//! header says which parts were not seen live.

use super::*;
use crate::KeptItems;
use crate::changes::TagKind;
use spoolframe_types::{
    Album, Episode, Item, MediaId, MediaKind, MergeFacts, Namespace, PlaybackState, Season,
};

const ADD: &str = include_str!("fixtures/add.sse");
const EDIT: &str = include_str!("fixtures/edit.sse");
const DELETE: &str = include_str!("fixtures/delete.sse");
const SCAN: &str = include_str!("fixtures/scan.sse");
const QUIET: &str = include_str!("fixtures/quiet.sse");
const SCAN_EPISODES: &str = include_str!("fixtures/scan-episodes.sse");

/// A fixture's events, its `#` header left out.
fn frames(fixture: &str) -> Vec<Frame> {
    let body: String = fixture
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    Frames::default().push(body.as_bytes()).unwrap()
}

/// The tags each of a fixture's events changes, on server `plex`.
fn followed(fixture: &str) -> Vec<Vec<Tag>> {
    let mut follower = Follower::new("plex");
    frames(fixture)
        .iter()
        .map(|frame| follower.follow(&read(frame).expect("every fixture event parses"), None))
        .collect()
}

fn all(fixture: &str) -> Vec<Tag> {
    followed(fixture).into_iter().flatten().collect()
}

#[test]
fn a_frame_split_across_chunks_waits_for_its_end() {
    let mut frames = Frames::default();
    assert!(frames.push(b"event: ping\r\nda").unwrap().is_empty());
    assert!(frames.push(b"ta: {}\r\n").unwrap().is_empty());
    assert_eq!(
        frames
            .push(b"\r\n: a comment\n\nevent: timeline\ndata: 1\n\n")
            .unwrap(),
        [
            Frame {
                event: "ping".into(),
                data: "{}".into()
            },
            Frame {
                event: "timeline".into(),
                data: "1".into()
            }
        ]
    );
}

/// A line or an event past [`MOST_BYTES`] is refused, whether it comes
/// whole or a chunk at a time, rather than buffered without end.
#[test]
fn a_line_or_an_event_past_the_cap_is_refused() {
    let chunk = vec![b'x'; 64 << 10];
    let mut frames = Frames::default();
    let mut refused = false;
    for _ in 0..=(MOST_BYTES / chunk.len()) {
        if frames.push(&chunk).is_err() {
            refused = true;
            break;
        }
    }
    assert!(refused, "a line with no end was buffered whole");
    let mut frames = Frames::default();
    let line = format!("data: {}\n", "y".repeat(1 << 10));
    let mut refused = false;
    for _ in 0..=(MOST_BYTES >> 10) {
        if frames.push(line.as_bytes()).is_err() {
            refused = true;
            break;
        }
    }
    assert!(refused, "an event with no end was buffered whole");
    assert!(Frames::default().push(line.as_bytes()).is_ok());
}

#[test]
fn every_recorded_kind_is_named_and_the_quiet_ones_change_nothing() {
    let kinds: Vec<EventKind> = frames(QUIET)
        .iter()
        .map(|f| EventKind::of(&f.event))
        .collect();
    assert!(!kinds.contains(&EventKind::Other), "{kinds:?}");
    assert!(all(QUIET).is_empty());
    assert_eq!(EventKind::of("somethingNew"), EventKind::Other);
}

#[test]
fn an_edit_changes_the_item_and_its_section_and_no_other() {
    let tags = all(EDIT);
    assert!(tags.contains(&Tag::item("plex", "1001")));
    assert!(tags.contains(&Tag::section("plex", "2")));
    assert!(
        !tags
            .iter()
            .any(|t| matches!(t, Tag::Item { key, .. } if key != "1001"))
    );
    assert!(
        !tags
            .iter()
            .any(|t| matches!(t, Tag::Section { key, .. } if key != "2"))
    );
}

/// The film's done event came after its section's scan ended: it changes
/// recently added and its section itself. The extras (section -1) do
/// not count.
#[test]
fn an_add_changes_the_item_its_section_and_recently_added() {
    let tags = all(ADD);
    for tag in [
        Tag::item("plex", "1001"),
        Tag::section("plex", "2"),
        Tag::Recent,
        Tag::People,
    ] {
        assert!(tags.contains(&tag), "{tag:?} not in {tags:?}");
    }
    assert!(!tags.contains(&Tag::item("plex", "1002")), "an extra");
}

#[test]
fn a_delete_changes_the_item_what_is_under_it_and_above_it() {
    let tags = all(DELETE);
    for tag in [
        Tag::item("plex", "2003"),
        Tag::children("plex", "2003"),
        Tag::children("plex", "2002"),
        Tag::children("plex", "2001"),
        Tag::section("plex", "3"),
        Tag::Recent,
        Tag::People,
    ] {
        assert!(tags.contains(&tag), "{tag:?} not in {tags:?}");
    }
}

/// A scan's items change as they come; the section, recently added and
/// people change once, as the scan ends.
#[test]
fn a_scan_changes_each_list_once_at_its_end() {
    let each = followed(SCAN);
    let lists = [Tag::section("plex", "3"), Tag::Recent, Tag::People];
    let (last, before) = each.split_last().unwrap();
    for tag in &lists {
        assert!(last.contains(tag), "{tag:?} not at the end");
        assert!(
            !before.iter().flatten().any(|t| t == tag),
            "{tag:?} before the end"
        );
    }
    for episode in ["2004", "2005", "2006"] {
        assert!(
            before
                .iter()
                .flatten()
                .any(|t| *t == Tag::item("plex", episode))
        );
    }
    assert!(
        before
            .iter()
            .flatten()
            .any(|t| *t == Tag::children("plex", "2002"))
    );
}

/// A scan that finds nothing changes nothing, its section neither:
/// production Plex rescans each section every 20 to 45 minutes.
#[test]
fn an_idle_scan_changes_nothing() {
    let quiet: String = SCAN
        .split("\n\n")
        .filter(|frame| !frame.contains("\"state\":5"))
        .map(|frame| format!("{frame}\n\n"))
        .collect();
    assert_eq!(all(&quiet), []);
}

/// A reconnect changes its server, and what the scans it followed held
/// back: their `ended` may have come while it was down.
#[test]
fn a_reconnect_changes_its_server_and_what_its_scans_held_and_forgets_them() {
    let mut follower = Follower::new("cabin");
    let frames = frames(SCAN);
    for frame in &frames[..3] {
        follower.follow(&read(frame).unwrap(), None);
    }
    let tags = follower.connected();
    for tag in [
        Tag::server("cabin"),
        Tag::section("cabin", "3"),
        Tag::Recent,
        Tag::People,
    ] {
        assert!(tags.contains(&tag), "{tag:?} not in {tags:?}");
    }
    assert!(
        follower.connected() == [Tag::server("cabin")],
        "kept a scan"
    );
    // The scan it followed is gone: an item done now changes its lists
    // at once.
    let done = follower.follow(&read(&frames[3]).unwrap(), None);
    assert!(done.contains(&Tag::section("cabin", "3")), "{done:?}");
}

/// A timeline entry of section `section` for item `item` of Plex type
/// `kind`, done, with no parent named: as production Plex sends them.
fn orphan(section: u32, item: u32, kind: i64) -> Notice {
    read(&Frame {
        event: "timeline".into(),
        data: format!(
            r#"{{"TimelineEntry":{{"identifier":"{LIBRARY}","sectionID":"{section}","itemID":"{item}","type":{kind},"state":5}}}}"#
        ),
    })
    .unwrap()
}

/// The scan fixture's start and first update: a scan of section 3 under
/// way.
fn scanning(follower: &mut Follower, now: Instant) {
    for frame in &frames(SCAN)[..2] {
        follower.follow_at(&read(frame).unwrap(), now, None);
    }
}

fn id(kind: MediaKind, key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, kind, key).unwrap()
}

/// Items kept of server `plex`: episode 2004 of season 2002 of show
/// 2001, that season, and album 3002 of artist 3001.
fn kept() -> KeptItems {
    let kept = KeptItems::default();
    let episode = Item::Episode(Episode {
        id: id(MediaKind::Episode, "2004"),
        show_id: id(MediaKind::Show, "2001"),
        show_title: None,
        season_id: id(MediaKind::Season, "2002"),
        season: 1,
        episode: 4,
        title: "Episode".into(),
        summary: None,
        content_rating: None,
        year: None,
        air_date: None,
        duration: None,
        cast: Vec::new(),
        merge: MergeFacts::default(),
        artwork: Vec::new(),
        playback: PlaybackState::default(),
    });
    let season = Item::Season(Season {
        id: id(MediaKind::Season, "2002"),
        show_id: id(MediaKind::Show, "2001"),
        show_title: None,
        season: 1,
        title: "Season 1".into(),
        artwork: Vec::new(),
    });
    let album = Item::Album(Album {
        id: id(MediaKind::Album, "3002"),
        artist_id: id(MediaKind::Artist, "3001"),
        artist_name: None,
        title: "Album".into(),
        year: None,
        track_count: None,
        merge: MergeFacts::default(),
        artwork: Vec::new(),
    });
    for item in [episode, season, album] {
        kept.keep(kept.began(), None, &item);
    }
    kept
}

/// Production Plex names no parent: a kept episode's, season's or
/// album's are looked up, and what is under them changes. Its section
/// waits for the scan's end, as a film's does.
#[test]
fn a_kept_item_s_event_changes_what_is_under_its_parents_and_not_its_section() {
    let kept = kept();
    for (item, kind, parents) in [
        (2004, EPISODE, &["2002", "2001"][..]),
        (2002, SEASON, &["2001"][..]),
        (3002, ALBUM, &["3001"][..]),
    ] {
        let mut follower = Follower::new("plex");
        let now = Instant::now();
        scanning(&mut follower, now);
        let tags = follower.follow_at(&orphan(3, item, kind), now, Some(&kept));
        for parent in parents {
            assert!(
                tags.contains(&Tag::children("plex", parent)),
                "type {kind}: {tags:?}"
            );
        }
        assert!(tags.contains(&Tag::item("plex", &item.to_string())));
        assert!(
            tags.iter().all(|t| t.kind() != TagKind::Section),
            "type {kind}: {tags:?}"
        );
    }
}

/// An episode, season, track or album not kept, whose parents are not
/// known, changes its section at once, even in a scan. Recently added
/// and people still wait for the scan's end.
#[test]
fn an_unkept_item_under_a_show_or_artist_changes_its_section_at_once() {
    let kept = kept();
    for kind in CHILD_TYPES {
        let mut follower = Follower::new("plex");
        let now = Instant::now();
        scanning(&mut follower, now);
        let tags = follower.follow_at(&orphan(3, 9999, kind), now, Some(&kept));
        assert!(
            tags.contains(&Tag::section("plex", "3")),
            "type {kind}: {tags:?}"
        );
        assert!(!tags.contains(&Tag::Recent), "type {kind}: {tags:?}");
        assert!(!tags.contains(&Tag::People), "type {kind}: {tags:?}");
    }
}

/// A film done in a scan still leaves its section to the scan's end.
#[test]
fn a_film_in_a_scan_leaves_its_section_to_the_end() {
    let mut follower = Follower::new("plex");
    let now = Instant::now();
    scanning(&mut follower, now);
    let tags = follower.follow_at(&orphan(3, 1001, 1), now, None);
    assert_eq!(tags, [Tag::item("plex", "1001")]);
}

/// A scan whose `ended` never comes changes what it held back once it
/// said nothing for [`SCAN_LOST_AFTER`], at the next event (a ping comes
/// every ten seconds).
#[test]
fn a_scan_silent_too_long_changes_what_it_held() {
    let mut follower = Follower::new("plex");
    let now = Instant::now();
    scanning(&mut follower, now);
    follower.follow_at(&orphan(3, 1001, 1), now, None);
    let ping = Notice::Other(EventKind::Ping);
    let within = now + SCAN_LOST_AFTER - Duration::from_secs(1);
    assert!(follower.follow_at(&ping, within, None).is_empty());
    let lost = follower.follow_at(&ping, now + SCAN_LOST_AFTER, None);
    for tag in [Tag::section("plex", "3"), Tag::Recent, Tag::People] {
        assert!(lost.contains(&tag), "{tag:?} not in {lost:?}");
    }
    // Let go: its section's next item changes the lists at once.
    let after = follower.follow_at(&orphan(3, 1002, 1), now + SCAN_LOST_AFTER, None);
    assert!(after.contains(&Tag::Recent), "{after:?}");
}

/// A burst of one server's items past [`FOLD_AFTER`], across its
/// sections, changes the server once as it passes, not a tag per item
/// nor the server per item: each change of the server drops all its
/// caches. Items past it change the server once more as the burst ends,
/// at the next event (a ping comes every ten seconds).
#[test]
fn a_burst_of_one_server_s_items_changes_the_server_once() {
    let mut follower = Follower::new("plex");
    let now = Instant::now();
    let mut items = 0;
    let mut servers = 0;
    for item in 0..(FOLD_AFTER as u32 + 50) {
        let section = 3 + item % 2;
        let tags = follower.follow_at(&orphan(section, 10_000 + item, 1), now, None);
        items += tags.iter().filter(|t| t.kind() == TagKind::Item).count();
        servers += tags.iter().filter(|t| t.kind() == TagKind::Server).count();
    }
    assert_eq!(items, FOLD_AFTER);
    assert_eq!(servers, 1);
    let ping = Notice::Other(EventKind::Ping);
    let within = now + BURST - Duration::from_secs(1);
    assert!(follower.follow_at(&ping, within, None).is_empty());
    let ended = follower.follow_at(&ping, now + BURST, None);
    assert_eq!(ended, [Tag::server("plex")], "what came past the fold");
    // A burst later, items count again.
    let later = follower.follow_at(&orphan(3, 1, 1), now + BURST, None);
    assert!(later.contains(&Tag::item("plex", "1")), "{later:?}");
    assert!(!later.contains(&Tag::server("plex")), "{later:?}");
}

/// A burst past [`FOLD_AFTER`] that passes it alone owes nothing as it
/// ends: the server changed as it passed.
#[test]
fn a_burst_that_ends_at_the_fold_owes_nothing() {
    let mut follower = Follower::new("plex");
    let now = Instant::now();
    for item in 0..=(FOLD_AFTER as u32) {
        follower.follow_at(&orphan(3, 10_000 + item, 1), now, None);
    }
    let ping = Notice::Other(EventKind::Ping);
    assert!(follower.follow_at(&ping, now + BURST, None).is_empty());
}

/// In a scan, a burst past [`FOLD_AFTER`] changes nothing more until the
/// scan ends; then its server, once, with what the scan held.
#[test]
fn a_burst_in_a_scan_changes_its_server_once_as_the_scan_ends() {
    let mut follower = Follower::new("plex");
    let now = Instant::now();
    scanning(&mut follower, now);
    for item in 0..(FOLD_AFTER as u32 + 50) {
        let tags = follower.follow_at(&orphan(3, 10_000 + item, 1), now, None);
        assert!(
            tags.iter().all(|t| t.kind() == TagKind::Item),
            "item {item}: {tags:?}"
        );
    }
    let ping = Notice::Other(EventKind::Ping);
    assert!(follower.follow_at(&ping, now + BURST, None).is_empty());
    let end = frames(SCAN).pop().unwrap();
    let ended = follower.follow_at(&read(&end).unwrap(), now + BURST, None);
    assert_eq!(
        ended.iter().filter(|t| **t == Tag::server("plex")).count(),
        1,
        "{ended:?}"
    );
    assert!(ended.contains(&Tag::section("plex", "3")), "{ended:?}");
}

/// Production Plex names no episode's parents: a scan's new episodes,
/// never read, are left for the listener to look up, and change no list
/// before the scan ends; a follower that looks nothing up changes their
/// section instead.
#[test]
fn a_real_scan_s_new_episodes_are_looked_up_and_change_no_list_before_its_end() {
    let mut follower = Follower::looking_up("plex");
    let each: Vec<Vec<Tag>> = frames(SCAN_EPISODES)
        .iter()
        .map(|frame| follower.follow(&read(frame).unwrap(), None))
        .collect();
    let (last, before) = each.split_last().unwrap();
    assert!(
        before.iter().flatten().all(|t| t.kind() == TagKind::Item),
        "{before:?}"
    );
    assert!(last.contains(&Tag::section("plex", "3")), "{last:?}");
    let orphans: Vec<String> = follower
        .take_orphans()
        .into_iter()
        .map(|o| o.item)
        .collect();
    assert_eq!(orphans, ["2004", "2005", "2006"]);
    assert!(follower.take_orphans().is_empty(), "taken once");
    let mut asks_nobody = Follower::new("plex");
    let tags: Vec<Tag> = frames(SCAN_EPISODES)[..3]
        .iter()
        .flat_map(|frame| asks_nobody.follow(&read(frame).unwrap(), None))
        .collect();
    assert!(tags.contains(&Tag::section("plex", "3")), "{tags:?}");
    assert!(asks_nobody.take_orphans().is_empty());
}

/// Past [`FOLD_AFTER`], an orphan is not looked up: its server covers
/// what is above it.
#[test]
fn an_orphan_past_the_fold_is_not_looked_up() {
    let mut follower = Follower::looking_up("plex");
    let now = Instant::now();
    for item in 0..(FOLD_AFTER as u32 + 50) {
        follower.follow_at(&orphan(3, 10_000 + item, EPISODE), now, None);
    }
    assert_eq!(follower.take_orphans().len(), FOLD_AFTER);
}

#[test]
fn only_library_entries_of_a_section_count() {
    let entry = |identifier: &str, section: &str| Frame {
        event: "timeline".into(),
        data: format!(
            r#"{{"TimelineEntry":[{{"identifier":"{identifier}","sectionID":{section},"itemID":7,"state":5}}]}}"#
        ),
    };
    let tags = |frame: Frame| Follower::new("plex").follow(&read(&frame).unwrap(), None);
    assert!(tags(entry("com.plexapp.plugins.other", "2")).is_empty());
    assert!(tags(entry(LIBRARY, "-1")).is_empty());
    let numbered = tags(entry(LIBRARY, "2"));
    assert!(numbered.contains(&Tag::item("plex", "7")), "{numbered:?}");
}

#[test]
fn an_event_that_does_not_parse_is_an_error_naming_only_its_kind() {
    let bad = Frame {
        event: "timeline".into(),
        data: r#"{"TimelineEntry":{"itemID":"Secret Title"}}"#.into(),
    };
    let e = read(&bad).unwrap_err();
    assert_eq!(e.kind, "timeline");
    let activity = Frame {
        event: "activity".into(),
        data: "not json".into(),
    };
    assert!(read(&activity).is_err());
}
