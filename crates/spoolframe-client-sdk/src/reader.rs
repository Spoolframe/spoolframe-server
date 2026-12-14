//! Random access to a playback's file over the session's range reads.
//!
//! GStreamer asks for many small reads (a few KiB, often out of order while
//! it probes the container) on its streaming thread, and wants the bytes
//! back on that thread. The server serves at most 16 MiB a read, with a
//! network round trip each. So the reader fetches whole blocks and keeps a
//! time's worth of them ahead of the playhead. A read blocks its caller
//! until its bytes arrive, which is fine on a streaming thread and never
//! happens on the main thread. A block is read as it arrives: a read is
//! answered once its own bytes are here, not the whole block, so the
//! first read after a seek waits a round trip and its own bytes, not
//! 8 MiB.
//!
//! A read far from where reading was (a seek, a probe of the container)
//! is a jump. It gives up the fetches far from where it lands, so its
//! block does not share the link with the read-ahead of a place
//! playback left. The fetch a read waits for starts just before the
//! read, not at its block's start ([`BEFORE_READ`]), and the read-ahead
//! from a jump starts once its fetch is nearly here ([`LAST_STRETCH`]).
//!
//! How far ahead is a matter of time, not bytes: the file's size over its
//! length gives its bitrate, and the reader aims for [`TARGET_AHEAD`] of
//! playback, within a memory cap. When steady playback catches up with the
//! fetching anyway (a slow link), the read reports buffering and waits
//! until [`RESUME_AHEAD`] is ready again, so playback resumes smoothly
//! instead of stuttering block by block.

use parking_lot::{Condvar, Mutex, MutexGuard};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{ManagedPlayback, PlaybackQuality, SdkError as BackendError, WeakPlayback};
use spoolframe_protocol::playback::LINK_SHARE;
use spoolframe_protocol::{MAX_READ, PlaybackPlan};
use std::{future::Future, pin::Pin};
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How much one fetch reads. Half the server's limit, so a fetch is quick
/// to arrive after a seek.
pub const BLOCK: u64 = 8 * 1024 * 1024;
const _: () = assert!(BLOCK <= MAX_READ);
/// The most a read makes room for before its bytes arrive: two blocks.
const FIRST_CAPACITY: usize = 2 * BLOCK as usize;
/// How much playback the reader keeps fetched ahead of the playhead.
pub const TARGET_AHEAD: Duration = Duration::from_secs(20);
/// After an underrun, how much must be ready before playback goes on.
pub const RESUME_AHEAD: Duration = Duration::from_secs(4);
/// The most memory the read-ahead may take, whatever the bitrate.
pub const MAX_AHEAD_BYTES: u64 = 256 * 1024 * 1024;
/// Read-ahead without a known length: four blocks.
const UNKNOWN_AHEAD_BLOCKS: u64 = 4;
/// Blocks kept behind the playhead, for small seeks back.
const BEHIND: u64 = 2;
/// Read-ahead fetches in flight at once. A block a read waits for is
/// fetched at once on top of these (see `Shared::demand`).
pub const MAX_IN_FLIGHT: usize = 4;
/// Of those, the most for the place a resume will seek to: the demuxer
/// reads the header and the index first, and they must not queue behind
/// the middle of the file.
const EXPECT_IN_FLIGHT: usize = 2;
/// How far before a read the fetch it waits for starts, when it starts
/// one: a demuxer's reads after a seek go on from there, and some go a
/// little back (an MP4's audio before its keyframe). Fetched from its
/// block's start, a seek 5 MiB into a block waited for those 5 MiB
/// first: 660 ms of an 80 Mbit/s LAN. A read before where its block's
/// fetch started fetches only the block's head, up to there, and joins
/// it to the rest ([`State::heads`]).
const BEFORE_READ: usize = 256 * 1024;
/// How much of a jump's fetch is still to come when the read-ahead from
/// it starts. Until then the reads after the seek have the link to
/// themselves: sharing it with three read-ahead fetches from 512 KiB in,
/// each 256 KiB read after a seek took 85-115 ms of an 80 Mbit/s LAN,
/// which carries it in 26. Started this much before the end, the next
/// block is on its way by the time reading gets there.
const LAST_STRETCH: usize = 512 * 1024;
/// What a fetch's start is rounded down to: a body's piece.
const FETCH_ALIGN: usize = 64 * 1024;
/// How long a read after a jump waits for its own bytes before it is
/// an underrun all the same: it reports buffering, and a link too slow
/// for the file is found out.
const FILL_STALL: Duration = Duration::from_secs(1);
/// How often a waiting read reports progress while buffering.
const REPORT_EVERY: Duration = Duration::from_millis(250);
/// How long an underrun goes on before the reader asks whether the link
/// can carry the file at all: a short one is a swing.
pub const LIMIT_AFTER: Duration = Duration::from_secs(3);

/// How hard the reader works the link. The defaults,
/// [`MAX_IN_FLIGHT`] and [`TARGET_AHEAD`], suit the LAN and most of the
/// Internet. A link with a long round trip carries more with more reads
/// in flight, each a block; one that swings needs more ahead. An app
/// that lets its user change them passes them to
/// [`MediaReader::with_tuning`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// Read-ahead fetches in flight at once, at least 1.
    pub in_flight: usize,
    /// How much playback is kept fetched ahead of the playhead.
    pub target_ahead: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            in_flight: MAX_IN_FLIGHT,
            target_ahead: TARGET_AHEAD,
        }
    }
}

/// Runs a fetch somewhere it can await the network: the app passes its
/// tokio runtime, tests a thread.
pub type Spawn = Arc<dyn Fn(BoxFuture<'static, ()>) + Send + Sync>;

/// Why a read returned no bytes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// The reader was told to stop waiting (a seek or a stop).
    #[error("flushing")]
    Flushing,
    #[error(transparent)]
    Backend(#[from] BackendError),
}

/// How the read-ahead is doing, for the player's diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    /// Bytes ready from the playhead on, without a gap.
    pub ready_bytes: u64,
    /// The same as playback time, when the bitrate is known.
    pub ready: Option<Duration>,
    /// What the reader aims for.
    pub target: Option<Duration>,
    pub in_flight: usize,
    /// The link's recent rate, bytes per second: what every fetch in
    /// flight carried together over the time any was.
    pub throughput: Option<f64>,
}

/// Blocks to keep fetched ahead: `target` of playback at the file's
/// average bitrate, at least two blocks, at most the memory cap.
pub fn ahead_blocks(size: u64, length: Option<Duration>, target: Duration) -> u64 {
    let Some(length) = length.filter(|l| !l.is_zero()) else {
        return UNKNOWN_AHEAD_BLOCKS;
    };
    let bytes_per_second = size as f64 / length.as_secs_f64();
    let bytes = (bytes_per_second * target.as_secs_f64()) as u64;
    bytes.clamp(2 * BLOCK, MAX_AHEAD_BYTES).div_ceil(BLOCK)
}

/// Where `at` probably is in a file of `size` bytes lasting `length`: its
/// share of the bytes, less a block for the keyframe before it and the
/// bitrate's swings. A guess to read ahead from, not a seek.
pub fn guess_offset(size: u64, length: Duration, at: Duration) -> u64 {
    if length.is_zero() {
        return 0;
    }
    let share = (at.as_secs_f64() / length.as_secs_f64()).clamp(0.0, 1.0);
    ((size as f64 * share) as u64).saturating_sub(BLOCK)
}

/// Whether waiting for block `index` means steady playback outran the
/// fetching (the block next to the last one read), rather than a jump: a
/// seek, or GStreamer probing the container. Only an underrun waits for
/// [`RESUME_AHEAD`]; a jump waits only for its block.
pub fn is_underrun(last: Option<u64>, index: u64) -> bool {
    last.is_some_and(|last| index == last || index == last + 1)
}

/// What the `spoolframe://` source reads: a file by range (direct play,
/// [`MediaReader`]) or an encode as it grows (converted,
/// [`crate::progressive::ProgressiveReader`]).
pub trait ByteSource: Send + Sync {
    /// Up to `length` bytes from `offset`; none at the end. Blocks until
    /// the bytes are here, calling `buffering` with a percentage while it
    /// waits through an underrun, and with 100 when it is over.
    fn read_reporting(
        &self,
        offset: u64,
        length: u64,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>, ReadError>;

    /// Makes waiting reads return [`ReadError::Flushing`] until called
    /// with `false`. GStreamer's unlock and unlock_stop.
    fn set_flushing(&self, flushing: bool);

    /// The size in bytes when it is known and fixed; the source is then
    /// seekable in bytes.
    fn size(&self) -> Option<u64>;

    /// How far ahead the reader is, for the diagnostics.
    fn status(&self) -> Status;
}

impl ByteSource for MediaReader {
    fn read_reporting(
        &self,
        offset: u64,
        length: u64,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>, ReadError> {
        MediaReader::read_reporting(self, offset, length, buffering)
    }

    fn set_flushing(&self, flushing: bool) {
        MediaReader::set_flushing(self, flushing)
    }

    fn size(&self) -> Option<u64> {
        Some(MediaReader::size(self))
    }

    fn status(&self) -> Status {
        MediaReader::status(self)
    }
}

pub struct MediaReader {
    shared: Arc<Shared>,
    /// The playback, held for as long as the reader is.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "held, not read: it keeps the playback")
    )]
    playback: ManagedPlayback,
}

struct Shared {
    /// Not kept: the fetches and the limit it spawns run on after the
    /// reader is dropped, and a playback they held never ended. The app
    /// dropped it, and the server heard neither its last position nor its
    /// stop, while a stall's re-plan started it again (0.21.2). Each use
    /// upgrades it.
    playback: WeakPlayback,
    /// Set as the reader is dropped: an open still on the link is given
    /// up, and with it the playback it held.
    dropped: tokio::sync::watch::Sender<bool>,
    /// The playback's generation it reads: bytes read once it moved on are
    /// another plan's, and are refused ([`crate::SdkError::Replanned`]).
    generation: u64,
    /// The server's link meter: how fast direct reads arrive.
    meter: Option<Arc<crate::LinkMeter>>,
    size: u64,
    /// Bytes per second of playback, when the length is known.
    bitrate: Option<f64>,
    tuning: Tuning,
    ahead: u64,
    spawn: Spawn,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    /// Blocks fetched, each from its fetch's start to its end.
    blocks: HashMap<u64, Arc<Block>>,
    /// The fetches in flight, by block.
    pending: HashMap<u64, Fetch>,
    /// Fetches in flight of a block's head: the bytes before where its
    /// fetch started, for a read before it. They end where that fetch
    /// started, and are joined to it, or to the block it brought; the
    /// bytes already here are kept.
    heads: HashMap<u64, Fetch>,
    /// The next [`Fetch::id`].
    next_fetch: u64,
    /// Reads waiting on each block: a jump never gives up their fetches.
    waiting: HashMap<u64, usize>,
    /// A jump's block whose fetch the read-ahead waits for, until no more
    /// than [`LAST_STRETCH`] of it is still to come, so the read-ahead
    /// does not share the link with the reads after the jump; in the
    /// fill after it ([`Shared::filling`]), each block of the read-ahead
    /// in turn.
    holding: Option<u64>,
    /// Where the latest jump's read started. The reads after it, from
    /// [`BEFORE_READ`] before it, through the block after its own and on
    /// to [`RESUME_AHEAD`] of playback past it, fill the player's buffer
    /// after a seek: they wait for their own bytes, not for an
    /// underrun's, for up to [`FILL_STALL`]. Past that, a read waiting
    /// is an underrun as ever.
    jumped_at: Option<u64>,
    /// When that jump came: how much of what was read since it playback
    /// can have taken ([`Shared::ahead_of_playback`]).
    jumped_when: Option<Instant>,
    /// The link's measured rate when that jump came ([`crate::LinkMeter`]),
    /// over the fetches the read-ahead had in flight before it: what a
    /// read in its fill judges the link by. Not the meter's reading in
    /// the fill, where it counts one fetch alone: on Wi-Fi that read
    /// under the file's rate on a link carrying 1.5 times it.
    jump_rate: Option<f64>,
    /// The latest read is in that fill ([`Shared::in_fill`]): the
    /// read-ahead comes one block at a time. A read that stalls into an
    /// underrun ends it, so the buffer refills with every fetch slot.
    filling: bool,
    failed: HashMap<u64, BackendError>,
    flushing: bool,
    /// Where the last read ended, and its block.
    playhead: u64,
    last_block: Option<u64>,
    /// The block the latest read asked for, from when it asked: where the
    /// read-ahead a fetch's end queues goes on from. A seek's read late in
    /// its block waits a while, and a fetch ending meanwhile queued the
    /// read-ahead it had just given up from [`State::last_block`].
    reading: Option<u64>,
    /// Where reading is expected to go next (a resume), held against
    /// eviction until a read reaches it; see [`MediaReader::expect`].
    expected: Option<u64>,
    /// An average of recent fetch throughput, bytes per second: each
    /// fetch's own, for a backend with no link meter.
    throughput: Option<f64>,
    /// The reader was dropped: fetches still running start no more.
    stopped: bool,
    /// A stall made the reader ask for a plan the link can carry.
    limit_asked: bool,
}

/// A block's bytes from `base` to its end: all of it, but for a fetch a
/// read waited for, which started just before the read.
struct Block {
    base: usize,
    bytes: Vec<u8>,
}

/// A read's bytes, found under the lock ([`Shared::here`]).
enum Here {
    /// Of a fetched block's bytes, copied out once the lock is dropped.
    Block(Arc<Block>, std::ops::Range<usize>),
    /// Of a block still arriving: this many, copied under the lock.
    Copied(usize),
}

impl Here {
    /// Appends the bytes to `out`, if not done already; how many.
    fn append_to(self, out: &mut Vec<u8>) -> usize {
        match self {
            Here::Block(block, range) => {
                out.extend_from_slice(&block.bytes[range.clone()]);
                range.len()
            }
            Here::Copied(n) => n,
        }
    }
}

/// One block's fetch in flight.
struct Fetch {
    /// Tells this fetch from a later one of the same block: a fetch
    /// given up writes nothing more, and never ends its successor.
    id: u64,
    /// Ends the fetch, its body dropped: the server stops sending it.
    cancel: Arc<tokio::sync::Notify>,
    /// Where in the block the fetch starts.
    base: usize,
    /// How many bytes it brings from `base`: to the block's end, or for
    /// a head, to where the block's fetch started.
    want: usize,
    /// What has arrived, from `base`: a read inside it is answered
    /// before the rest is here.
    arrived: Vec<u8>,
}

impl Fetch {
    /// No more than [`LAST_STRETCH`] of it is still to come.
    fn nearly_here(&self) -> bool {
        self.arrived.len() + LAST_STRETCH >= self.want
    }

    /// Where in the block what it brings ends.
    fn end(&self) -> usize {
        self.base + self.want
    }

    /// Whether bytes `range` of its block have arrived.
    fn has(&self, range: &std::ops::Range<usize>) -> bool {
        self.base <= range.start && self.base + self.arrived.len() >= range.end
    }
}

impl State {
    /// Fetch `id` of block `index`, while it is still in flight: not given
    /// up by a jump or a dropped reader, nor followed by another.
    fn fetch_mut(&mut self, index: u64, id: u64) -> Option<&mut Fetch> {
        let head = self.heads.get(&index).is_some_and(|fetch| fetch.id == id);
        let fetches = if head {
            &mut self.heads
        } else {
            &mut self.pending
        };
        fetches.get_mut(&index).filter(|fetch| fetch.id == id)
    }

    /// Where block `index` is fetched, or being fetched, from.
    fn base(&self, index: u64) -> Option<usize> {
        match self.blocks.get(&index) {
            Some(block) => Some(block.base),
            None => self.pending.get(&index).map(|fetch| fetch.base),
        }
    }

    /// Fetches in flight, heads too.
    fn in_flight(&self) -> usize {
        self.pending.len() + self.heads.len()
    }
}

impl Drop for MediaReader {
    /// Gives up the fetches in flight, their bodies dropped: the reader a
    /// seek or a re-plan replaced pulls no more blocks no one will read.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.stopped = true;
        state.holding = None;
        let heads = std::mem::take(&mut state.heads);
        for (_, fetch) in state.pending.drain().chain(heads) {
            fetch.cancel.notify_one();
        }
        drop(state);
        self.shared.dropped.send_replace(true);
        self.shared.changed.notify_all();
    }
}

impl MediaReader {
    /// A range reader for a direct playback. Its owner keeps the selected
    /// tracks and replaces expired handles for all readers and controls.
    /// With the item's `length` read-ahead is a time; without, a few blocks.
    pub fn new(playback: ManagedPlayback, spawn: Spawn, length: Option<Duration>) -> Self {
        Self::with_tuning(playback, spawn, length, Tuning::default())
    }

