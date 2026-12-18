//! A seek in a direct playback, read by the SDK's `MediaReader` from a
//! real server over real QUIC, on a link shaped as the field's LAN: netem
//! on loopback, in a network namespace of its own, at 80 Mbit/s with a
//! 5 ms round trip.
//!
//! The reader's own tests run on a simulated link, which measured only
//! the first read after a jump. On the Streamer the second read in the
//! same block waited 250 ms to over a second, where it had taken 10-20
//! ms: these measure both, through every layer the app's reads go.

use crate::support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use spoolframe_client_sdk::reader::{BLOCK, MediaReader, Spawn, Tuning};
use spoolframe_client_sdk::{MemoryStorage, PlaybackOptions};
use spoolframe_protocol::Selection;
use support::{TestServer, movie};

/// The field's LAN: 80 Mbit/s, 2.5 ms each way.
const LAN: &str = "tc qdisc add dev lo root netem delay 2500us rate 80mbit limit 10000";
/// A 256 KiB read, as the app's source asks for.
const READ: u64 = 256 << 10;
/// The file: ten blocks.
const BLOCKS: u64 = 10;
/// A 29 Mbit/s remux (Banshee's): RESUME_AHEAD of it is 14.5 MB, and
/// a block 2.3 s.
const BITRATE: f64 = 29e6;
/// A 4.5 Mbit/s film (Meadowland's): a block is 15 s.
const FILM_BITRATE: f64 = 4.5e6;
/// What the player reads as fast as it comes after a seek, before it
/// reads at playback pace: its queues' worth.
const PREFILL: Duration = Duration::from_secs(2);
/// Longer than any run of reads here takes: then the watchdog flushes
/// the reader, and a read that hung fails, saying so.
const WATCHDOG: Duration = Duration::from_secs(60);

/// A server with the file, and a reader of it through the SDK.
struct OnTheLan {
    server: TestServer,
    client: spoolframe_client_sdk::Client,
    playback: spoolframe_client_sdk::ManagedPlayback,
    reader: Arc<MediaReader>,
    file: Arc<Vec<u8>>,
}

impl OnTheLan {
    async fn start(test: &str, tuning: Tuning) -> Self {
        Self::start_at(test, tuning, BITRATE).await
    }

    /// [`Self::start`], for a file of `bitrate` bits a second.
    async fn start_at(test: &str, tuning: Tuning, bitrate: f64) -> Self {
        let server = TestServer::start(test).await;
        server
            .add_user("alice", "correct horse", Some("Alice"))
            .await;
        let size = BLOCKS * BLOCK;
        // 80 MiB, made and written off the runtime's threads.
        let path = server.media.clone();
        let file = tokio::task::spawn_blocking(move || {
            let mut state = 0x2545_F491_4F6C_DD1Du64;
            let bytes: Vec<u8> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            Arc::new(bytes)
        })
        .await
        .unwrap();
        let client = crate::sdk::client_on(&server, &Arc::new(MemoryStorage::default())).await;
        let alice = client
            .sign_in(
                &spoolframe_client_sdk::parse_server_key(&server.server.id().to_string()).unwrap(),
                "alice",
                "correct horse",
                false,
            )
            .await
            .unwrap();
        let playback = alice
            .open_playback(
                movie().id(),
                Some(Selection::default()),
                PlaybackOptions::default(),
            )
            .await
            .unwrap();
        let runtime = tokio::runtime::Handle::current();
        let spawn: Spawn = Arc::new(move |fetch| {
            runtime.spawn(fetch);
        });
        let length = Duration::from_secs_f64(size as f64 * 8.0 / bitrate);
        let reader = Arc::new(MediaReader::with_tuning(
            playback.clone(),
            spawn,
            Some(length),
            tuning,
        ));
        Self {
            server,
            client,
            playback,
            reader,
            file,
        }
    }

    /// `reads` reads of 256 KiB in order from `from`, each checked
    /// against the file, and how long each took. A read still waiting
    /// after [`WATCHDOG`] is flushed, and fails the test.
    async fn read(&self, from: u64, reads: u64) -> Vec<Duration> {
        self.play(from, reads, None).await
    }