    /// [`MediaReader::new`] for the playback as it was in `generation`
    /// ([`ManagedPlayback::generation`]), as its player was given it:
    /// [`crate::SdkError::Replanned`] if it has moved on since, rather
    /// than a reader of the new plan's bytes for a player of the old.
    pub fn for_generation(
        playback: ManagedPlayback,
        spawn: Spawn,
        length: Option<Duration>,
        generation: u64,
    ) -> Result<Self, BackendError> {
        let size = playback.snapshot_at(generation)?.size;
        Ok(Self::of(
            playback,
            size,
            generation,
            spawn,
            length,
            Tuning::default(),
        ))
    }

    /// [`MediaReader::new`], working the link as `tuning` says.
    pub fn with_tuning(
        playback: ManagedPlayback,
        spawn: Spawn,
        length: Option<Duration>,
        tuning: Tuning,
    ) -> Self {
        let (now, generation) = playback.snapshot_with_generation();
        Self::of(playback, now.size, generation, spawn, length, tuning)
    }

    /// A reader of a file of `size` bytes, the playback's in `generation`.
    fn of(
        playback: ManagedPlayback,
        size: u64,
        generation: u64,
        spawn: Spawn,
        length: Option<Duration>,
        tuning: Tuning,
    ) -> Self {
        let tuning = Tuning {
            in_flight: tuning.in_flight.max(1),
            ..tuning
        };
        let length = length.filter(|l| !l.is_zero());
        MediaReader {
            shared: Arc::new(Shared {
                meter: playback.link_meter(),
                generation,
                playback: playback.downgrade(),
                dropped: tokio::sync::watch::Sender::new(false),
                size,
                // None for a size of 0 too: a rate of 0 made status()'s
                // seconds NaN, and Duration panics on NaN.
                bitrate: length
                    .map(|l| size as f64 / l.as_secs_f64())
                    .filter(|rate| *rate > 0.0),
                tuning,
                ahead: ahead_blocks(size, length, tuning.target_ahead),
                spawn,
                state: Mutex::new(State {
                    blocks: HashMap::new(),
                    pending: HashMap::new(),
                    heads: HashMap::new(),
                    next_fetch: 0,
                    waiting: HashMap::new(),
                    holding: None,
                    jumped_at: None,
                    jumped_when: None,
                    jump_rate: None,
                    filling: false,
                    failed: HashMap::new(),
                    flushing: false,
                    playhead: 0,
                    last_block: None,
                    reading: None,
                    expected: None,
                    throughput: None,
                    stopped: false,
                    limit_asked: false,
                }),
                changed: Condvar::new(),
            }),
            playback,
        }
    }

    /// The file's size in bytes.
    pub fn size(&self) -> u64 {
        self.shared.size
    }

    /// Up to `length` bytes from `offset`; fewer only at the end of the
    /// file, none past it. Blocks until the bytes are here.
    pub fn read(&self, offset: u64, length: u64) -> Result<Vec<u8>, ReadError> {
        self.read_reporting(offset, length, &mut |_| {})
    }

    /// [`MediaReader::read`], calling `buffering` with a percentage while
    /// it waits through an underrun, and with 100 when it is over.
    pub fn read_reporting(
        &self,
        offset: u64,
        length: u64,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<Vec<u8>, ReadError> {
        if self.shared.stale() {
            return Err(BackendError::Replanned.into());
        }
        let end = offset.saturating_add(length).min(self.shared.size);
        // A range no buffer here can hold (past 4 GiB on a 32-bit
        // device, an armv7 TV) is refused, as asked, before anything is
        // fetched. Room is made for two blocks at first, not for the
        // whole range: a player asking for gigabytes at once gets them as
        // they come.
        let wanted = usize::try_from(end.saturating_sub(offset)).map_err(|_| {
            BackendError::InvalidInput(format!(
                "a read of {} bytes at once is more than this device can hold",
                end - offset
            ))
        })?;
        let mut bytes = Vec::with_capacity(wanted.min(FIRST_CAPACITY));
        let mut at = offset;
        while at < end {
            let index = at / BLOCK;
            let start = (at - index * BLOCK) as usize;
            let stop = (end - index * BLOCK).min(BLOCK) as usize;
            // Room made as the bytes come, and asked for: a range larger
            // than memory fails the read, not the process.
            bytes.try_reserve(stop - start).map_err(|_| {
                BackendError::InvalidInput(format!(
                    "no memory for a read of {wanted} bytes at once"
                ))
            })?;
            let waited = Instant::now();
            let read = self.block(index, start..stop, &mut bytes, buffering)?;
            let waited = waited.elapsed();
            if waited > std::time::Duration::from_millis(20) {
                tracing::debug!(
                    offset = at,
                    index,
                    ms = waited.as_millis() as u64,
                    "read waited for its block"
                );
            }
            if read == 0 {
                // The server sent less than the file's size promised.
                return Err(BackendError::Protocol(format!(
                    "short read at {at} of {} bytes",
                    self.shared.size
                ))
                .into());
            }
            at += read as u64;
        }
        // Planned again while the bytes were on the link: they may be the
        // new plan's, at this one's offsets.
        if self.shared.stale() {
            return Err(BackendError::Replanned.into());
        }
        let mut state = self.shared.lock();
        state.playhead = at;
        let last = at.saturating_sub(1) / BLOCK;
        state.last_block = Some(last);
        // Reading reached the expected place: ordinary read-ahead from here.
        if let Some(expected) = state.expected
            && self.shared.near(expected, last)
        {
            state.expected = None;
        }
        Ok(bytes)
    }

    /// Makes waiting reads return [`ReadError::Flushing`] until called with
    /// `false`. GStreamer's unlock and unlock_stop.
    pub fn set_flushing(&self, flushing: bool) {
        self.shared.lock().flushing = flushing;
        self.shared.changed.notify_all();
    }

    /// How far ahead the reader is.
    pub fn status(&self) -> Status {
        let state = self.shared.lock();
        let ready_bytes = self.shared.ready_from(&state, state.playhead);
        Status {
            ready_bytes,
            ready: self
                .shared
                .bitrate
                .map(|rate| Duration::from_secs_f64(ready_bytes as f64 / rate)),
            target: self.shared.bitrate.map(|_| self.shared.tuning.target_ahead),
            in_flight: state.in_flight(),
            throughput: self
                .shared
                .meter
                .as_ref()
                .and_then(|meter| meter.rate(Instant::now()))
                .or(state.throughput),
        }
    }

    /// Bytes `range` of block `index`, appended to `out`, fetched now if
    /// needed, with the read-ahead after it queued: as soon as they have
    /// arrived, the rest of the block still on its way. How many: fewer
    /// only where the block ended short. Through an underrun, waits until
    /// enough is ready to go on.
    fn block(
        &self,
        index: u64,
        range: std::ops::Range<usize>,
        out: &mut Vec<u8>,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<usize, ReadError> {
        *self.shared.lock().waiting.entry(index).or_default() += 1;
        let read = self.wait_for(index, range, out, buffering);
        let mut state = self.shared.lock();
        if let Some(waiting) = state.waiting.get_mut(&index) {
            *waiting -= 1;
            if *waiting == 0 {
                state.waiting.remove(&index);
            }
        }
        read
    }

    /// [`Self::block`], the read counted in [`State::waiting`].
    fn wait_for(
        &self,
        index: u64,
        range: std::ops::Range<usize>,
        out: &mut Vec<u8>,
        buffering: &mut dyn FnMut(u8),
    ) -> Result<usize, ReadError> {
        let shared = &self.shared;
        let mut state = shared.lock();
        shared.evict(&mut state, index);
        let here = Shared::has(&state, index, range.clone());
        // Where the read starts: what is ready ahead of playback is
        // counted from here, not from bytes of its block already read.
        let from = index * BLOCK + range.start as u64;
        // A far read is a jump even with its bytes here (the demuxer
        // going back to the header): the reads after it fill the player's
        // buffer as well. Only one that waits gives fetches up. A read
        // back from where reading was, near as it is, is a seek too, not
        // playback outrunning the fetching.
        let far = !shared.near_reading(&state, index);
        if far && !here {
            shared.jump(shared, &mut state, index, range.start);
        } else if far {
            // The hold is the place reading left's: kept, every top-up from
            // here waited for that block.
            state.holding = None;
        }
        if far || from + (BEFORE_READ as u64) < state.playhead {
            state.jumped_at = Some(from);
            state.jumped_when = Some(Instant::now());
            state.jump_rate = shared
                .meter
                .as_ref()
                .and_then(|meter| meter.rate(Instant::now()));
        }
        state.reading = Some(index);
        // Reads just after a jump fill the player's buffer as the bytes
        // arrive: waiting on them as an underrun, the second read after a
        // seek waited for RESUME_AHEAD of playback, not its own 256 KiB.
        // So does the first read of the block after the jump's: its fetch
        // starts once the jump's is nearly here (LAST_STRETCH), and the
        // player, filling its queues, gets there a moment later. As an
        // underrun it waited 1-1.1 s for RESUME_AHEAD of a 29 Mbit/s file.
        let filling = state
            .jumped_at
            .is_some_and(|jumped| shared.in_fill(jumped, from));
        state.filling = filling;
        // Out of the fill, nothing holds the read-ahead: a hold kept from
        // it (a block still arriving when reading got past the fill) made
        // every top-up through the underrun after it return at once.
        if !filling {
            state.holding = None;
        }
        shared.demand(shared, &mut state, index, range.start);
        shared.top_up(shared, &mut state, index);
        // Past the fill, a read the player's loader makes seconds ahead of
        // playback waits as a fill read does: for its own bytes, until its
        // deadline. Taken for an underrun, the loader after a seek (reading
        // as fast as the bytes came, 3.5 s of a 29 Mbit/s remux ahead)
        // waited 1.4-1.7 s for RESUME_AHEAD at its first wait past the fill.
        let patient = filling || shared.ahead_of_playback(&state, from);
        let mut underrun = !here && !patient && is_underrun(state.last_block, index);
        let resume_bytes = shared.resume_bytes(from);
        // The last percentage reported and when: each piece that lands
        // wakes this read, and GStreamer posts a message for each report.
        let mut reported: Option<(u8, Instant)> = None;
        let stalled = Instant::now();
        loop {
            // Leaving early still ends a buffering this read started:
            // GstPlay pauses under 100 and plays again only at 100.
            let early = if state.flushing {
                Some(ReadError::Flushing)
            } else if shared.stale() {
                Some(BackendError::Replanned.into())
            } else {
                state.failed.remove(&index).map(ReadError::from)
            };
            if let Some(error) = early {
                drop(state);
                if reported.is_some() {
                    buffering(100);
                }
                return Err(error);
            }
            // Its bytes may have gone between two waits (evicted, or
            // failed and fetched again by another read from further in):
            // fetched again here, or only their head, on every pass.
            let gone = state.base(index).is_none();
            shared.demand(shared, &mut state, index, range.start);
            if gone {
                shared.top_up(shared, &mut state, index);
            }
            // Bytes that are here are read, whatever the wait: judged
            // first, a fill read whose bytes landed past its deadline
            // became an underrun and waited for RESUME_AHEAD (1.1-2 s of
            // a 29 Mbit/s remux on Wi-Fi, where they took 300 ms).
            if Shared::has(&state, index, range.clone())
                && (!underrun || shared.ready_from(&state, from) >= resume_bytes)
            {
                let here = Shared::here(&state, index, range, out);
                drop(state);
                if reported.is_some() {
                    buffering(100);
                }
                return Ok(here.append_to(out));
            }
            // A read in the fill that waits FILL_STALL, or REPORT_EVERY on a
            // link measured too slow for the file before the jump, is an
            // underrun all the same: buffering is reported, and the link
            // judged. Short waits read after read (700 ms each on a 3 Mbit/s
            // link for a 4.5 Mbit/s film) hid a slow link through the end
            // of the file. The fill ends with it: one block at a time, the
            // refill ran at one fetch's rate, and a plan the link could
            // carry was asked for on that rate.
            let stall_after = if shared.too_slow(state.jump_rate) {
                REPORT_EVERY
            } else {
                FILL_STALL
            };
            if patient && !underrun && stalled.elapsed() >= stall_after {
                underrun = true;
                state.jumped_at = None;
                state.jumped_when = None;
                state.filling = false;
                state.holding = None;
                shared.top_up(shared, &mut state, index);
            }
            if underrun && stalled.elapsed() >= LIMIT_AFTER {
                shared.limit_if_too_slow(shared, &mut state);
            }
            if underrun {
                // A read-ahead block that failed is fetched again here:
                // the underrun waits for a run of blocks, and nothing else
                // would restart one (a flaky link stalled at N% for good).
                shared.top_up(shared, &mut state, index);
                let ready = shared.ready_from(&state, from);
                let percent = (ready * 100 / resume_bytes).min(99) as u8;
                let due = reported
                    .is_none_or(|(last, at)| last != percent || at.elapsed() >= REPORT_EVERY);
                if due {
                    // Reported without the lock: GStreamer handles a
                    // posted message on this thread, and fetches must not
                    // wait on it.
                    drop(state);
                    buffering(percent);
                    reported = Some((percent, Instant::now()));
                    state = shared.lock();
                }
            }
            // In the fill, waits until its deadline, counted from the
            // read's start: waiting REPORT_EVERY from each piece that woke
            // it, a piece at 200 ms put the report off to 450 ms, and the
            // bytes, here at 320, went without one.
            let wait = if patient && !underrun {
                stall_after
                    .saturating_sub(stalled.elapsed())
                    .clamp(Duration::from_millis(1), REPORT_EVERY)
            } else {
                REPORT_EVERY
            };
            shared.changed.wait_for(&mut state, wait);
        }
    }

    /// Starts reading ahead from `offset` before anything asks for it, and
    /// keeps what arrives until a read gets there. For a resume: the
    /// demuxer reads the header and index first, then seeks, and by then
    /// the blocks around the resume point are on their way or here.
    pub fn expect(&self, offset: u64) {
        let index = offset.min(self.shared.size.saturating_sub(1)) / BLOCK;
        let mut state = self.shared.lock();
        state.expected = Some(index);
        self.shared.top_up_to(
            &self.shared.clone(),
            &mut state,
            index,
            self.shared.expect_in_flight(),
            false,
        );
    }

    /// Starts fetches up to the in-flight limit, nearest first; for tests
    /// and for the player to warm up before playing.
    pub fn prefetch(&self, offset: u64) {
        let mut state = self.shared.lock();
        self.shared
            .top_up(&self.shared.clone(), &mut state, offset / BLOCK);
    }
}

impl Shared {
    /// The playback moved on from the generation this reads.
    fn stale(&self) -> bool {
        self.playback()
            .is_none_or(|playback| playback.generation() != self.generation)
    }

    /// The playback, while its owner or the reader holds it.
    fn playback(&self) -> Option<ManagedPlayback> {
        self.playback.upgrade()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    /// Fetch slots a resume's place may take: [`EXPECT_IN_FLIGHT`], or
    /// fewer when fewer are in flight at all.
    fn expect_in_flight(&self) -> usize {
        EXPECT_IN_FLIGHT.min(self.tuning.in_flight)
    }

    /// Bytes to have ready from `from` before an underrun ends:
    /// [`RESUME_AHEAD`] of playback, or less where the read-ahead fetches
    /// less from `from`'s block (its window, [`Self::top_up_to`]) or the
    /// file ends sooner. Past the window, with a short target on a high
    /// bitrate (32 MiB for a 64 Mbit/s file, the window three blocks), an
    /// underrun waited for bytes no fetch would bring.
    fn resume_bytes(&self, from: u64) -> u64 {
        let window = (from / BLOCK + self.ahead + 1) * BLOCK - from;
        self.bitrate
            .map_or(BLOCK, |rate| (rate * RESUME_AHEAD.as_secs_f64()) as u64)
            .max(1)
            .min(window)
            .min(self.size.saturating_sub(from))
    }

    /// The last block of the file.
    fn last_index(&self) -> u64 {
        self.size.saturating_sub(1) / BLOCK
    }

    /// Bytes ready from `offset` on, without a gap: fetched blocks, and
    /// what has arrived of the block after them.
    fn ready_from(&self, state: &State, offset: u64) -> u64 {
        // Where the bytes ready from `offset` end so far.
        let mut at = offset;
        loop {
            let index = at / BLOCK;
            let within = (at - index * BLOCK) as usize;
            if let Some(block) = state.blocks.get(&index).filter(|b| b.base <= within) {
                let end = index * BLOCK + (block.base + block.bytes.len()) as u64;
                // A block that ended short ends the file.
                if end <= at {
                    break;
                }
                at = end;
                continue;
            }
            if let Some(fetch) = state.pending.get(&index).filter(|f| f.base <= within) {
                at = at.max(index * BLOCK + (fetch.base + fetch.arrived.len()) as u64);
                break;
            }
            if let Some(head) = state
                .heads
                .get(&index)
                .filter(|h| h.base <= within && within < h.end())
            {
                at = at.max(index * BLOCK + (head.base + head.arrived.len()) as u64);
                // All here and not joined yet: the block goes on from its end.
                if head.arrived.len() == head.want {
                    continue;
                }
            }
            break;
        }
        at - offset
    }

    /// Whether bytes `range` of block `index` are here: all of them, or
    /// the block is whole and ended short. Copies nothing: a waiting
    /// read asks on every piece that lands, holding the lock the fetches
    /// need to append them.
    fn has(state: &State, index: u64, range: std::ops::Range<usize>) -> bool {
        let fetched = match state.blocks.get(&index) {
            Some(block) => block.base <= range.start,
            None => state.pending.get(&index).is_some_and(|f| f.has(&range)),
        };
        fetched || state.heads.get(&index).is_some_and(|h| h.has(&range))
    }

    /// Bytes `range` of block `index`, once [`Self::has`] says they are
    /// here: all of them, or as many as there are where the block ended
    /// short (none past its end). What has arrived of a block is never
    /// read past: it is appended to `out` here, under the lock. A whole
    /// block's are copied once the lock is dropped.
    fn here(state: &State, index: u64, range: std::ops::Range<usize>, out: &mut Vec<u8>) -> Here {
        debug_assert!(Self::has(state, index, range.clone()));
        if let Some(block) = state.blocks.get(&index)
            && block.base <= range.start
        {
            let end = range.end.saturating_sub(block.base).min(block.bytes.len());
            let start = range.start.saturating_sub(block.base).min(end);
            return Here::Block(block.clone(), start..end);
        }
        let arrived = [state.pending.get(&index), state.heads.get(&index)]
            .into_iter()
            .flatten()
            .find(|fetch| fetch.has(&range))
            .map(|fetch| &fetch.arrived[range.start - fetch.base..range.end - fetch.base])
            .unwrap_or_default();
        out.extend_from_slice(arrived);
        Here::Copied(arrived.len())
    }

    /// Whether block `index` is where reading is now: the read-ahead's,
    /// or just behind. Anything else is a jump.
    fn near_reading(&self, state: &State, index: u64) -> bool {
        state.last_block.is_some_and(|last| self.near(last, index))
    }

    /// Whether block `index` is in the window kept around block `at`:
    /// [`BEHIND`] before it to the read-ahead after it.
    fn near(&self, at: u64, index: u64) -> bool {
        (at.saturating_sub(BEHIND)..=at + self.ahead).contains(&index)
    }

    /// Whether block `index` is kept, fetched or arriving, for reading
    /// from `from` (and from where a resume is expected): what
    /// [`Self::evict`] keeps.
    fn keeps(&self, state: &State, from: u64, index: u64) -> bool {
        let near = |at: u64| self.near(at, index);
        index == 0 || index == self.last_index() || near(from) || state.expected.is_some_and(near)
    }

    /// Whether a jump to block `index` keeps block `at`'s fetch in
    /// flight: [`BEHIND`] before it to the block after it, the first and
    /// last blocks, and around where a resume is expected. Not the rest
    /// of the read-ahead window: a seek back a few blocks (a few seconds
    /// of a remux) kept the old place's read-ahead on the link, and each
    /// 256 KiB after the seek took 110-150 ms of an 80 Mbit/s LAN, not 28.
    /// The read-ahead from the jump fetches them again, in order.
    fn keeps_on_a_jump(&self, state: &State, index: u64, at: u64) -> bool {
        at == 0
            || at == self.last_index()
            || (index.saturating_sub(BEHIND)..=index + 1).contains(&at)
            || state
                .expected
                .is_some_and(|expected| self.near(expected, at))
    }

    /// A read from `start` in block `index` jumped there: fetches that no
    /// read waits on are given up but for those of the blocks reading
    /// goes to next ([`Self::keeps_on_a_jump`]), so its block does not
    /// share the link with the read-ahead of a place reading left; and
    /// the read-ahead from it waits until its block's fetch is nearly
    /// here ([`LAST_STRETCH`]).
    fn jump(&self, this: &Arc<Self>, state: &mut State, index: u64, start: usize) {
        // Kept too: a fetch in the new place's window that is mostly here,
        // given up, its bytes were fetched again.
        let mostly_here =
            |fetch: &Fetch| fetch.nearly_here() || fetch.arrived.len() * 2 >= fetch.want;
        let gives_up = |at: u64, fetch: &Fetch| {
            !self.keeps_on_a_jump(state, index, at)
                && !(self.near(index, at) && mostly_here(fetch))
                && !state.waiting.contains_key(&at)
        };
        let far: Vec<u64> = state
            .pending
            .iter()
            .filter(|(at, fetch)| gives_up(**at, fetch))
            .map(|(at, _)| *at)
            .collect();
        let far_heads: Vec<u64> = state
            .heads
            .iter()
            .filter(|(at, fetch)| gives_up(**at, fetch))
            .map(|(at, _)| *at)
            .collect();
        let given_up: Vec<Fetch> = far
            .iter()
            .filter_map(|at| state.pending.remove(at))
            .chain(far_heads.iter().filter_map(|at| state.heads.remove(at)))
            .collect();
        for fetch in given_up {
            tracing::debug!(jump = index, "fetch given up for a jump");
            fetch.cancel.notify_one();
        }
        // Its fetch starts now, whatever the in-flight limit.
        self.demand(this, state, index, start);
        // The hold is this jump's, or none: a jump whose fetch is nearly
        // here held the read-ahead from it on the jump before it.
        state.holding = state
            .pending
            .get(&index)
            .filter(|fetch| !fetch.nearly_here())
            .map(|_| index);
    }

    /// The read-ahead waits: more than [`LAST_STRETCH`] of a jump's
    /// block is still to come.
    fn held(state: &State) -> bool {
        state.holding.is_some_and(|index| {
            state
                .pending
                .get(&index)
                .is_some_and(|fetch| !fetch.nearly_here())
        })
    }

    /// Drops blocks too far from `from`, the block being read, to be read
    /// soon. Only a read evicts: a fetch arriving for a block a read
    /// jumped to must stay until that read takes it.
    /// The first and last blocks stay: demuxers read the header and the
    /// index at the end of the file again and again while they open it;
    /// evicted, each would be fetched six or seven times.
    fn evict(&self, state: &mut State, from: u64) {
        let mut blocks = std::mem::take(&mut state.blocks);
        blocks.retain(|index, _| self.keeps(state, from, *index));
        state.blocks = blocks;
    }

    /// Fetches block `index` now, whatever the read-ahead has in flight:
    /// a read from `start` in it waits for it. Without this, a resume's
    /// read-ahead around the saved position would take every slot first,
    /// and the demuxer's reads of the header and the index would queue
    /// behind four blocks of the middle of the file: seconds of black
    /// screen. The fetch starts [`BEFORE_READ`] before the read. Where
    /// the block's fetch started after the read, only its head is
    /// fetched, up to there. Nothing when the read's start is covered.
    fn demand(&self, this: &Arc<Self>, state: &mut State, index: u64, start: usize) {
        if index > self.last_index() {
            return;
        }
        let from = start.saturating_sub(BEFORE_READ) / FETCH_ALIGN * FETCH_ALIGN;
        match state.base(index) {
            None => self.start(this, state, index, from, None),
            Some(base) if base <= start => {}
            Some(base) => {
                let covered = state
                    .heads
                    .get(&index)
                    .is_some_and(|head| head.base <= start && head.end() == base);
                if !covered {
                    self.start(this, state, index, from, Some(base));
                }
            }
        }
    }

    /// Queues the blocks from `from` through the read-ahead, nearest
    /// first, up to the in-flight limit. While reading fills the player's
    /// buffer after a jump ([`State::filling`]), one block at a time,
    /// each holding the next until it is nearly here, as the jump's own
    /// does: the reads go through the jump's block and the next at the
    /// link's rate. With the next three blocks fetched at once, each of
    /// the next block's reads waited 110-140 ms for its third of an
    /// 80 Mbit/s link, where the link carries 256 KiB in 28.
    /// Nothing while a jump's block, or the fill's, is held
    /// ([`Self::held`]): the hold is on this read-ahead only, not on a
    /// resume's expected place.
    fn top_up(&self, this: &Arc<Self>, state: &mut State, from: u64) {
        if Self::held(state) {
            return;
        }
        let one = state.filling;
        self.top_up_to(this, state, from, self.tuning.in_flight, one);
    }

    /// Whether a read from `from` is in the fill after a jump from
    /// `jumped`: from [`BEFORE_READ`] before it, through the block after
    /// the jump's, and on to [`RESUME_AHEAD`] of playback past it. The
    /// reads [`MediaReader::wait_for`] does not take for underruns, and
    /// the read-ahead comes one block at a time for.
    fn in_fill(&self, jumped: u64, from: u64) -> bool {
        let end =
            ((jumped / BLOCK + 2) * BLOCK).max(jumped.saturating_add(self.resume_bytes(jumped)));
        from + BEFORE_READ as u64 >= jumped && from < end
    }

    /// Whether a read from `from` is at least [`FILL_STALL`] of playback
    /// ahead of where playback can be, had it started at the latest jump:
    /// the player has that much buffered, so a wait there, cut off at
    /// [`FILL_STALL`], cannot run it dry. Not without a bitrate, nor for
    /// a read before the jump.
    fn ahead_of_playback(&self, state: &State, from: u64) -> bool {
        let (Some(bitrate), Some(jumped), Some(when)) =
            (self.bitrate, state.jumped_at, state.jumped_when)
        else {
            return false;
        };
        let played = bitrate * (when.elapsed() + FILL_STALL).as_secs_f64();
        from >= jumped && (from - jumped) as f64 >= played
    }

    /// A link measured at `rate` cannot carry the file: its share of
    /// the link ([`LINK_SHARE`]) is under the file's bitrate. Not without
    /// a measurement ([`crate::LinkMeter`] has none until enough arrived).
    fn too_slow(&self, rate: Option<f64>) -> bool {
        let Some(bitrate) = self.bitrate else {
            return false;
        };
        rate.is_some_and(|rate| rate * LINK_SHARE < bitrate)
    }

    /// The same, stopping once `limit` fetches are in flight, or when
    /// `one` at the first block still arriving or started (holding the
    /// rest): one in flight at the jump holds the next as one started
    /// here does.
    fn top_up_to(&self, this: &Arc<Self>, state: &mut State, from: u64, limit: usize, one: bool) {
        let last = (from + self.ahead).min(self.last_index());
        for index in from..=last {
            if state.in_flight() >= limit {
                break;
            }
            match state.base(index) {
                None => {
                    self.start(this, state, index, 0, None);
                    if one {
                        state.holding = Some(index);
                        return;
                    }
                }
                // A block ahead that a seek fetched from part way: reading
                // gets to its head first. Without it, an underrun whose
                // RESUME_AHEAD reached into the block waited for good.
                Some(base) if base > 0 && index > from && !state.heads.contains_key(&index) => {
                    self.start(this, state, index, 0, Some(base));
                    if one {
                        return;
                    }
                }
                Some(_) => {
                    if one && state.pending.get(&index).is_some_and(|f| !f.nearly_here()) {
                        state.holding = Some(index);
                        return;
                    }
                }
            }
        }
    }

    /// Fetches block `index` from `base` to its end, or to `head_of`, the
    /// start of its fetch, for its head. A head started gives up one
    /// that ended elsewhere or started later; a fetch of the rest gives
    /// up the head of a fetch no longer there.
    fn start(
        &self,
        this: &Arc<Self>,
        state: &mut State,
        index: u64,
        base: usize,
        head_of: Option<usize>,
    ) {
        if state.stopped {
            return;
        }
        let id = state.next_fetch;
        state.next_fetch += 1;
        let cancel = Arc::new(tokio::sync::Notify::new());
        let len = BLOCK.min(self.size.saturating_sub(index * BLOCK)) as usize;
        let want = head_of.unwrap_or(len).saturating_sub(base);
        let fetch = Fetch {
            id,
            cancel: cancel.clone(),
            base,
            want,
            arrived: Vec::new(),
        };
        let fetches = if head_of.is_some() {
            &mut state.heads
        } else {
            &mut state.pending
        };
        if let Some(old) = fetches.insert(index, fetch) {
            old.cancel.notify_one();
        }
        if head_of.is_none()
            && let Some(head) = state.heads.remove(&index)
        {
            head.cancel.notify_one();
        }
        state.failed.remove(&index);
        let fetch = this
            .clone()
            .fetch(index, id, base as u64, want as u64, cancel);
        (self.spawn)(Box::pin(fetch));
    }

    /// Whether fetch `id` of block `index` is still in flight: not given
    /// up by a jump or a dropped reader.
    fn current(&self, index: u64, id: u64) -> bool {
        self.lock().fetch_mut(index, id).is_some()
    }

    async fn fetch(
        self: Arc<Self>,
        index: u64,
        id: u64,
        base: u64,
        want: u64,
        cancel: Arc<tokio::sync::Notify>,
    ) {
        let started = Instant::now();
        let result = self.read_block(index, id, base, want, &cancel).await;
        let elapsed = started.elapsed().as_secs_f64();
        let mut state = self.lock();
        // Given up while it ended: another fetch of the block may be in
        // flight, and is left alone.
        if state.fetch_mut(index, id).is_none() {
            return;
        }
        if state.heads.get(&index).is_some_and(|head| head.id == id) {
            let head = state.heads.remove(&index).expect("the head is in flight");
            tracing::debug!(
                index,
                bytes = head.arrived.len(),
                ok = result.is_ok(),
                "a block's head fetched"
            );
            match result {
                Ok(()) => {
                    Self::join(&mut state, index, head);
                    // A top-up in the fill stops at a head it starts: the
                    // last fetch, it left the read-ahead idle once joined.
                    self.read_ahead(&mut state, index);
                }
                Err(error) => {
                    state.failed.insert(index, error);
                }
            }
            drop(state);
            self.changed.notify_all();
            return;
        }
        // Its start as it is now: a head joined to it while it arrived
        // moved it back.
        let (arrived, base) = state
            .pending
            .remove(&index)
            .map(|fetch| (fetch.arrived, fetch.base))
            .unwrap_or((Vec::new(), base as usize));
        // A jump's block that ended with nothing (failed, or empty) holds
        // the read-ahead no more.
        if state.holding == Some(index) {
            state.holding = None;
        }
        tracing::debug!(
            index,
            bytes = arrived.len(),
            ms = (elapsed * 1000.0) as u64,
            ok = result.is_ok(),
            "block fetched"
        );
        match result {
            Ok(()) => {
                let bytes = arrived;
                if elapsed > 0.0 {
                    let rate = bytes.len() as f64 / elapsed;
                    state.throughput = Some(match state.throughput {
                        Some(old) => old * 0.7 + rate * 0.3,
                        None => rate,
                    });
                }
                state.blocks.insert(index, Arc::new(Block { base, bytes }));
                self.read_ahead(&mut state, index);
            }
            Err(error) => {
                state.failed.insert(index, error);
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    /// After a fetch of block `index` ends: keeps the read-ahead going
    /// from where reading is, and from where it is expected to go.
    fn read_ahead(self: &Arc<Self>, state: &mut State, index: u64) {
        let from = state.reading.or(state.last_block).unwrap_or(index);
        self.top_up(self, state, from);
        if let Some(expected) = state.expected {
            let limit = self.expect_in_flight();
            self.top_up_to(self, state, expected, limit, false);
        }
    }

    /// Joins block `index`'s `head`, all here, to what it led up to: the
    /// block, or its fetch still arriving. Gone (evicted, given up, or
    /// fetched again from elsewhere), the head goes too.
    fn join(state: &mut State, index: u64, head: Fetch) {
        let end = head.end();
        if let Some(block) = state.blocks.get(&index).filter(|b| b.base == end) {
            let mut bytes = Vec::with_capacity(head.want + block.bytes.len());
            bytes.extend_from_slice(&head.arrived);
            bytes.extend_from_slice(&block.bytes);
            let block = Block {
                base: head.base,
                bytes,
            };
            state.blocks.insert(index, Arc::new(block));
        } else if let Some(fetch) = state.pending.get_mut(&index).filter(|f| f.base == end) {
            let mut arrived = Vec::with_capacity(head.want + fetch.want);
            arrived.extend_from_slice(&head.arrived);
            arrived.extend_from_slice(&fetch.arrived);
            fetch.arrived = arrived;
            fetch.base = head.base;
            fetch.want += head.want;
        }
    }

    /// Through a long underrun: when the link's measured rate cannot
    /// carry the file (its share of the link, [`LINK_SHARE`], is under
    /// the file's bitrate), ask once for the playback to be planned for
    /// the link; an ask that failed is made again at the stall's next
    /// check, while it lasts. A new plan ends this reader: its reads are then
    /// [`crate::SdkError::Replanned`], and the player makes a new
    /// one from the playback's snapshot, as after a subtitle change.
    fn limit_if_too_slow(&self, this: &Arc<Self>, state: &mut State) {
        if state.limit_asked
            || state.stopped
            || self
                .playback()
                .is_none_or(|playback| playback.quality() != PlaybackQuality::Auto)
        {
            return;
        }
        let (Some(meter), Some(bitrate)) = (&self.meter, self.bitrate) else {
            return;
        };
        let Some(rate) = meter.rate(Instant::now()) else {
            return;
        };
        if rate * LINK_SHARE >= bitrate {
            return;
        }
        state.limit_asked = true;
        let link_bitrate = (rate * 8.0) as u64;
        tracing::info!(
            link_bitrate,
            file_bitrate = (bitrate * 8.0) as u64,
            "the link cannot carry the file; asking for a plan it can"
        );
        let shared = this.clone();
        (self.spawn)(Box::pin(async move {
            // A playback let go of, or a reader dropped, before the task
            // ran is not planned again: no one plays it.
            let playback = match shared.playback() {
                Some(playback) if !shared.lock().stopped => playback,
                _ => return,
            };
            let limited = playback.limit(link_bitrate).await;
            drop(playback);
            match limited {
                // The playback's generation moved: a read waiting through
                // the stall is woken to say so.
                Ok(next) if !matches!(next.plan, PlaybackPlan::Direct { .. }) => {
                    shared.changed.notify_all();
                }
                Ok(_) => {}
                // Not asked after all (B4): the stall may ask again.
                Err(error) => {
                    tracing::warn!(%error, "could not plan the playback for its link");
                    shared.lock().limit_asked = false;
                }
            }
        }));
    }

    /// Reads block `index` from `base`, `want` bytes, into its
    /// [`Fetch::arrived`], waking the reads waiting on it as each piece
    /// lands; a jump's block starts the read-ahead after it once it is
    /// nearly here ([`LAST_STRETCH`]). The server
    /// may answer a read with fewer bytes than asked; the rest is asked
    /// for from where it stopped. On an expired handle, the playback is
    /// started again (once, whoever finds out first) and the read goes
    /// on. A body that breaks part-way (a lost connection, a stall) is
    /// asked for again from where it broke, as long as each try brings
    /// bytes, and once more when one brought none: the retry a read
    /// gathered whole had.
    ///
    /// Giving the fetch up (`cancel`) ends only its wait for the body,
    /// which is dropped: opening a read may start the playback again or
    /// commit a kept track to the offline cache, and either cut off half
    /// way is left half done (a restart spent, a server playback no one
    /// holds). An opened read is let finish, and its body dropped if the
    /// fetch was given up meanwhile; but for a dropped reader's, which
    /// would hold the playback after its owner let go of it.
    async fn read_block(
        self: &Arc<Self>,
        index: u64,
        id: u64,
        base: u64,
        want: u64,
        cancel: &tokio::sync::Notify,
    ) -> Result<(), BackendError> {
        let start = index * BLOCK + base;
        let mut got = 0;
        let mut retried = false;
        while got < want {
            let mut body = {
                // Held for the open only: a body read on holds nothing.
                let Some(playback) = self.playback() else {
                    return Err(BackendError::PlaybackClosed);
                };
                let mut dropped = self.dropped.subscribe();
                tokio::select! {
                    biased;
                    // The reader is gone: a restart or a kept read the
                    // open began is left half done, rather than a playback
                    // no one holds kept until it ends.
                    _ = dropped.wait_for(|dropped| *dropped) => return Ok(()),
                    body = playback.read_stream(start + got, want - got) => body?,
                }
            };
            if !self.current(index, id) {
                // Given up: `fetch` finds it gone and changes nothing.
                return Ok(());
            }
            if body.sent == 0 {
                // The server has no more of a file whose size promised
                // more: a read waiting on the rest is told, rather than
                // left waiting for bytes no fetch will bring.
                return Err(BackendError::Protocol(format!(
                    "the server sent {got} of block {index}'s {want} bytes"
                )));
            }
            let opened_at = got;
            loop {
                let next = tokio::select! {
                    biased;
                    () = cancel.notified() => return Ok(()),
                    next = body.next() => next,
                };
                let piece = match next {
                    Ok(Some(piece)) => piece,
                    Ok(None) => break,
                    Err(e) if e.is_transport() && (got > opened_at || !retried) => {
                        tracing::debug!(index, got, error = %e, "a block's body broke; asking again");
                        retried |= got == opened_at;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                if got + piece.len() as u64 > want {
                    return Err(BackendError::Protocol(format!(
                        "more than the {want} bytes asked for at {start}"
                    )));
                }
                got += piece.len() as u64;
                if !self.arrived(index, id, want, &piece) {
                    // Given up: `fetch` finds it gone and changes nothing.
                    return Ok(());
                }
                self.changed.notify_all();
            }
        }
        Ok(())
    }

    /// `piece` of fetch `id` of block `index` arrived, of `want` bytes in
    /// all. A jump's block nearly here ([`LAST_STRETCH`]) lets the
    /// read-ahead go on from it. `false` once the fetch was given up.
    fn arrived(self: &Arc<Self>, index: u64, id: u64, want: u64, piece: &[u8]) -> bool {
        let mut state = self.lock();
        let Some(fetch) = state.fetch_mut(index, id) else {
            return false;
        };
        if fetch.arrived.is_empty() {
            fetch.arrived.reserve_exact(want as usize);
        }
        fetch.arrived.extend_from_slice(piece);
        let nearly_here = state
            .pending
            .get(&index)
            .is_some_and(|fetch| fetch.id == id && fetch.nearly_here());
        if state.holding == Some(index) && nearly_here {
            state.holding = None;
            // From where reading is: in the fill after a jump the block
            // held is ahead of it, and the read-ahead from there went past
            // its window, one block after another.
            let from = state.reading.unwrap_or(index);
            self.top_up(self, &mut state, from);
            if let Some(expected) = state.expected {
                let limit = self.expect_in_flight();
                self.top_up_to(self, &mut state, expected, limit, false);
            }
        }
        true
    }
}

#[cfg(test)]
impl MediaReader {
    fn for_test(
        session: Arc<crate::reader_tests::TestBackend>,
        item: spoolframe_types::MediaId,
        selection: spoolframe_protocol::Selection,
        start: crate::Playback,
        spawn: Spawn,
        length: Option<Duration>,
    ) -> Self {
        Self::for_test_with(
            session,
            item,
            selection,
            start,
            spawn,
            length,
            crate::PlaybackOptions::default(),
        )
    }

    fn for_test_with(
        session: Arc<crate::reader_tests::TestBackend>,
        item: spoolframe_types::MediaId,
        selection: spoolframe_protocol::Selection,
        start: crate::Playback,
        spawn: Spawn,
        length: Option<Duration>,
        options: crate::PlaybackOptions,
    ) -> Self {
        let _enter = crate::reader_tests::runtime().enter();
        Self::new(
            ManagedPlayback::adopt(session, item, Some(selection), options, start),
            spawn,
            length,
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {

    use std::path::PathBuf;

    use spoolframe_types::{MediaKind, Namespace};

    use super::*;

    impl MediaReader {
        /// Wait, up to 10 s, until `done` holds: woken by each fetch
        /// that lands, as a read is.
        fn wait_until(&self, done: impl Fn(&State) -> bool) {
            let mut state = self.shared.lock();
            let _ = self.shared.changed.wait_while_for(
                &mut state,
                |state| !done(state),
                Duration::from_secs(10),
            );
        }
    }
    use crate::Playback as PlaybackStart;
    use crate::reader_tests::{FakeClient, TestBackend as Session, direct_plan};
    use spoolframe_protocol::{PlaybackHandle, Selection};
    use spoolframe_types::MediaId;

    use crate::reader_tests::{Gate, PIECE, SimLink, media_file, pattern, ready, thread_spawn};

    fn reader_for(path: PathBuf) -> (MediaReader, Arc<Session>) {
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = MediaReader::for_test(
            session.clone(),
            item,
            Selection::default(),
            start,
            thread_spawn(),
            None,
        );
        (reader, session)
    }

    #[test]
    fn a_small_read_returns_exactly_its_range() {
        let (_dir, path, bytes) = media_file("reader-small", 10_000);
        let (reader, _) = reader_for(path);
        assert_eq!(reader.read(4_000, 100).unwrap(), bytes[4_000..4_100]);
    }

    #[test]
    fn a_read_across_a_block_boundary_joins_both_blocks() {
        let len = (BLOCK + 1_000) as usize;
        let (_dir, path, bytes) = media_file("reader-boundary", len);
        let (reader, _) = reader_for(path);
        let from = BLOCK as usize - 500;
        assert_eq!(
            reader.read(from as u64, 1_000).unwrap(),
            bytes[from..from + 1_000]
        );
    }

    #[test]
    fn a_read_at_the_end_returns_what_is_left() {
        let (_dir, path, bytes) = media_file("reader-end", 5_000);
        let (reader, _) = reader_for(path);
        assert_eq!(reader.read(4_990, 100).unwrap(), bytes[4_990..]);
    }

    #[test]
    fn a_read_past_the_end_is_empty() {
        let (_dir, path, _) = media_file("reader-past", 5_000);
        let (reader, _) = reader_for(path);
        assert_eq!(reader.read(6_000, 100).unwrap(), Vec::<u8>::new());
    }

    /// The playback is started again under a new handle, which moves the
    /// player: this reader says so, and one made now reads on.
    #[test]
    fn an_expired_handle_is_started_again_and_a_new_reader_reads() {
        let (_dir, path, bytes) = media_file("reader-expired", 3_000);
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        // A handle the fake never issued reads as expired.
        let stale = PlaybackStart {
            handle: PlaybackHandle("long-gone".into()),
            plan: direct_plan(),
            size: 3_000,
            chosen: None,
            epoch: 0,
            markers: Vec::new(),
            duration: None,
            wan: None,
            seen_path: None,
        };
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            stale,
            thread_spawn(),
            None,
        );
        let refused = reader.read(0, 10);
        let again = MediaReader::new(reader.playback.clone(), thread_spawn(), None);
        assert_eq!(
            (refused, again.read(0, 10).unwrap()),
            (
                Err(ReadError::Backend(BackendError::Replanned)),
                bytes[..10].to_vec()
            )
        );
    }

    #[test]
    fn short_reads_are_asked_again_until_the_block_is_whole() {
        let (_dir, path, bytes) = media_file("reader-short", 50_000);
        let client = FakeClient::new(Some(path)).with_read_limit(4_096);
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            None,
        );
        assert_eq!(reader.read(40_000, 9_000).unwrap(), bytes[40_000..49_000]);
    }

    #[test]
    fn a_flushing_reader_stops_waiting() {
        let (_dir, path, _) = media_file("reader-flushing", 1_000);
        let (reader, _) = reader_for(path);
        reader.set_flushing(true);
        assert_eq!(reader.read(0, 10), Err(ReadError::Flushing));
    }

    #[test]
    fn a_low_bitrate_file_reads_ahead_the_two_block_minimum() {
        // 1 GiB over two hours: 20 s is about 3 MiB.
        let blocks = ahead_blocks(1 << 30, Some(Duration::from_secs(7200)), TARGET_AHEAD);
        assert_eq!(blocks, 2);
    }

    #[test]
    fn a_high_bitrate_file_reads_ahead_twenty_seconds() {
        // About 10 MB/s (an 80 Mbit/s remux): 20 s is 200 MB, 24 blocks.
        let blocks = ahead_blocks(
            72_000_000_000,
            Some(Duration::from_secs(7200)),
            TARGET_AHEAD,
        );
        assert_eq!(blocks, 24);
    }

    #[test]
    fn the_read_ahead_never_passes_the_memory_cap() {
        let blocks = ahead_blocks(
            500_000_000_000,
            Some(Duration::from_secs(3600)),
            TARGET_AHEAD,
        );
        assert_eq!(blocks, MAX_AHEAD_BYTES / BLOCK);
    }

    #[test]
    fn without_a_length_the_read_ahead_is_a_few_blocks() {
        assert_eq!(
            ahead_blocks(1 << 30, None, TARGET_AHEAD),
            UNKNOWN_AHEAD_BLOCKS
        );
    }

    #[test]
    fn waiting_for_the_next_block_is_an_underrun() {
        assert!(is_underrun(Some(4), 5));
    }

    #[test]
    fn a_jump_is_not_an_underrun() {
        assert!(!is_underrun(Some(4), 40));
        assert!(!is_underrun(None, 0));
    }

    /// A spawn that holds fetches without running them: the reader's
    /// queueing shows without any arriving.
    fn held_spawn() -> (Spawn, Arc<Mutex<usize>>) {
        let spawned = Arc::new(Mutex::new(0));
        let count = spawned.clone();
        let spawn: Spawn = Arc::new(move |future| {
            *count.lock() += 1;
            drop(future);
        });
        (spawn, spawned)
    }

    #[test]
    fn no_more_than_the_limit_are_fetched_at_once() {
        let (_dir, path, _) = media_file("reader-in-flight", 10);
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let mut start = ready(session.start_playback(&item, None, None)).unwrap();
        // Pretend the file is large and fast, so the read-ahead is long.
        start.size = 100 * BLOCK;
        let (spawn, spawned) = held_spawn();
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            spawn,
            Some(Duration::from_secs(60)),
        );
        reader.prefetch(0);
        assert_eq!(*spawned.lock(), MAX_IN_FLIGHT);
        assert_eq!(reader.status().in_flight, MAX_IN_FLIGHT);
    }

    #[test]
    fn a_tuned_reader_keeps_its_own_number_in_flight() {
        let (_dir, path, _) = media_file("reader-tuned", 10);
        let client = FakeClient::new(Some(path));
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let mut start = ready(session.start_playback(&item, None, None)).unwrap();
        start.size = 100 * BLOCK;
        let (spawn, spawned) = held_spawn();
        let reader = {
            let _enter = crate::reader_tests::runtime().enter();
            let playback = ManagedPlayback::adopt(
                session,
                item,
                Some(Selection::default()),
                crate::PlaybackOptions::default(),
                start,
            );
            let tuning = Tuning {
                in_flight: 8,
                ..Tuning::default()
            };
            MediaReader::with_tuning(playback, spawn, Some(Duration::from_secs(60)), tuning)
        };
        reader.prefetch(0);
        assert_eq!(*spawned.lock(), 8);
    }

    #[test]
    fn after_a_read_the_status_counts_the_bytes_ready_ahead() {
        let (_dir, path, _) = media_file("reader-status", 10_000);
        let (reader, _) = reader_for(path);
        reader.read(0, 1_000).unwrap();
        assert_eq!(reader.status().ready_bytes, 9_000);
    }

    #[test]
    fn a_jump_past_the_read_ahead_gets_its_block() {
        // Four blocks over ten hours: the read-ahead is the two-block
        // minimum, so the last block is outside it. A container probe
        // reads there; the read-ahead's own fetches finishing must not
        // evict the block before the probe takes it.
        let len = 3 * BLOCK as usize + 1_000;
        let (_dir, path, bytes) = media_file("reader-jump", len);
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(Duration::from_secs(36_000)),
        );
        reader.read(0, 100).unwrap();
        let at = len as u64 - 500;
        assert_eq!(reader.read(at, 500).unwrap(), bytes[at as usize..]);
    }

    /// A seek (flushing) in the middle of an underrun still ends the
    /// buffering: GstPlay pauses on a buffering message under 100 and
    /// plays again only on 100, so without it playback stayed paused until
    /// the user pressed play.
    #[test]
    fn a_flush_during_an_underrun_ends_the_buffering() {
        let len = BLOCK as usize + 1_000;
        let (_dir, path, _) = media_file("reader-flush-underrun", len);
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        // Only the first fetch runs; the second block never arrives.
        let first = Arc::new(Mutex::new(true));
        let threads = thread_spawn();
        let spawn: Spawn = Arc::new(move |future| {
            if std::mem::replace(&mut *first.lock(), false) {
                threads(future);
            } else {
                drop(future);
            }
        });
        let reader = Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            spawn,
            None,
        ));
        reader.read(BLOCK - 100, 100).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        {
            let (reader, reports) = (reader.clone(), reports.clone());
            // Once the buffering has begun (the first read is a jump: the
            // next block's read is an underrun once it has waited
            // FILL_STALL), or after 5 s.
            std::thread::spawn(move || {
                eventually(|| !reports.lock().is_empty());
                reader.set_flushing(true);
            });
        }
        let read = {
            let reports = reports.clone();
            reader.read_reporting(BLOCK, 100, &mut |p| reports.lock().push(p))
        };
        let reports = reports.lock().clone();
        assert_eq!(read, Err(ReadError::Flushing));
        assert!(reports.len() >= 2, "reports: {reports:?}");
        assert_eq!(reports.last(), Some(&100), "reports: {reports:?}");
    }

    /// A reader whose second block never arrives, on a link `meter`
    /// says carries `rate` bytes per second, for a file of three blocks
    /// lasting `length`.
    fn stalling_reader(name: &str, rate: u64, length: Duration) -> (MediaReader, Arc<Session>) {
        stalling_reader_of(name, rate, length, PlaybackQuality::Auto)
    }

    fn stalling_reader_of(
        name: &str,
        rate: u64,
        length: Duration,
        quality: PlaybackQuality,
    ) -> (MediaReader, Arc<Session>) {
        let meter = Arc::new(crate::LinkMeter::default());
        let now = Instant::now();
        meter.begin(now - Duration::from_secs(4));
        meter.received(now, 4 * rate);
        meter.end(now);
        let len = 3 * BLOCK as usize;
        let (_dir, path, _) = media_file(name, len);
        let client = FakeClient::new(Some(path)).with_meter(meter);
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        // The first fetch runs, and the other blocks never come: their
        // fetches are dropped. What is spawned once the underrun is long
        // runs: the limit.
        let first = Arc::new(Mutex::new(true));
        let threads = thread_spawn();
        let made = Instant::now();
        let spawn: Spawn = Arc::new(move |future| {
            if std::mem::replace(&mut *first.lock(), false) || made.elapsed() >= LIMIT_AFTER {
                threads(future);
            } else {
                drop(future);
            }
        });
        let reader = MediaReader::for_test_with(
            session.clone(),
            item,
            Selection::default(),
            start,
            spawn,
            Some(length),
            crate::PlaybackOptions {
                quality,
                ..crate::PlaybackOptions::default()
            },
        );
        (reader, session)
    }

    /// A plan made behind the reader (a quality the viewer picked, an
    /// Auto re-plan) ends it too: a read after it is refused, not handed
    /// the new plan's bytes at this one's offsets.
    #[test]
    fn a_read_after_a_plan_made_behind_the_reader_is_refused() {
        let (_dir, path, bytes) = media_file("reader-behind", 3 * BLOCK as usize);
        let (reader, _session) = reader_for(path);
        assert_eq!(reader.read(0, 10).unwrap(), bytes[..10]);
        ready(reader.playback.limit(1 << 20)).unwrap();
        assert_eq!(
            reader.read(10, 10),
            Err(ReadError::Backend(BackendError::Replanned))
        );
    }

    /// A reader asked for a generation the playback has moved on from is
    /// refused at once; one for the generation now reads.
    #[test]
    fn a_reader_for_a_generation_moved_on_from_is_refused() {
        let (_dir, path, _) = media_file("reader-stale", 3 * BLOCK as usize);
        let (reader, _session) = reader_for(path);
        let playback = reader.playback.clone();
        let spawn = reader.shared.spawn.clone();
        let before = playback.generation();
        ready(playback.limit(1 << 20)).unwrap();
        let reader = |generation| {
            MediaReader::for_generation(playback.clone(), spawn.clone(), None, generation)
                .map(|r| r.read(0, 10).is_ok())
        };
        assert_eq!(
            (reader(before), reader(playback.generation())),
            (Err(BackendError::Replanned), Ok(true))
        );
    }

    /// A stall on a link too slow for the file asks for a plan it can
    /// carry, and the new plan ends the reader (P6-06).
    #[test]
    fn a_long_underrun_on_a_slow_link_asks_for_a_plan_it_can_carry() {
        // 24 MiB over 2 s is 12 MiB/s; the link carries 1.
        let (reader, session) = stalling_reader("reader-limit", 1 << 20, Duration::from_secs(2));
        reader.read(BLOCK - 100, 100).unwrap();
        let read = reader.read(BLOCK, 100);
        assert_eq!(read, Err(ReadError::Backend(BackendError::Replanned)));
        assert_eq!(*session.limits.lock(), [8 << 20]);
    }

    /// B4: an ask for a plan that fails does not use up the reader's one
    /// ask: the stall asks again, and the next plan ends the reader.
    #[test]
    fn a_failed_ask_for_a_plan_is_asked_again() {
        let (reader, session) =
            stalling_reader("reader-limit-again", 1 << 20, Duration::from_secs(2));
        session
            .fail_next_limit
            .store(true, std::sync::atomic::Ordering::SeqCst);
        reader.read(BLOCK - 100, 100).unwrap();
        let reader = Arc::new(reader);
        let flusher = reader.clone();
        // Ends the read should the reader never ask again.
        std::thread::spawn(move || {
            std::thread::sleep(LIMIT_AFTER + Duration::from_secs(5));
            flusher.set_flushing(true);
        });
        assert_eq!(
            reader.read(BLOCK, 100),
            Err(ReadError::Backend(BackendError::Replanned))
        );
        assert_eq!(session.limits.lock().len(), 2);
    }

    /// Original quality was the viewer's choice: the link does not
    /// overrule it, however slow, and the reader waits out the stall.
    #[test]
    fn a_stall_in_original_quality_asks_nothing() {
        let (reader, session) = stalling_reader_of(
            "reader-original",
            1 << 20,
            Duration::from_secs(2),
            PlaybackQuality::Original,
        );
        reader.read(BLOCK - 100, 100).unwrap();
        {
            let reader = Arc::new(reader);
            let flusher = reader.clone();
            std::thread::spawn(move || {
                std::thread::sleep(LIMIT_AFTER + Duration::from_secs(1));
                flusher.set_flushing(true);
            });
            assert_eq!(reader.read(BLOCK, 100), Err(ReadError::Flushing));
        }
        assert!(session.limits.lock().is_empty());
    }

    /// A link fast enough for the file: a stall is a swing, and the
    /// reader waits it out without asking.
    #[test]
    fn an_underrun_on_a_fast_enough_link_asks_nothing() {
        // 24 MiB over 600 s is 40 KiB/s; the link carries 1 MiB.
        let (reader, session) =
            stalling_reader("reader-no-limit", 1 << 20, Duration::from_secs(600));
        reader.read(BLOCK - 100, 100).unwrap();
        {
            let reader = Arc::new(reader);
            let flusher = reader.clone();
            std::thread::spawn(move || {
                std::thread::sleep(LIMIT_AFTER + Duration::from_secs(1));
                flusher.set_flushing(true);
            });
            assert_eq!(reader.read(BLOCK, 100), Err(ReadError::Flushing));
        }
        assert!(session.limits.lock().is_empty());
    }

    #[test]
    fn a_resume_point_is_guessed_by_its_share_of_the_file() {
        // Half way through 100 blocks: block 50, less one.
        let offset = guess_offset(
            100 * BLOCK,
            Duration::from_secs(100),
            Duration::from_secs(50),
        );
        assert_eq!(offset, 49 * BLOCK);
    }

    #[test]
    fn a_guess_near_the_start_is_the_start() {
        assert_eq!(
            guess_offset(100 * BLOCK, Duration::from_secs(100), Duration::ZERO),
            0
        );
    }

    /// Reading the header must not throw away what was fetched for the
    /// resume point: the read there is served from memory.
    #[test]
    fn what_was_fetched_for_a_resume_survives_reading_the_header() {
        let len = 5 * BLOCK as usize;
        let (_dir, path, bytes) = media_file("reader-expect", len);
        let client = FakeClient::new(Some(path));
        let profile = FakeClient::profile("andrey");
        let session = client.session(&profile).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let fetches = Arc::new(Mutex::new(0usize));
        let spawn: Spawn = {
            let (fetches, threads) = (fetches.clone(), thread_spawn());
            Arc::new(move |future| {
                *fetches.lock() += 1;
                threads(future);
            })
        };
        // Ten hours: the read-ahead is two blocks, so block 4 is far from
        // block 0.
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            spawn,
            Some(Duration::from_secs(36_000)),
        );
        reader.expect(4 * BLOCK);
        reader.read(0, 100).unwrap();
        // Let the fetches for block 4 land.
        reader.wait_until(|state| state.blocks.contains_key(&4));
        reader.read(BLOCK, 100).unwrap();
        // The read-ahead that read started (blocks 2 and 3) lands first:
        // counted after, a late one looked like block 4 fetched again.
        reader.wait_until(|state| state.pending.is_empty());
        let before = *fetches.lock();
        let at = 4 * BLOCK + 10;
        assert_eq!(
            reader.read(at, 10).unwrap(),
            bytes[at as usize..at as usize + 10]
        );
        assert_eq!(*fetches.lock(), before, "block 4 was fetched again");
    }

    /// A resume's read-ahead must not hold up the header: a read of block
    /// 0 starts its own fetch even when the read-ahead has slots in
    /// flight. Before, it queued behind them (seconds of black screen).
    #[test]
    fn a_read_is_fetched_at_once_whatever_the_read_ahead_has_in_flight() {
        let (_dir, path, _) = media_file("reader-demand", 10);
        let client = FakeClient::new(Some(path));
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let mut start = ready(session.start_playback(&item, None, None)).unwrap();
        start.size = 100 * BLOCK;
        let (spawn, spawned) = held_spawn();
        let reader = Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            spawn,
            Some(Duration::from_secs(60)),
        ));
        // Read-ahead far from the read takes every slot, and never arrives.
        reader.prefetch(50 * BLOCK);
        assert_eq!(reader.status().in_flight, MAX_IN_FLIGHT);
        let before = *spawned.lock();
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(0, 10))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.shared.lock().pending.contains_key(&0) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let header_fetched = reader.shared.lock().pending.contains_key(&0);
        reader.set_flushing(true);
        let _ = reading.join();
        assert!(
            header_fetched,
            "block 0 waited behind {before} read-ahead fetches"
        );
    }

    #[test]
    fn a_resume_takes_at_most_two_fetch_slots() {
        let (_dir, path, _) = media_file("reader-expect-slots", 10);
        let client = FakeClient::new(Some(path));
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let mut start = ready(session.start_playback(&item, None, None)).unwrap();
        start.size = 100 * BLOCK;
        let (spawn, spawned) = held_spawn();
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            spawn,
            Some(Duration::from_secs(60)),
        );
        reader.expect(50 * BLOCK);
        assert_eq!(*spawned.lock(), EXPECT_IN_FLIGHT);
    }