    /// [`Self::read`], at the pace of playing `pace` (prefill, and bytes
    /// a second) when given: the first `prefill` bytes as fast as they
    /// come, then each read when playback gets to it.
    async fn play(&self, from: u64, reads: u64, pace: Option<(u64, f64)>) -> Vec<Duration> {
        let (reader, file) = (self.reader.clone(), self.file.clone());
        let watchdog = tokio::spawn({
            let reader = reader.clone();
            async move {
                tokio::time::sleep(WATCHDOG).await;
                reader.set_flushing(true);
            }
        });
        let took = tokio::task::spawn_blocking(move || {
            let began = Instant::now();
            (0..reads)
                .map(|k| {
                    let at = from + k * READ;
                    if let Some((prefill, rate)) = pace {
                        let played = (k * READ).saturating_sub(prefill) as f64 / rate;
                        let due = began + Duration::from_secs_f64(played);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    let started = Instant::now();
                    let bytes = reader.read(at, READ).unwrap_or_else(|e| {
                        panic!("the read at {at} failed after {:?}: {e}", started.elapsed())
                    });
                    let took = started.elapsed();
                    assert!(
                        bytes[..] == file[at as usize..(at + READ) as usize],
                        "the bytes at {at} are not the file's"
                    );
                    took
                })
                .collect()
        })
        .await;
        watchdog.abort();
        took.unwrap()
    }

    /// Waits, up to 10 s, until two fetches are in flight: the place
    /// playing, read up to `playhead`, has its read-ahead on the link to
    /// seek away from. They overlap only near the end of a fetch: a test
    /// descheduled across that can miss it, and says so rather than fail
    /// a healthy reader. A reader whose read-ahead never started fails:
    /// nothing past the playing block is ever ready, and the test, seeing
    /// no overlap, passed without seeking.
    async fn seek_away_ready(&self, playhead: u64) -> bool {
        let block_end = (playhead / BLOCK + 1) * BLOCK;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.reader.status().in_flight < 2 {
            if Instant::now() >= deadline {
                let ready = self.reader.status().ready_bytes;
                assert!(
                    playhead + ready > block_end,
                    "no read-ahead past {block_end} ever started: {ready} bytes ready from {playhead}"
                );
                eprintln!("skipped: no read-ahead in flight to seek away from");
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        true
    }

    async fn stop(self) {
        drop(self.reader);
        self.playback.close().await.unwrap();
        self.client.close().await;
        self.server.stop().await;
    }
}

/// How long each read took, in order: the first at the old place, then
/// the reads from a jump back, each the 256 KiB after the last.
struct Seek {
    before: Vec<Duration>,
    after: Vec<Duration>,
}

/// Plays from block 6, then seeks back into block 2, 2 MiB in.
async fn seek_on_the_lan(test: &str) -> Option<Seek> {
    // Two blocks ahead (the least there is), so block 2 is far from 6
    // in a file of ten: a jump, as a seek in a film is.
    let tuning = Tuning {
        target_ahead: Duration::from_secs(4),
        ..Tuning::default()
    };
    let lan = OnTheLan::start(test, tuning).await;
    // Playing at block 6: its read-ahead is on the link when the seek
    // comes, as in the field.
    let before = lan.read(6 * BLOCK, 8).await;
    // Block 6 nearly here, and its read-ahead in flight with it.
    if !lan.seek_away_ready(6 * BLOCK + 8 * READ).await {
        lan.stop().await;
        return None;
    }
    let after = lan.read(2 * BLOCK + (2 << 20) + 4_321, 8).await;
    eprintln!("before the seek: {before:?}\nafter the seek: {after:?}");
    lan.stop().await;
    Some(Seek { before, after })
}

/// The second 256 KiB after a seek waits for its own bytes, not for an
/// underrun's RESUME_AHEAD: 14.5 MB of this file is 1.5 s of the link.
/// A bound no loaded machine misses (it was over 2 s); the goals are
/// measured below.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_read_after_a_seek_waits_only_for_its_bytes() {
    let test = "the_second_read_after_a_seek_waits_only_for_its_bytes";
    if !support::private_netns_with(module_path!(), test, LAN) {
        return;
    }
    let Some(seek) = seek_on_the_lan("direct-seek-second").await else {
        return;
    };
    assert!(!seek.before.is_empty());
    assert!(seek.after[1] < Duration::from_secs(1), "{:?}", seek.after);
}

/// The goals on the LAN: the first 256 KiB after a seek within 150 ms,
/// the ones after it at about the link's rate. 80 Mbit/s carries 256 KiB
/// in 26 ms, 27.5 with its headers: the middle one within 30 ms, the
/// slowest within 40 (one in a few runs took 30-36 ms). Wall-clock: run
/// by hand, `--run-ignored only`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn a_seek_on_the_lan_meets_its_goals() {
    let test = "a_seek_on_the_lan_meets_its_goals";
    if !support::private_netns_with(module_path!(), test, LAN) {
        return;
    }
    let Some(seek) = seek_on_the_lan("direct-seek-goals").await else {
        return;
    };
    assert!(
        seek.after[0] < Duration::from_millis(150),
        "{:?}",
        seek.after
    );
    let mut later = seek.after[1..].to_vec();
    later.sort_unstable();
    let middle = later[later.len() / 2];
    let slowest = later[later.len() - 1];
    assert!(
        middle < Duration::from_millis(30) && slowest < Duration::from_millis(40),
        "{:?}",
        seek.after
    );
}

/// Reading the file in order keeps the LAN full, with the reader's own
/// tuning: the file's bits a second from the first read to the last, so
/// nothing is fetched before the clock starts. Netem's 80 Mbit/s counts
/// the packets' headers and the acknowledgements too: the reader before
/// the change that added this read 67.8-68.5 Mbit/s of file, after it
/// 65.6-70.4. Seconds of link: run by hand, `--run-ignored only`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn reading_in_order_fills_the_lan() {
    let test = "reading_in_order_fills_the_lan";
    if !support::private_netns_with(module_path!(), test, LAN) {
        return;
    }
    let lan = OnTheLan::start("direct-in-order", Tuning::default()).await;
    let started = Instant::now();
    lan.read(0, BLOCKS * BLOCK / READ).await;
    let rate = (BLOCKS * BLOCK) as f64 * 8.0 / started.elapsed().as_secs_f64();
    eprintln!("in order on the LAN: {:.1} Mbit/s", rate / 1e6);
    lan.stop().await;
    assert!(rate >= 0.75 * 80e6, "{rate}");
}