    #[test]
    fn the_header_and_index_blocks_survive_a_jump() {
        let len = 40 * BLOCK as usize + 100;
        let (_dir, path, _) = media_file("reader-pinned", len);
        let (reader, _) = reader_for(path);
        reader.read(0, 10).unwrap();
        reader.read(len as u64 - 10, 10).unwrap();
        // A read is answered before its block is whole: both land first.
        reader.wait_until(|state| state.blocks.contains_key(&0) && state.blocks.contains_key(&40));
        // A read far from both.
        reader.read(20 * BLOCK, 10).unwrap();
        let state = reader.shared.lock();
        assert!(state.blocks.contains_key(&0) && state.blocks.contains_key(&40));
    }

    #[test]
    fn a_dropped_reader_starts_no_more_fetches() {
        let (_dir, path, _) = media_file("reader-stopped", 10);
        let client = FakeClient::new(Some(path));
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let mut start = ready(session.start_playback(&item, None, None)).unwrap();
        start.size = 100 * BLOCK;
        let (spawn, spawned) = held_spawn();
        let reader = MediaReader::for_test(session, item, Selection::default(), start, spawn, None);
        let shared = reader.shared.clone();
        drop(reader);
        shared.top_up(&shared.clone(), &mut shared.lock(), 0);
        assert_eq!(*spawned.lock(), 0);
    }

    /// Bytes a second of a film of about 4.5 Mbit/s.
    const FILM_RATE: f64 = 4.5e6 / 8.0;

    /// A reader of a film of `blocks` blocks at [`FILM_RATE`], read
    /// through `client`, and its backend.
    fn film_reader(client: FakeClient, blocks: u64) -> (Arc<MediaReader>, Arc<Session>) {
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let length = Duration::from_secs_f64((blocks * BLOCK) as f64 / FILM_RATE);
        let reader = MediaReader::for_test(
            session.clone(),
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(length),
        );
        (Arc::new(reader), session)
    }

    /// Ends `reader`'s waits after `after`, should a read wait for good.
    fn flush_after(reader: &Arc<MediaReader>, after: Duration) {
        let reader = reader.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            reader.set_flushing(true);
        });
    }

    /// Waits up to 5 s for `done`, checked every few milliseconds.
    fn eventually(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn pending(reader: &MediaReader) -> Vec<u64> {
        let mut pending: Vec<_> = reader.shared.lock().pending.keys().copied().collect();
        pending.sort_unstable();
        pending
    }

    /// A read is answered from the first bytes of its block to arrive,
    /// not once all of it is here: 8 MiB is most of a second on a LAN.
    #[test]
    fn a_read_is_answered_from_the_first_bytes_of_its_block() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(2 * BLOCK).with_gate(gate.clone()), 2);
        flush_after(&reader, Duration::from_secs(3));
        let read = reader.read(1_000, 1_000);
        gate.allow(u64::MAX);
        assert_eq!(read, Ok(pattern(1_000, 1_000)));
    }

    /// A read reaching past what has arrived of its block waits for the
    /// rest: a block part here is never read past its end.
    #[test]
    fn a_read_past_what_arrived_waits_for_it() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(2 * BLOCK).with_gate(gate.clone()), 2);
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(PIECE - 10, 20))
        };
        std::thread::sleep(Duration::from_millis(200));
        let waited = !reading.is_finished();
        gate.allow(u64::MAX);
        assert_eq!(
            (waited, reading.join().unwrap()),
            (true, Ok(pattern(PIECE - 10, 20)))
        );
    }

    /// A jump gives up the fetches far from where it lands: the block it
    /// waits for has the link to itself, not a share with the read-ahead
    /// of a place playback left.
    #[test]
    fn a_jump_gives_up_the_fetches_far_from_where_it_lands() {
        let gate = Gate::new(BLOCK - LAST_STRETCH as u64);
        let (reader, session) =
            film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        reader.read(0, 100).unwrap();
        assert!(eventually(|| pending(&reader) == [0, 1, 2]));
        reader.read(30 * BLOCK, 100).unwrap();
        // Block 0 stays, as the header does: the demuxer reads it again.
        let given_up = eventually(|| {
            !pending(&reader).contains(&1)
                && !pending(&reader).contains(&2)
                && session.bodies.load(std::sync::atomic::Ordering::SeqCst)
                    == pending(&reader).len()
        });
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert!(given_up, "still fetching {left:?}");
    }

    /// The read-ahead after a jump starts once the jump's fetch is nearly
    /// here, not alongside it: until then, the reads after the seek have
    /// the link to themselves. Released at 512 KiB in, three read-ahead
    /// fetches took three quarters of the link from them.
    #[test]
    fn a_jump_reads_ahead_once_its_fetch_is_nearly_here() {
        let gate = Gate::new(0);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(30 * BLOCK, 100))
        };
        assert!(eventually(|| pending(&reader).contains(&30)));
        // Its read is answered from the first piece; the rest is held.
        gate.allow(PIECE);
        let read = reading.join().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        gate.allow(4 << 20);
        reader.wait_until(|state| {
            state
                .pending
                .get(&30)
                .is_some_and(|fetch| fetch.arrived.len() >= 4 << 20)
        });
        std::thread::sleep(Duration::from_millis(100));
        let before = pending(&reader);
        gate.allow(BLOCK - LAST_STRETCH as u64);
        let after = eventually(|| pending(&reader) == [30, 31, 32]);
        gate.allow(u64::MAX);
        assert_eq!(
            (before, read, after),
            (vec![30], Ok(pattern(30 * BLOCK, 100)), true)
        );
    }

    /// A jump's fetch starts just before its read, not at its block's
    /// start: a seek 5 MiB into a block waited for those 5 MiB first,
    /// 660 ms of an 80 Mbit/s LAN.
    #[test]
    fn a_jumps_fetch_starts_just_before_its_read() {
        let at = 5 << 20;
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let (reader, session) =
            film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        let from = 30 * BLOCK + at + 4_321;
        let read = reader.read(from, 100);
        let opens = session.opens.lock().clone();
        gate.allow(u64::MAX);
        assert_eq!(
            (read, opens),
            (
                Ok(pattern(from, 100)),
                vec![30 * BLOCK + at - BEFORE_READ as u64]
            )
        );
    }

    /// A read before where its block's fetch started (still `arriving`,
    /// or fetched) gets its bytes. Only the block's missing head is
    /// fetched, from before the read to where the first fetch started,
    /// and joined to it: the bytes already here, up to 8 MiB, are kept,
    /// and an arriving fetch goes on.
    fn a_read_before_its_blocks_fetch(arriving: bool) {
        let gate = Gate::new(if arriving {
            BEFORE_READ as u64 + PIECE
        } else {
            u64::MAX
        });
        let (reader, session) =
            film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        let jump = 30 * BLOCK + (5 << 20);
        reader.read(jump, 100).unwrap();
        if !arriving {
            reader.wait_until(|state| state.blocks.contains_key(&30));
        }
        let first = reader.shared.lock().pending.get(&30).map(|f| f.id);
        let back = 30 * BLOCK + (1 << 20);
        let read = reader.read(back, 100);
        let still = reader.shared.lock().pending.get(&30).map(|f| f.id);
        gate.allow(u64::MAX);
        let base = (1 << 20) - BEFORE_READ;
        reader.wait_until(|state| state.blocks.get(&30).is_some_and(|b| b.base == base));
        let block = reader.shared.lock().blocks.get(&30).cloned().unwrap();
        let old_base = (5 << 20) - BEFORE_READ as u64;
        let head = (30 * BLOCK + base as u64, old_base - base as u64);
        assert_eq!(read, Ok(pattern(back, 100)));
        assert_eq!(still, first, "the first fetch was given up");
        assert!(
            session.asked.lock().contains(&head),
            "no head {head:?} in {:?}",
            session.asked.lock()
        );
        assert!(
            block.base == base
                && block.bytes == pattern(30 * BLOCK + base as u64, BLOCK - base as u64),
            "block 30 is not its bytes from {base}"
        );
    }

    /// A head that ends while the rest of its block is still arriving
    /// is joined to that fetch, and the block, once it ends, starts where
    /// the head did: stored from where the fetch first started, its bytes
    /// sat 1.5 MiB off (seen once in ten stress runs).
    #[test]
    fn a_head_joined_to_an_arriving_fetch_starts_the_block() {
        const MIB: u64 = 1 << 20;
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        // The fetch is 3.25 MiB from 4.75 MiB in; the head 1.5 MiB from
        // 3.25 MiB in.
        reader.read(30 * BLOCK + 5 * MIB, 100).unwrap();
        let back = 30 * BLOCK + 7 * MIB / 2;
        let read = reader.read(back, 100);
        gate.allow(2 * MIB);
        reader.wait_until(|state| state.heads.is_empty());
        gate.allow(u64::MAX);
        reader.wait_until(|state| state.blocks.contains_key(&30));
        let block = reader.shared.lock().blocks.get(&30).cloned().unwrap();
        let base = 13 * MIB as usize / 4;
        assert_eq!(read, Ok(pattern(back, 100)));
        assert!(
            block.base == base
                && block.bytes == pattern(30 * BLOCK + base as u64, BLOCK - base as u64),
            "block 30 is not its bytes from {base}, but from {}",
            block.base
        );
    }

    #[test]
    fn a_read_before_where_an_arriving_fetch_started_gets_its_bytes() {
        a_read_before_its_blocks_fetch(true);
    }

    #[test]
    fn a_read_before_where_a_fetched_block_started_gets_its_bytes() {
        a_read_before_its_blocks_fetch(false);
    }

    /// What is ready is counted from where a block's fetch started: the
    /// bytes before it are not here.
    #[test]
    fn bytes_ready_start_where_a_blocks_fetch_started() {
        let (reader, _) = film_reader(FakeClient::pattern(4 * BLOCK).with_gate(Gate::new(0)), 4);
        let mut state = reader.shared.lock();
        let base = 1 << 20;
        let block = |base: usize| {
            Arc::new(Block {
                base,
                bytes: vec![0; BLOCK as usize - base],
            })
        };
        state.blocks.insert(1, block(base));
        state.blocks.insert(2, block(0));
        let ready = |at| reader.shared.ready_from(&state, at);
        assert_eq!(
            (
                ready(BLOCK),
                ready(BLOCK + (2 << 20)),
                ready(3 * BLOCK - 10)
            ),
            (0, 2 * BLOCK - (2 << 20), 10)
        );
    }

    /// A jump back a few blocks, within the old place's read-ahead window,
    /// gives up that read-ahead too, but for the block after its own: it
    /// had three quarters of the link while the reads after the seek
    /// waited.
    #[test]
    fn a_short_jump_back_gives_up_the_read_ahead_beyond_its_next_block() {
        let gate = Gate::new(0);
        let reader = remux_reader(&gate);
        flush_after(&reader, Duration::from_secs(3));
        reader.prefetch(20 * BLOCK);
        assert!(eventually(|| pending(&reader) == [20, 21, 22, 23]));
        gate.allow(PIECE);
        reader.read(20 * BLOCK, 100).unwrap();
        // Three blocks back: block 17's window reaches 26.
        reader.read(17 * BLOCK + 100, 100).unwrap();
        let given_up = eventually(|| pending(&reader) == [17]);
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert!(given_up, "in flight: {left:?}");
    }

    /// A reader of a 64-block, 29 Mbit/s remux through `gate`: twenty
    /// seconds ahead is nine blocks.
    fn remux_reader(gate: &Gate) -> Arc<MediaReader> {
        let session = FakeClient::pattern(64 * BLOCK)
            .with_gate(gate.clone())
            .session(&FakeClient::profile("andrey"))
            .unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let length = Duration::from_secs_f64((64 * BLOCK) as f64 * 8.0 / 29e6);
        Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(length),
        ))
    }

    /// A short jump back keeps the old place's read-ahead that is mostly
    /// here and still in the new place's window: given up, its bytes were
    /// fetched again.
    #[test]
    fn a_short_jump_back_keeps_read_ahead_mostly_here() {
        let gate = Gate::new(0);
        let reader = remux_reader(&gate);
        flush_after(&reader, Duration::from_secs(3));
        reader.prefetch(20 * BLOCK);
        assert!(eventually(|| pending(&reader) == [20, 21, 22, 23]));
        gate.allow(5 << 20);
        reader.wait_until(|state| {
            (20..24).all(|at| {
                state
                    .pending
                    .get(&at)
                    .is_some_and(|f| f.arrived.len() >= 5 << 20)
            })
        });
        reader.read(20 * BLOCK, 100).unwrap();
        reader.read(17 * BLOCK + 100, 100).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert!(
            [21, 22, 23].iter().all(|at| left.contains(at)),
            "in flight: {left:?}"
        );
    }

    /// A read in the fill after a jump that stalls into an underrun ends
    /// the fill: the read-ahead refills with every fetch slot, not one
    /// block at a time, before the link is judged.
    #[test]
    fn an_underrun_in_the_fill_refills_with_every_fetch_slot() {
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let reader = remux_reader(&gate);
        flush_after(&reader, Duration::from_secs(5));
        let from = 30 * BLOCK + (2 << 20);
        reader.read(from, 100).unwrap();
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(from + PIECE, 100))
        };
        std::thread::sleep(FILL_STALL);
        let refilled = eventually(|| pending(&reader).len() == MAX_IN_FLIGHT);
        let left = pending(&reader);
        reader.set_flushing(true);
        let _ = reading.join();
        gate.allow(u64::MAX);
        assert!(refilled, "in flight: {left:?}");
    }

    /// A read in the fill after a jump on a link too slow for the file is
    /// an underrun at once: short waits read after read (700 ms each on a
    /// 3 Mbit/s link for a 4.5 Mbit/s film) hid it through the end of the
    /// file, never reporting buffering nor asking for a plan.
    #[test]
    fn a_read_in_the_fill_on_a_link_too_slow_reports_buffering_at_once() {
        // 24 MiB over 2 s is 12 MiB/s; the link carries 1.
        let (reader, _) = stalling_reader("reader-fill-slow", 1 << 20, Duration::from_secs(2));
        let reader = Arc::new(reader);
        reader.read(BLOCK - 100, 100).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = timed_read(&reader, BLOCK, &reports);
        let reported = eventually(|| !reports.lock().is_empty());
        reader.set_flushing(true);
        let (_, took) = reading.join().unwrap();
        assert!(
            reported && took.is_some_and(|took| took < FILL_STALL / 2),
            "reported after {took:?}"
        );
    }

    /// A [`timed_read`]: what it read, and when its first report came.
    type TimedRead = std::thread::JoinHandle<(Result<Vec<u8>, ReadError>, Option<Duration>)>;

    /// A read of 100 bytes from `at`, its reports pushed to `reports`,
    /// on a thread of its own; and how long after it began, timed on
    /// that thread, its first report came. Timed from the test's thread,
    /// both threads' scheduling was in it.
    fn timed_read(reader: &Arc<MediaReader>, at: u64, reports: &Arc<Mutex<Vec<u8>>>) -> TimedRead {
        let (reader, reports) = (reader.clone(), reports.clone());
        std::thread::spawn(move || {
            let asked = Instant::now();
            let mut first = None;
            let read = reader.read_reporting(at, 100, &mut |p| {
                first.get_or_insert_with(|| asked.elapsed());
                reports.lock().push(p);
            });
            (read, first)
        })
    }

    /// A reader of a 64-block film through `gate`, lasting `length`,
    /// read ahead as `tuning` says, on a link `meter` measured.
    fn tuned_reader(
        gate: &Gate,
        length: Duration,
        tuning: Tuning,
        meter: Option<Arc<crate::LinkMeter>>,
    ) -> Arc<MediaReader> {
        let mut client = FakeClient::pattern(64 * BLOCK).with_gate(gate.clone());
        if let Some(meter) = meter {
            client = client.with_meter(meter);
        }
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let _enter = crate::reader_tests::runtime().enter();
        let playback = ManagedPlayback::adopt(
            session,
            item,
            Some(Selection::default()),
            crate::PlaybackOptions::default(),
            start,
        );
        Arc::new(MediaReader::with_tuning(
            playback,
            thread_spawn(),
            Some(length),
            tuning,
        ))
    }

    /// An underrun waits for no more than the read-ahead fetches: with a
    /// one-second target, RESUME_AHEAD of a 64 Mbit/s file (four blocks)
    /// is past the read-ahead's window (the read's block and two), and
    /// an underrun after a stall in the fill waited for good.
    #[test]
    fn an_underrun_waits_for_no_more_than_the_read_ahead_fetches() {
        let gate = Gate::new(PIECE);
        // 8 MiB a second.
        let tuning = Tuning {
            target_ahead: Duration::from_secs(1),
            ..Tuning::default()
        };
        let reader = tuned_reader(&gate, Duration::from_secs(64), tuning, None);
        flush_after(&reader, Duration::from_secs(4));
        reader.read(0, 100).unwrap();
        let at = BLOCK + 2 * PIECE;
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(at, 100))
        };
        // In the fill, it is an underrun once it has waited FILL_STALL.
        std::thread::sleep(FILL_STALL + Duration::from_millis(200));
        gate.allow(u64::MAX);
        assert_eq!(reading.join().unwrap(), Ok(pattern(at, 100)));
    }

    /// On a link too slow for the file, a read in the fill reports
    /// buffering REPORT_EVERY after it began, whatever wakes it
    /// meanwhile: woken at 200 ms (a piece landing), it waited another
    /// REPORT_EVERY, and its bytes, here at 320 ms, were read without a
    /// report.
    #[test]
    fn a_wake_in_the_fill_does_not_put_off_the_buffering_report() {
        let meter = Arc::new(crate::LinkMeter::default());
        let now = Instant::now();
        meter.begin(now - Duration::from_secs(4));
        meter.received(now, 4 << 20);
        meter.end(now);
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        // 32 MiB a second; the link carries 1.
        let reader = tuned_reader(
            &gate,
            Duration::from_secs(16),
            Tuning::default(),
            Some(meter),
        );
        flush_after(&reader, Duration::from_secs(2));
        let from = 30 * BLOCK + (2 << 20);
        reader.read(from, 100).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = timed_read(&reader, from + PIECE, &reports);
        std::thread::sleep(Duration::from_millis(200));
        reader.shared.changed.notify_all();
        std::thread::sleep(Duration::from_millis(120));
        gate.allow(BEFORE_READ as u64 + 2 * PIECE);
        let _ = reading.join();
        gate.allow(u64::MAX);
        let reports = reports.lock().clone();
        assert!(!reports.is_empty(), "no buffering reported");
    }

    /// The reads after a seek, crossing into the next block on a link
    /// that carries 1.5 times the file, wait for their bytes only, even
    /// with the meter reading too slow meanwhile: in the fill one fetch
    /// is in flight, and the meter, counting it alone on Wi-Fi, read
    /// under the file's rate. Promoted to an underrun at REPORT_EVERY,
    /// a crossing read the link held up 300 ms waited for RESUME_AHEAD:
    /// 1.1-2 s of a 29 Mbit/s remux in the field.
    #[test]
    fn a_read_crossing_a_block_in_the_fill_waits_only_for_its_bytes() {
        const MIB: u64 = 1 << 20;
        // 8 MiB a second, on a link of 12 that stalls (the gate).
        let rate = (8 * MIB) as f64;
        let rtt = Duration::from_millis(5);
        let link = SimLink::new(rate * 1.5 * 8.0, rtt);
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let meter = Arc::new(crate::LinkMeter::default());
        let session = FakeClient::pattern(64 * BLOCK)
            .with_link(link)
            .with_gate(gate.clone())
            .with_meter(meter.clone())
            .session(&FakeClient::profile("andrey"))
            .unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(Duration::from_secs(64)),
        ));
        flush_after(&reader, Duration::from_secs(6));
        // The seek, 1 MiB into block 30.
        reader.read(30 * BLOCK + MIB, 100).unwrap();
        // The link stalls.
        gate.allow(0);
        // The fill's one fetch, measured alone: under the file's rate.
        let now = Instant::now();
        meter.begin(now - Duration::from_secs(4));
        meter.received(now, 4 * 6 * MIB);
        meter.end(now);
        // The player's queues filling: straight on into the next block,
        // whose bytes the link holds up 400 ms.
        let at = 31 * BLOCK + 100;
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = timed_read(&reader, at, &reports);
        std::thread::sleep(Duration::from_millis(400));
        gate.allow(u64::MAX);
        let released = Instant::now();
        let (read, reported) = reading.join().unwrap();
        let took = released.elapsed();
        // Its bytes, sharing the link piece by piece with the rest of
        // the jump's fetch, and room for a loaded machine.
        let arrive = Duration::from_secs_f64((6 * PIECE) as f64 / (rate * 1.5)) + rtt;
        let slack = Duration::from_millis(250);
        assert_eq!(
            (read, reported),
            (Ok(pattern(at, 100)), None),
            "reports: {:?}",
            reports.lock()
        );
        assert!(
            took <= arrive + slack,
            "took {took:?} once the link went on; the bytes {arrive:?}"
        );
    }

    /// The field's timeline after a seek, on Wi-Fi: a 29 Mbit/s remux, a
    /// link of 120 Mbit/s with an 80 ms round trip, and the player's
    /// loader reading 256 KiB at a time as fast as the bytes come, as
    /// ExoPlayer does with tens of seconds of buffer to fill. It reads
    /// past the fill within 1.5 s, seconds ahead of playback, and the
    /// first read there that waits is no underrun of the player's: it
    /// waits for its own bytes. Taken for one, it waited for RESUME_AHEAD
    /// (14.5 MB) on a link the read-ahead then split four ways: 1.4-1.7 s
    /// at the read 2.6 s after the seek, 1.1-1.2 MB into the next block.
    #[test]
    fn a_loader_reading_ahead_after_a_seek_waits_only_for_its_bytes() {
        let bitrate = 29e6 / 8.0;
        let link = SimLink::new(120e6, Duration::from_millis(80));
        let session = FakeClient::pattern(64 * BLOCK)
            .with_link(link)
            .session(&FakeClient::profile("andrey"))
            .unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(Duration::from_secs_f64((64 * BLOCK) as f64 / bitrate)),
        ));
        flush_after(&reader, Duration::from_secs(10));
        // The seek, near the end of block 30, as in the field.
        let mut at = 30 * BLOCK + BLOCK - (400 << 10);
        let seek = Instant::now();
        let mut longest = (Duration::ZERO, 0);
        let mut reported = Vec::new();
        while seek.elapsed() < Duration::from_secs(4) {
            let asked = Instant::now();
            let read = reader
                .read_reporting(at, 256 << 10, &mut |p| reported.push(p))
                .unwrap();
            let took = asked.elapsed();
            // The seek's own first read pays the open.
            if at > 30 * BLOCK + BLOCK && took > longest.0 {
                longest = (took, at);
            }
            at += read.len() as u64;
        }
        let (took, where_) = longest;
        assert!(
            took < Duration::from_millis(250) && reported.is_empty(),
            "longest read {took:?} at block {} + {} KiB, {} KiB read in 4 s; reports {reported:?}",
            where_ / BLOCK,
            (where_ % BLOCK) >> 10,
            (at - 30 * BLOCK) >> 10,
        );
    }

    /// A block's missing head that ends and joins in the fill goes on
    /// with the read-ahead: started by a top-up that stopped at it, it
    /// was the last fetch, and nothing started the block after it.
    #[test]
    fn a_heads_end_goes_on_with_the_read_ahead() {
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK), 64);
        let base = 4 << 20;
        {
            let mut state = reader.shared.lock();
            let block = |index: u64, base: usize| {
                let from = index * BLOCK + base as u64;
                Arc::new(Block {
                    base,
                    bytes: pattern(from, BLOCK - base as u64),
                })
            };
            state.blocks.insert(30, block(30, 0));
            state.blocks.insert(31, block(31, base));
            state.jumped_at = Some(30 * BLOCK);
            state.filling = true;
            state.reading = Some(30);
            state.last_block = Some(30);
            reader.shared.top_up(&reader.shared, &mut state, 30);
            assert!(state.heads.contains_key(&31), "no head of block 31");
        }
        let joined = eventually(|| {
            reader
                .shared
                .lock()
                .blocks
                .get(&31)
                .is_some_and(|b| b.base == 0)
        });
        let read_ahead = eventually(|| {
            let state = reader.shared.lock();
            state.pending.contains_key(&32) || state.blocks.contains_key(&32)
        });
        assert_eq!((joined, read_ahead), (true, true));
    }

    /// An underrun past the fill whose jump's block is still arriving
    /// lets go of that block's hold: kept, every top-up through the
    /// underrun returned at once, and the fetch slots sat idle.
    #[test]
    fn an_underrun_past_the_fill_lets_go_of_its_hold() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        reader.read(30 * BLOCK, 100).unwrap();
        let held = reader.shared.lock().holding;
        // As if block 31 had been read: the next read is past the fill,
        // and an underrun.
        reader.shared.lock().last_block = Some(31);
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(32 * BLOCK, 100))
        };
        let read_ahead = eventually(|| pending(&reader).contains(&33));
        let left = pending(&reader);
        reader.set_flushing(true);
        let _ = reading.join();
        gate.allow(u64::MAX);
        assert_eq!(held, Some(30));
        assert!(read_ahead, "in flight: {left:?}");
    }

    /// A far read whose bytes are here (the demuxer going back to the
    /// header) takes the read-ahead hold from the place reading left: kept,
    /// every top-up from the header waited for that block.
    #[test]
    fn a_jump_to_bytes_here_takes_the_hold_from_the_old_place() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        reader.read(0, 100).unwrap();
        reader.read(30 * BLOCK, 100).unwrap();
        assert_eq!(reader.shared.lock().holding, Some(30));
        reader.read(200, 100).unwrap();
        let holding = reader.shared.lock().holding;
        gate.allow(u64::MAX);
        assert_ne!(holding, Some(30));
    }

    /// In the fill after a jump, a block already in flight at the jump
    /// holds the next one too: the read-ahead started the block after it
    /// with it barely begun.
    #[test]
    fn in_the_fill_a_block_already_in_flight_holds_the_next() {
        const MIB: u64 = 1 << 20;
        let gate = Gate::new(0);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        reader.prefetch(31 * BLOCK);
        assert!(eventually(|| pending(&reader) == [31, 32, 33]));
        // The jump's fetch is 2.25 MiB, from 5.75 MiB in: nearly here at
        // 1.75 MiB, when block 31 has 2 MiB of 8.
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(30 * BLOCK + 6 * MIB, 100))
        };
        assert!(eventually(|| pending(&reader) == [30, 31]));
        gate.allow(2 * MIB);
        reading.join().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert_eq!(left, [30, 31]);
    }

    /// A jump's hold holds its own read-ahead only: a resume's expected
    /// place is fetched meanwhile, as the header and index are read.
    #[test]
    fn a_jumps_hold_lets_the_expected_place_be_fetched() {
        let gate = Gate::new(0);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(30 * BLOCK, 100));
        }
        assert!(eventually(|| reader.shared.lock().holding == Some(30)));
        reader.expect(50 * BLOCK);
        let fetched = eventually(|| pending(&reader).contains(&50));
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert!(fetched, "in flight: {left:?}");
    }

    /// The first read of the block after a jump's waits for its own bytes:
    /// that block's fetch starts late (the jump's holds it), and the
    /// player filling its queues gets there before RESUME_AHEAD of it is
    /// here. As an underrun it waited 1-1.1 s on a 29 Mbit/s file.
    #[test]
    fn a_read_into_the_block_after_a_jump_waits_only_for_its_own_bytes() {
        const MIB: u64 = 1 << 20;
        // The jump's fetch is 1.25 MiB, from 6.75 MiB in.
        let gate = Gate::new(5 * MIB / 4);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        let jump = 30 * BLOCK + 7 * MIB;
        reader.read(jump, BLOCK - 7 * MIB).unwrap();
        // Past RESUME_AHEAD of this film (2.25 MB) from the jump.
        let at = 31 * BLOCK + 2 * MIB;
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(at, 100))
        };
        // Waiting on block 31, not yet started.
        let waited = eventually(|| reader.shared.lock().waiting.contains_key(&31));
        // Its own bytes, and no more of the block.
        gate.allow(2 * MIB + PIECE);
        let read = reading.join().unwrap();
        gate.allow(u64::MAX);
        assert_eq!((waited, read), (true, Ok(pattern(at, 100))));
    }

    /// Past the block after a jump's and RESUME_AHEAD from it, a read
    /// that catches the fetching up once playback can have got there is
    /// an underrun as ever: playback outran the read-ahead.
    #[test]
    fn two_blocks_after_a_jump_a_wait_is_an_underrun() {
        const MIB: u64 = 1 << 20;
        // Each body's first 4 MiB: all of the jump's (1.25 MiB, from
        // 6.75 MiB in), the first 4 MiB of blocks 31 and 32.
        let gate = Gate::new(4 * MIB);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        let jump = 30 * BLOCK + 7 * MIB;
        // Two reads, so the jump stays block 30's: one read through both
        // blocks takes 31 for a jump too, its reads not committed yet.
        reader.read(jump, BLOCK - 7 * MIB).unwrap();
        reader.read(31 * BLOCK, 4 * MIB).unwrap();
        // Nothing more of any body: block 32's fetch brings nothing.
        gate.allow(0);
        // The film played on from the jump as far as the read: read at
        // once, it is the player's loader ahead of playback, not an
        // underrun (a_loader_reading_ahead_after_a_seek_waits_only_for_its_bytes).
        let at = 32 * BLOCK + 5 * MIB;
        let played = Duration::from_secs_f64((at - jump) as f64 / FILM_RATE);
        reader.shared.lock().jumped_when = Instant::now().checked_sub(played);
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = timed_read(&reader, at, &reports);
        // At once, not after FILL_STALL, as a read in the fill would.
        let reported = eventually(|| !reports.lock().is_empty());
        reader.set_flushing(true);
        let (read, took) = reading.join().unwrap();
        gate.allow(u64::MAX);
        assert_eq!((reported, read), (true, Err(ReadError::Flushing)));
        assert!(
            took.is_some_and(|took| took < FILL_STALL / 2),
            "reported after {took:?}"
        );
    }

    /// The reads after a jump's first, in its block, wait for their own
    /// bytes only: the demuxer reading as they arrive is not playback that
    /// outran the fetching. As an underrun, the second 256 KiB after a
    /// seek waited for RESUME_AHEAD of playback (14.5 MB of a 29 Mbit/s
    /// file, over a second of an 80 Mbit/s LAN), where it took 10-20 ms
    /// when the whole block came at once.
    #[test]
    fn a_read_after_a_jump_waits_only_for_its_own_bytes() {
        // The gate counts from the fetch's start, BEFORE_READ before the
        // jump's read.
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        let from = 30 * BLOCK + (2 << 20);
        reader.read(from, 100).unwrap();
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(from + PIECE, 100))
        };
        std::thread::sleep(Duration::from_millis(100));
        let waited = !reading.is_finished();
        // Its own bytes, and no more of the block.
        gate.allow(BEFORE_READ as u64 + 2 * PIECE);
        let read = reading.join().unwrap();
        gate.allow(u64::MAX);
        assert_eq!((waited, read), (true, Ok(pattern(from + PIECE, 100))));
    }

    /// A read after a jump that waits a second for its bytes is a stall
    /// all the same: it reports buffering, and a link too slow for the
    /// file is found out.
    #[test]
    fn a_read_after_a_jump_that_stalls_reports_buffering() {
        let gate = Gate::new(BEFORE_READ as u64 + PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        let from = 30 * BLOCK + (2 << 20);
        reader.read(from, 100).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = {
            let (reader, reports) = (reader.clone(), reports.clone());
            std::thread::spawn(move || {
                reader.read_reporting(from + PIECE, 100, &mut |p| reports.lock().push(p))
            })
        };
        let reported = eventually(|| !reports.lock().is_empty());
        reader.set_flushing(true);
        let read = reading.join().unwrap();
        gate.allow(u64::MAX);
        assert_eq!((reported, read), (true, Err(ReadError::Flushing)));
    }

    /// A far read whose bytes are already here is a jump too: the
    /// demuxer going back to the header, which stays, while the rest of
    /// its block is still arriving. Its next read waits for its own
    /// bytes, not for an underrun's.
    #[test]
    fn a_jump_to_bytes_already_here_is_a_jump_too() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        reader.read(0, 100).unwrap();
        reader.read(30 * BLOCK, 100).unwrap();
        // Block 0's first piece is here; its next is not.
        reader.read(100, 100).unwrap();
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(PIECE + 10, 100))
        };
        std::thread::sleep(Duration::from_millis(100));
        gate.allow(2 * PIECE);
        let read = reading.join().unwrap();
        gate.allow(u64::MAX);
        assert_eq!(read, Ok(pattern(PIECE + 10, 100)));
    }

    /// A jump whose fetch is nearly here holds no read-ahead, nor leaves
    /// the hold of the jump before it: the read-ahead from a place near a
    /// block's end waited for the header block to come.
    #[test]
    fn a_jump_nearly_here_holds_no_read_ahead() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        reader.read(0, 100).unwrap();
        assert_eq!(pending(&reader), [0]);
        {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(31 * BLOCK - 100, 100));
        }
        // The next block at once, one at a time in the fill after a jump.
        let ahead = eventually(|| pending(&reader) == [0, 30, 31]);
        let left = pending(&reader);
        gate.allow(u64::MAX);
        assert!(ahead, "in flight: {left:?}");
    }

    /// A read waiting on a block whose fetch was replaced by one starting
    /// after it (`failed`: its own fetch failed, and another read fetched
    /// the block again further in) still gets its bytes: it hung, as
    /// only a block neither here nor arriving was fetched again.
    fn a_read_whose_fetch_was_replaced(failed: bool) {
        let gate = Gate::new(0);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(3));
        let at = 30 * BLOCK + (1 << 20);
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(at, 100))
        };
        assert!(eventually(|| pending(&reader).contains(&30)));
        {
            let shared = &reader.shared;
            let mut state = shared.lock();
            let fetch = state.pending.remove(&30).unwrap();
            fetch.cancel.notify_one();
            if failed {
                state
                    .failed
                    .insert(30, BackendError::Unreachable("connection lost".into()));
            }
            // What another reader's read at 5 MiB does.
            shared.demand(shared, &mut state, 30, 5 << 20);
        }
        reader.shared.changed.notify_all();
        std::thread::sleep(Duration::from_millis(100));
        gate.allow(u64::MAX);
        let other = reader.read(30 * BLOCK + (5 << 20), 100);
        let read = reading.join().unwrap();
        assert_eq!(
            (read, other),
            (
                Ok(pattern(at, 100)),
                Ok(pattern(30 * BLOCK + (5 << 20), 100))
            )
        );
    }

    #[test]
    fn a_read_whose_fetch_another_replaced_further_in_gets_its_bytes() {
        a_read_whose_fetch_was_replaced(false);
    }

    #[test]
    fn a_read_whose_fetch_failed_and_another_restarted_further_in_gets_its_bytes() {
        a_read_whose_fetch_was_replaced(true);
    }

    /// An underrun whose RESUME_AHEAD reaches into a block a seek fetched
    /// from part way fetches that block's head: what is ready stopped at
    /// the gap, and nothing fetched it, so the read waited for good.
    #[test]
    fn an_underrun_into_a_block_fetched_from_part_way_fetches_its_head() {
        const MIB: u64 = 1 << 20;
        // Block 31's fetch is 3.25 MiB, from 4.75 MiB in.
        let gate = Gate::new(13 * MIB / 4);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        reader.read(31 * BLOCK + 5 * MIB, 100).unwrap();
        reader.wait_until(|state| state.blocks.contains_key(&31));
        // Playback goes back to block 30, and catches up with its fetch
        // half a MiB before its end: 2.25 MB of this film reach into 31.
        reader.read(30 * BLOCK, 100).unwrap();
        let at = 30 * BLOCK + 15 * MIB / 2;
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(at, 100))
        };
        std::thread::sleep(Duration::from_millis(100));
        gate.allow(u64::MAX);
        assert_eq!(reading.join().unwrap(), Ok(pattern(at, 100)));
    }

    /// How long the first 256 KiB after a jump take on a LAN (80 Mbit/s,
    /// 5 ms), with the read-ahead of where playback was still on the link.
    fn first_bytes_after_a_jump() -> (Result<Vec<u8>, ReadError>, Vec<u8>, Duration) {
        let link = SimLink::new(80e6, Duration::from_millis(5));
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_link(link), 64);
        let first = Instant::now();
        reader.read(0, 256 << 10).unwrap();
        let first = first.elapsed();
        let at = 30 * BLOCK + 4_321;
        let started = Instant::now();
        let read = reader.read(at, 256 << 10);
        let took = started.elapsed();
        eprintln!("first read {first:?}, after the jump {took:?}");
        (read, pattern(at, 256 << 10), took)
    }

    /// The goal for a seek on a LAN: its first 256 KiB in under 100 ms.
    /// Wall-clock, so a loaded machine misses it: run by hand,
    /// `--run-ignored only`.
    #[test]
    #[ignore = "a measurement"]
    fn the_first_bytes_after_a_jump_arrive_within_100_ms() {
        let (read, want, took) = first_bytes_after_a_jump();
        assert_eq!(read, Ok(want));
        assert!(took < Duration::from_millis(100), "took {took:?}");
    }

    /// The same, against a bound no loaded machine misses: a jump's read
    /// waiting for its whole block, or behind the old read-ahead's
    /// blocks, takes seconds of this link.
    #[test]
    fn the_first_bytes_after_a_jump_do_not_wait_for_the_old_read_ahead() {
        let (read, want, took) = first_bytes_after_a_jump();
        assert_eq!(read, Ok(want));
        assert!(took < Duration::from_millis(900), "took {took:?}");
    }

    /// A playback the server ended is started again by the first fetch to
    /// find out, once. A jump giving up that fetch half-way through the
    /// restart left it half done: its resume counted, its new playback
    /// never swapped in, and the jump's own fetch started another.
    #[test]
    fn a_jump_does_not_cancel_a_playback_restart_half_way() {
        let gate = Gate::new(0);
        let client = FakeClient::pattern(64 * BLOCK).with_start_gate(gate.clone());
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        // A handle the fake never issued reads as expired.
        let stale = PlaybackStart {
            handle: PlaybackHandle("long-gone".into()),
            plan: direct_plan(),
            size: 64 * BLOCK,
            chosen: None,
            epoch: 0,
            markers: Vec::new(),
            duration: None,
            wan: None,
            seen_path: None,
        };
        let length = Duration::from_secs_f64((64 * BLOCK) as f64 / FILM_RATE);
        let reader = Arc::new(MediaReader::for_test(
            session.clone(),
            item,
            Selection::default(),
            stale,
            thread_spawn(),
            Some(length),
        ));
        flush_after(&reader, Duration::from_secs(5));
        // Read-ahead far from where the jump lands, its restart held.
        reader.prefetch(10 * BLOCK);
        assert!(eventually(|| session.starts() == 1));
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(30 * BLOCK, 100))
        };
        assert!(eventually(|| pending(&reader).contains(&30)));
        gate.allow(u64::MAX);
        // The restart moved the playback on: the read says so.
        let read = reading.join().unwrap();
        assert_eq!(
            (read, session.starts()),
            (Err(ReadError::Backend(BackendError::Replanned)), 1)
        );
    }

    /// Reading went on from a jump while an old fetch was still
    /// arriving: that fetch's end queues no read-ahead from where reading
    /// was before it, nor more than the fill after the jump takes, one
    /// block at a time.
    #[test]
    fn a_fetch_ending_after_a_jump_reads_ahead_from_the_jump() {
        const MIB: u64 = 1 << 20;
        let gate = Gate::new(5 * MIB / 4);
        // The last block, 1.5 MiB, ends while the jump's fetch (1.75 MiB,
        // from 256 KiB before its read) is still arriving.
        let len = 64 * BLOCK + 3 * MIB / 2;
        let (reader, _) = film_reader(FakeClient::pattern(len).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        // Read with its bytes here, not as a jump that holds the
        // read-ahead.
        reader.prefetch(0);
        assert!(eventually(|| pending(&reader) == [0, 1, 2]));
        reader.prefetch(64 * BLOCK);
        assert!(eventually(|| pending(&reader) == [0, 1, 2, 64]));
        reader.wait_until(|state| state.pending.get(&0).is_some_and(|f| !f.arrived.is_empty()));
        reader.read(0, 100).unwrap();
        let at = 30 * BLOCK + 13 * MIB / 2;
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read(at, 100))
        };
        // Blocks 1 and 2 given up, 30 and, once it is nearly here, its
        // read-ahead started.
        assert!(eventually(|| pending(&reader) == [0, 30, 31, 64]));
        gate.allow(3 * MIB / 2);
        reader.wait_until(|state| state.blocks.contains_key(&64));
        std::thread::sleep(Duration::from_millis(100));
        let after = pending(&reader);
        gate.allow(u64::MAX);
        assert_eq!(reading.join().unwrap(), Ok(pattern(at, 100)));
        assert_eq!(after, [0, 30, 31]);
    }

    /// In the fill after a jump, the read-ahead comes one block at a time,
    /// each started once the one before is nearly here: the reads after
    /// a seek go through the next block at the link's rate, not a third of
    /// it.
    #[test]
    fn in_the_fill_after_a_jump_the_read_ahead_comes_one_block_at_a_time() {
        const MIB: u64 = 1 << 20;
        // The jump's fetch is 4.25 MiB, from 3.75 MiB in.
        let gate = Gate::new(4 * MIB);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        reader.read(30 * BLOCK + 4 * MIB, 100).unwrap();
        let one = eventually(|| pending(&reader) == [30, 31]);
        std::thread::sleep(Duration::from_millis(100));
        let first = pending(&reader);
        // Block 31 nearly here: 32 follows.
        gate.allow(BLOCK - LAST_STRETCH as u64);
        let next = eventually(|| pending(&reader) == [31, 32]);
        let then = pending(&reader);
        gate.allow(u64::MAX);
        assert!(one && first == [30, 31], "in flight: {first:?}");
        assert!(next, "in flight: {then:?}");
    }

    /// The server sent less of a block than the file's size promised:
    /// a read waiting on the rest through an underrun is told, not left
    /// waiting for bytes no fetch will bring.
    #[test]
    fn a_block_that_ends_short_fails_the_read_waiting_on_it() {
        let gate = Gate::new(PIECE);
        let client = FakeClient::pattern(2 * BLOCK)
            .with_gate(gate.clone())
            .ending_at(1 << 20);
        let (reader, _) = film_reader(client, 2);
        flush_after(&reader, Duration::from_secs(5));
        // Answered from the first piece, the block still on its way.
        reader.read(0, 100).unwrap();
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || reader.read((1 << 20) + 10, 100))
        };
        gate.allow(u64::MAX);
        assert!(matches!(
            reading.join().unwrap(),
            Err(ReadError::Backend(BackendError::Protocol(_)))
        ));
    }

    /// A read of far more than arrives makes room as the bytes come, not
    /// for the whole range first: asked for 64 TiB of a file that says it
    /// is larger and sends 1 MiB, it ends with the short read, and the
    /// process is not aborted by an allocation it cannot have.
    #[test]
    fn a_huge_read_makes_room_only_for_what_arrives() {
        let client = FakeClient::pattern(1 << 50).ending_at(1 << 20);
        let (reader, _) = film_reader(client, 2);
        assert!(matches!(
            reader.read(0, 1 << 46),
            Err(ReadError::Backend(BackendError::Protocol(_)))
        ));
    }

    /// An underrun waits for [`RESUME_AHEAD`] beyond where it reads, not
    /// from its block's start: 6 MiB already read of a block are not
    /// playback ready ahead.
    #[test]
    fn an_underrun_counts_only_the_bytes_ahead_of_its_read() {
        let at = 6 << 20;
        let gate = Gate::new(at);
        let (reader, _) = film_reader(FakeClient::pattern(2 * BLOCK).with_gate(gate.clone()), 2);
        flush_after(&reader, Duration::from_secs(5));
        assert_eq!(reader.read(0, at).map(|b| b.len() as u64), Ok(at));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = {
            let (reader, reports) = (reader.clone(), reports.clone());
            std::thread::spawn(move || {
                reader.read_reporting(at, 100, &mut |p| reports.lock().push(p))
            })
        };
        // Waiting through its underrun: let through before, its bytes made
        // the read no underrun at all.
        assert!(eventually(|| !reports.lock().is_empty()));
        // Its own bytes arrive; 4 s of this film (2.25 MB) has not.
        gate.allow(at + PIECE);
        reader.wait_until(|state| {
            state
                .pending
                .get(&0)
                .is_some_and(|fetch| fetch.arrived.len() as u64 >= at + PIECE)
        });
        std::thread::sleep(Duration::from_millis(200));
        let waited = !reading.is_finished();
        gate.allow(u64::MAX);
        assert_eq!(
            (waited, reading.join().unwrap()),
            (true, Ok(pattern(at, 100)))
        );
    }

    /// An underrun reports its progress when it changes, or every
    /// [`REPORT_EVERY`]: not once per piece that lands, hundreds a second
    /// on a fast link.
    #[test]
    fn an_underrun_reports_buffering_when_it_changes() {
        let gate = Gate::new(PIECE);
        // 64 MiB over 6.4 s: 4 s is 40 MB, so a piece is under 1%.
        let size = 8 * BLOCK;
        let client = FakeClient::pattern(size).with_gate(gate.clone());
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = Arc::new(MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(Duration::from_secs_f64(size as f64 / 10e6)),
        ));
        flush_after(&reader, Duration::from_secs(10));
        // Read with its bytes here, not as a jump: the reads after a jump
        // in its block fill the player's buffer, and are no underrun.
        reader.prefetch(0);
        reader.wait_until(|state| state.pending.get(&0).is_some_and(|f| !f.arrived.is_empty()));
        reader.read(0, 100).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reading = {
            let (reader, reports) = (reader.clone(), reports.clone());
            std::thread::spawn(move || {
                reader.read_reporting(PIECE, 100, &mut |p| reports.lock().push(p))
            })
        };
        // Waiting through its underrun: let through before, its bytes made
        // the read no underrun at all.
        assert!(eventually(|| !reports.lock().is_empty()));
        for k in 2..=41 {
            gate.allow(k * PIECE);
            reader.wait_until(|state| {
                state
                    .pending
                    .get(&0)
                    .is_some_and(|fetch| fetch.arrived.len() as u64 >= k * PIECE)
            });
        }
        reader.set_flushing(true);
        let read = reading.join().unwrap();
        let reports = reports.lock().clone();
        gate.allow(u64::MAX);
        assert_eq!(read, Err(ReadError::Flushing));
        // 40 pieces are 6% of the target: seven values, and one a
        // REPORT_EVERY however slow the machine.
        assert!(reports.len() < 20, "{} reports: {reports:?}", reports.len());
    }

    /// A dropped reader gives up its fetches: the old reader of a seek
    /// or a re-plan does not go on pulling blocks no one reads.
    #[test]
    fn a_dropped_reader_gives_up_its_fetches() {
        let gate = Gate::new(BLOCK - LAST_STRETCH as u64);
        let (reader, session) =
            film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        reader.read(0, 100).unwrap();
        assert!(eventually(|| pending(&reader) == [0, 1, 2]));
        drop(reader);
        let bodies = || session.bodies.load(std::sync::atomic::Ordering::SeqCst);
        let given_up = eventually(|| bodies() == 0);
        let left = bodies();
        gate.allow(u64::MAX);
        assert!(given_up, "{left} bodies still arriving");
    }

    /// A block's body that breaks part-way is asked for again from where
    /// it broke, and the block comes out whole.
    #[test]
    fn a_body_that_breaks_is_asked_for_again_from_where_it_broke() {
        let broke = 3 * PIECE + 100;
        let client = FakeClient::pattern(2 * BLOCK).with_breaks(vec![Some(broke), None]);
        let (reader, session) = film_reader(client, 2);
        flush_after(&reader, Duration::from_secs(5));
        let read = reader.read(0, BLOCK);
        let opens = session.opens.lock().clone();
        assert_eq!(read, Ok(pattern(0, BLOCK)));
        assert_eq!(opens.get(..2), Some(&[0, broke][..]));
    }

    /// A body that breaks before any byte is asked for once more; when
    /// that one brings none either, the read fails.
    #[test]
    fn a_body_that_breaks_at_once_fails_after_one_retry() {
        let client = FakeClient::pattern(2 * BLOCK).with_breaks(vec![Some(0)]);
        let (reader, session) = film_reader(client, 2);
        flush_after(&reader, Duration::from_secs(5));
        let read = reader.read(0, 100);
        let opens = session.opens.lock().iter().filter(|o| **o == 0).count();
        assert_eq!(
            (read, opens),
            (
                Err(ReadError::Backend(BackendError::Unreachable(
                    "connection lost".into()
                ))),
                2
            )
        );
    }

    /// A fetch given up writes nothing more: when its block is fetched
    /// again, the old fetch's later pieces never land in the new one.
    #[test]
    fn a_given_up_fetch_never_writes_into_its_successor() {
        let gate = Gate::new(PIECE);
        let (reader, _) = film_reader(FakeClient::pattern(64 * BLOCK).with_gate(gate.clone()), 64);
        flush_after(&reader, Duration::from_secs(5));
        reader.read(10 * BLOCK, 100).unwrap();
        let first = reader.shared.lock().pending.get(&10).map(|f| f.id);
        // A jump far away gives block 10's fetch up; one back fetches it
        // again.
        reader.read(40 * BLOCK, 100).unwrap();
        assert!(eventually(|| !pending(&reader).contains(&10)));
        reader.read(10 * BLOCK + 200, 100).unwrap();
        let second = reader.shared.lock().pending.get(&10).map(|f| f.id);
        assert_ne!(first, second);
        gate.allow(u64::MAX);
        reader.wait_until(|state| state.blocks.contains_key(&10));
        let block = reader.shared.lock().blocks.get(&10).cloned().unwrap();
        assert!(
            block.base == 0 && block.bytes == pattern(10 * BLOCK, BLOCK),
            "block 10 is not its bytes"
        );
    }

    /// Bytes a second of reading 12 blocks in order as fast as `bits` a
    /// second with a round trip of `rtt` carries them, from the third
    /// block on (the start is a jump's).
    fn sequential_rate(bits: f64, rtt: Duration) -> f64 {
        let blocks = 12;
        let link = SimLink::new(bits, rtt);
        let (reader, _) = film_reader(FakeClient::pattern(blocks * BLOCK).with_link(link), blocks);
        let mut at = 0;
        let mut from = None;
        while at < blocks * BLOCK {
            if at == 2 * BLOCK {
                from = Some((Instant::now(), at));
            }
            at += reader.read(at, 256 << 10).unwrap().len() as u64;
        }
        let (started, from) = from.unwrap();
        (at - from) as f64 / started.elapsed().as_secs_f64()
    }

    /// Reading in order keeps a fast link full. Seconds of link: run by
    /// hand, `--run-ignored only`, to compare a change's rate.
    #[test]
    #[ignore = "seconds of simulated link; a measurement"]
    fn reading_in_order_fills_a_100_mbit_link() {
        let rate = sequential_rate(100e6, Duration::from_millis(5)) * 8.0;
        eprintln!("100 Mbit/s, 5 ms: {:.1} Mbit/s", rate / 1e6);
        assert!(rate >= 0.9 * 100e6, "{rate}");
    }

    #[test]
    #[ignore = "seconds of simulated link; a measurement"]
    fn reading_in_order_fills_a_100_mbit_link_far_away() {
        let rate = sequential_rate(100e6, Duration::from_millis(50)) * 8.0;
        eprintln!("100 Mbit/s, 50 ms: {:.1} Mbit/s", rate / 1e6);
        assert!(rate >= 0.9 * 100e6, "{rate}");
    }

    #[test]
    fn an_empty_file_with_a_length_has_a_status() {
        let (_dir, path, _) = media_file("reader-empty", 0);
        let client = FakeClient::new(Some(path));
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let reader = MediaReader::for_test(
            session,
            item,
            Selection::default(),
            start,
            thread_spawn(),
            Some(Duration::from_secs(60)),
        );
        assert_eq!(reader.status().ready, None);
    }

    /// The app lets go of a direct play as sf-linux does: its controller
    /// first, with the last position said, then the futures the controller
    /// gave its main loop, then its reader, its fetches still opening their
    /// reads. The playback goes with them: the last position and the stop
    /// reach the server, and nothing starts it again. The fetches held it
    /// while their opens were on the link: no stop came, and a re-plan
    /// started it again from an older place.
    #[test]
    fn a_playback_let_go_with_reads_opening_stops_where_it_was() {
        use crate::driver::{LocalSpawn, PlaybackController, PlaybackDriver};
        use futures_util::future::LocalBoxFuture;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct NoPlayer;
        impl PlaybackDriver for NoPlayer {
            fn load(&self, _: crate::Playback, _: Option<Duration>) {}
            fn play(&self) {}
            fn pause(&self) {}
            fn seek(&self, _: Duration) {}
            fn stop_and_wait(&self) -> LocalBoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn failed(&self, _: BackendError) {}
        }

        let (_dir, path, _) = media_file("reader-let-go", 3 * BLOCK as usize);
        let gate = Gate::new(0);
        let client = FakeClient::new(Some(path)).with_open_gate(gate.clone());
        let session = client.session(&FakeClient::profile("andrey")).unwrap();
        let item = MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap();
        let start = ready(session.start_playback(&item, None, None)).unwrap();
        let playback = session.clone().adopt(start.handle, 0);
        let reader = MediaReader::new(
            playback.clone(),
            thread_spawn(),
            Some(Duration::from_secs(60)),
        );
        reader.prefetch(0);

        let queued: Rc<RefCell<Vec<LocalBoxFuture<'static, ()>>>> = Rc::default();
        let spawn: LocalSpawn = {
            let queued = queued.clone();
            Rc::new(move |future| queued.borrow_mut().push(future))
        };
        let controller = PlaybackController::new(playback, Rc::new(NoPlayer), spawn, None, true);
        controller
            .set_state(crate::PlayerState::Playing {
                pos: Duration::from_millis(2_400_270),
            })
            .unwrap();
        // A pause is said at once: the position the drop must send.
        controller
            .set_state(crate::PlayerState::Paused {
                pos: Duration::from_millis(2_406_400),
            })
            .unwrap();
        drop(controller);
        queued.borrow_mut().clear();
        drop(reader);

        let deadline = Instant::now() + Duration::from_secs(2);
        let wanted = ["progress:2406400".to_string(), "stop:1".to_string()];
        while Instant::now() < deadline && *session.sent.lock() != wanted {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Sent while the opens are still on the link.
        let sent = session.sent.lock().clone();
        // The opens let through now: they must start nothing again.
        gate.allow(u64::MAX);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!((sent, session.starts()), (wanted.to_vec(), 1));
    }
}