/// How long the reads that crossed into a new block waited, after a seek
/// 6 MiB into block 2 of a `bitrate` file: the player reads [`PREFILL`]
/// as fast as it comes, then at playback pace, across the next two
/// block boundaries. With the default tuning, from playing at block 6
/// with its read-ahead in flight.
async fn crossings_after_a_seek(test: &str, bitrate: f64) -> Option<Vec<Duration>> {
    let lan = OnTheLan::start_at(test, Tuning::default(), bitrate).await;
    lan.read(6 * BLOCK, 8).await;
    if !lan.seek_away_ready(6 * BLOCK + 8 * READ).await {
        lan.stop().await;
        return None;
    }
    let from = 2 * BLOCK + (6 << 20) + 4_321;
    let reads = (4 * BLOCK - from) / READ + 2;
    let rate = bitrate / 8.0;
    let prefill = (rate * PREFILL.as_secs_f64()) as u64;
    let took = lan.play(from, reads, Some((prefill, rate))).await;
    // The read that holds a block's first byte, for blocks 3 and 4.
    let crossings: Vec<Duration> = [3 * BLOCK, 4 * BLOCK]
        .iter()
        .map(|boundary| took[((boundary - from) / READ) as usize])
        .collect();
    eprintln!("{bitrate} bit/s, after the seek: {took:?}\ncrossings: {crossings:?}");
    lan.stop().await;
    Some(crossings)
}

/// After a seek in a 29 Mbit/s file, the reads that cross into the next
/// blocks find them arriving. They waited a second and more: the first
/// was taken for an underrun, and waited for RESUME_AHEAD (14.5 MB) with
/// the read-ahead just started. A bound no loaded machine misses; the
/// goal is measured below.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_crossing_into_the_next_block_after_a_seek_finds_it_arriving() {
    let test = "a_read_crossing_into_the_next_block_after_a_seek_finds_it_arriving";
    if !support::private_netns_with(module_path!(), test, LAN) {
        return;
    }
    let Some(crossings) = crossings_after_a_seek("direct-seek-crossing", BITRATE).await else {
        return;
    };
    assert!(
        crossings
            .iter()
            .all(|took| *took < Duration::from_millis(500)),
        "{crossings:?}"
    );
}

/// The goal: each crossing within about 100 ms of an 80 Mbit/s link, for
/// a 29 and a 4.5 Mbit/s file. Wall-clock, and 15 s of playback for the
/// film: run by hand, `--run-ignored only`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn crossings_after_a_seek_meet_their_goal() {
    let test = "crossings_after_a_seek_meet_their_goal";
    if !support::private_netns_with(module_path!(), test, LAN) {
        return;
    }
    for (name, bitrate) in [
        ("direct-crossing-29", BITRATE),
        ("direct-crossing-4", FILM_BITRATE),
    ] {
        let Some(crossings) = crossings_after_a_seek(name, bitrate).await else {
            return;
        };
        assert!(
            crossings
                .iter()
                .all(|took| *took < Duration::from_millis(120)),
            "{bitrate}: {crossings:?}"
        );
    }
}
