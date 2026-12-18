//! Tracks kept from listening: a playback of a track writes the
//! bytes its reads bring into a part ([`PartSink`]), and once the whole
//! file is here it becomes an entry held by the cache (`listening`), with
//! no second transfer.
//!
//! What is kept is what was streamed: the file itself for a direct play
//! (range reads, in any order, as the player seeks), the conversion's
//! output for a progressive one (in order, from its start; a seek starts
//! a new encode and nothing is kept of it), or an HLS remux's segments as
//! the HLS bridge serves them to AVPlayer (the init segment, then every
//! media segment in order, one encode's: together a fragmented MP4 of
//! the whole track). A track skipped part-way, or an HLS play that skipped
//! a segment, leaves nothing: its part is removed with the playback. A
//! part is never gone on with after the client stops (the ranges are not
//! saved): the manager removes them all at its start.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use spoolframe_protocol::PlaybackPlan;
use spoolframe_protocol::downloads::{DownloadFile, DownloadSource, DownloadTracks, FileTracks};
use spoolframe_types::{Container, Delivery, Item, MediaId, MediaTracks};
use tokio::sync::mpsc;

use super::store::{EntryKind, Hold, Store, kept_key};
use super::writer::BlockWriter;
use super::{DownloadPhase, LocalWatch, Shared, manager, music, now};
use crate::{Chunk, PlaybackOptions, Session};

/// What a track's playback keeps of it.
pub(crate) struct Keeper {
    shared: Arc<Shared>,
    session: Session,
    id: MediaId,
    /// The encode began at the track's start: its output is the whole
    /// track.
    from_start: bool,
    /// How the playback is delivered, set once it is open ([`Keeper::attach`]).
    kind: OnceLock<Kind>,
    /// Given up on, or kept: nothing more is taken. Read without the lock,
    /// so a read that brings nothing to keep costs nothing; shared with
    /// the playback's [`SegmentFeed`].
    done: Arc<AtomicBool>,
    /// How many media segments an HLS play's media playlist lists, once it
    /// was read; 0 before.
    segments: AtomicUsize,
    state: tokio::sync::Mutex<State>,
}

/// How a playback is delivered, as the keeper takes its reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The file as it is: range reads.
    Direct(Container),
    /// A conversion's output, streamed in order.
    Progressive(Container),
    /// The server's HLS: its segments, fragmented MP4.
    Hls,
    /// Nothing this keeps.
    Other,
}

impl Kind {
    fn of(plan: &PlaybackPlan) -> Self {
        match plan {
            PlaybackPlan::Direct { container, .. } => Kind::Direct(*container),
            PlaybackPlan::Converted {
                delivery: Delivery::Progressive,
                container,
                ..
            } => Kind::Progressive(*container),
            PlaybackPlan::Converted {
                delivery: Delivery::Hls,
                ..
            } => Kind::Hls,
            _ => Kind::Other,
        }
    }

    /// What the kept file is: the server's HLS segments are always
    /// fragmented MP4.
    fn container(self) -> Container {
        match self {
            Kind::Direct(container) | Kind::Progressive(container) => container,
            Kind::Hls | Kind::Other => Container::Mp4,
        }
    }
}

enum State {
    /// Nothing read yet.
    Idle,
    /// Writing the part; `order` says where each read goes.
    Writing { sink: Box<PartSink>, order: Order },
    /// Kept, here: reads are played from it.
    Kept(PathBuf),
    /// Given up on: nothing more is written.
    Over,
}

/// Where a play's reads go in its file.
enum Order {
    /// Direct reads, at their own offsets, in any order.
    Direct,
    /// A conversion's output from its start, in encode `epoch`.
    Progressive { epoch: u32 },
    /// HLS segments, in order from the init segment.
    Segments(SegmentOrder),
}

/// The part a play's bytes are written to, and how it ends: kept
/// ([`Keeper::keep`]), or removed.
struct PartSink {
    writer: BlockWriter,
    part: PathBuf,
    container: Container,
    /// The file as it is (a direct play), not a conversion's output.
    direct: bool,
}

impl PartSink {
    /// Remove the part, on the blocking pool: it may still be there once
    /// this returns. Each part's name is its own ([`Keeper::part`]), so no
    /// other play's goes with it; one a shutdown leaves is removed at the
    /// manager's next start.
    fn abort(&self) {
        let part = self.part.clone();
        let remove = move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (PartSink::abort), or a thread with no runtime"
            )]
            let _ = std::fs::remove_file(part);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            // No runtime: this thread is no async one.
            Err(_) => remove(),
        }
    }
}

/// An HLS play's segments: those read in order are written straight
/// through, those read ahead of them held until their turn.
struct SegmentOrder {
    /// The encode (the playback's generation) and the rung read.
    generation: u64,
    variant: u32,
    /// The next segment to write (0 the init segment), and how much of it
    /// is written.
    next: u32,
    next_written: u64,
    /// Where the next segment starts in the file.
    start: u64,
    /// Segments past `next` read so far, and whether each is whole.
    ahead: BTreeMap<u32, (Vec<u8>, bool)>,
    /// The bytes in `ahead`.
    held: usize,
}

/// How much a read ahead asks for at once.
const AHEAD: u64 = 1 << 20;

/// How far past the next segment to write a segment may be read: a
/// player reads one or two ahead; one further on skipped some.
const SEGMENTS_AHEAD: u32 = 4;

/// The most bytes of segments held while an earlier one is read.
const PENDING_MAX: usize = 16 << 20;

/// The most bytes a segment may say it has. An encoded segment is 2 to
/// 6 s at its rung's capped bitrate. A copied video's runs from keyframe
/// to keyframe, so a 4K remux at 100 Mbit/s with 10 s between keyframes
/// is about 125 MB. The HLS bridge refuses a segment past the same bound
/// (`spoolframe_hls_bridge::SEGMENT_MAX`). A piece that claims more is
/// not one the server makes, and the track is not kept.
const SEGMENT_MAX: u64 = 256 << 20;

/// How many reads of an HLS play wait to be written; past it the track is
/// not kept, rather than hold the player up.
const FEED_DEPTH: usize = 64;

/// What an HLS play read of a segment: `bytes` at `offset` of segment `n`
/// of rung `variant`, in the encode of `generation`; the segment is
/// `size` bytes so far, all of it once `complete`.
pub(crate) struct SegmentRead<'a> {
    pub generation: u64,
    pub variant: u32,
    pub n: u32,
    pub offset: u64,
    pub bytes: &'a [u8],
    pub size: u64,
    pub complete: bool,
}

/// A [`SegmentRead`], its bytes copied, on its way to the writer.
#[derive(Debug)]
pub(crate) struct Piece {
    pub generation: u64,
    pub variant: u32,
    pub n: u32,
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub size: u64,
    pub complete: bool,
}

/// Where an HLS play's segment reads are handed, to be written off the
/// read path: held by the playback, not the keeper. The task that writes
/// them owns the keeper, so the reads it took are written, and a track
/// read whole is kept, after the playback is let go; it ends once the
/// playback (this sender) is gone and every read is written. A track not
/// whole then leaves no part: the keeper's drop removes it.
pub(crate) struct SegmentFeed {
    send: mpsc::Sender<Piece>,
    /// The keeper's: given up on, or kept.
    done: Arc<AtomicBool>,
    /// A read found the queue full and was not handed on: nothing more is.
    /// The writer still writes what is queued, which may be the whole
    /// track, and gives up only if it was not.
    overflowed: Arc<AtomicBool>,
}

impl SegmentFeed {
    /// A feed whose reads go to the returned receiver alone, `depth` of
    /// them at most: what a test of the reads it is handed reads.
    #[cfg(test)]
    pub(crate) fn detached(depth: usize) -> (Self, mpsc::Receiver<Piece>) {
        let (send, receive) = mpsc::channel(depth);
        let (done, overflowed) = Default::default();
        (
            Self {
                send,
                done,
                overflowed,
            },
            receive,
        )
    }

    /// An HLS play read part of a segment ([`SegmentRead`]), or learned
    /// that it is whole (no bytes): handed on, never waited for. When too
    /// many wait, nothing more is handed on, and the track is kept only if
    /// what was is all of it. Nothing is copied once the keeper is done,
    /// or after that.
    pub(crate) fn offer(&self, read: SegmentRead<'_>) {
        if self.done.load(Ordering::Relaxed) || self.overflowed.load(Ordering::Relaxed) {
            return;
        }
        let piece = Piece {
            generation: read.generation,
            variant: read.variant,
            n: read.n,
            offset: read.offset,
            bytes: read.bytes.to_vec(),
            size: read.size,
            complete: read.complete,
        };
        if self.send.try_send(piece).is_err() {
            tracing::debug!("a track's segments came faster than kept: no more are");
            self.overflowed.store(true, Ordering::Relaxed);
        }
    }
}

/// What a segment read means for the file.
enum Step {
    /// Nothing to write: read already, or held.
    Nothing,
    /// Write these, in order, where the file has got to.
    Write(Vec<Vec<u8>>),
    /// Not the whole track in order: keep nothing.
    GiveUp,
}

/// What of `bytes`, read at `offset`, is past the `have` bytes here: a
/// read again from 0, or one that overlaps, brings the same bytes of the
/// same encode. `None` for a read that starts past them: a gap.
fn past(have: u64, offset: u64, bytes: &[u8]) -> Option<&[u8]> {
    let skip = usize::try_from(have.checked_sub(offset)?).ok()?;
    Some(bytes.get(skip..).unwrap_or_default())
}

impl SegmentOrder {
    fn new(generation: u64, variant: u32) -> Self {
        Self {
            generation,
            variant,
            next: 0,
            next_written: 0,
            start: 0,
            ahead: BTreeMap::new(),
            held: 0,
        }
    }

    /// Where the file has got to.
    fn at(&self) -> u64 {
        self.start + self.next_written
    }

    /// Take `piece`; a segment is whole once its `size` bytes are here
    /// and the encode had finished it.
    fn take(&mut self, piece: &Piece) -> Step {
        if piece.generation != self.generation
            || piece.variant != self.variant
            || piece.size > SEGMENT_MAX
        {
            return Step::GiveUp;
        }
        // Read again: written already.
        if piece.n < self.next {
            return Step::Nothing;
        }
        if piece.n > self.next + SEGMENTS_AHEAD {
            return Step::GiveUp;
        }
        let whole = |len: usize| piece.complete && len as u64 == piece.size;
        if piece.n > self.next {
            // No more room asked for, by all the segments read ahead
            // together, than may be held ahead at all.
            let left = PENDING_MAX.saturating_sub(self.reserved());
            let (held, done) = self.ahead.entry(piece.n).or_insert_with(|| {
                let room = usize::try_from(piece.size).map_or(left, |n| n.min(left));
                (Vec::with_capacity(room), false)
            });
            let Some(new) = past(held.len() as u64, piece.offset, &piece.bytes) else {
                return Step::GiveUp;
            };
            held.extend_from_slice(new);
            self.held += new.len();
            // Whole once is whole: a slower read of the same segment,
            // opened before the encode finished it, says complete false.
            *done |= whole(held.len());
            return if self.held > PENDING_MAX {
                Step::GiveUp
            } else {
                Step::Nothing
            };
        }
        let Some(new) = past(self.next_written, piece.offset, &piece.bytes) else {
            return Step::GiveUp;
        };
        let mut out = Vec::new();
        if !new.is_empty() {
            self.next_written += new.len() as u64;
            out.push(new.to_vec());
        }
        if whole(self.next_written as usize) {
            self.advance();
            // What was read ahead follows it: each whole one, then the
            // start of one still being read.
            while let Some((bytes, done)) = self.ahead.remove(&self.next) {
                self.held -= bytes.len();
                self.next_written = bytes.len() as u64;
                out.push(bytes);
                if !done {
                    break;
                }
                self.advance();
            }
        }
        if out.is_empty() {
            Step::Nothing
        } else {
            Step::Write(out)
        }
    }

    /// The room the segments read ahead have taken, used or not.
    fn reserved(&self) -> usize {
        self.ahead.values().map(|(held, _)| held.capacity()).sum()
    }

    /// Segment `next` is written whole: on to the one after.
    fn advance(&mut self) {
        self.start += self.next_written;
        self.next += 1;
        self.next_written = 0;
    }
}

impl Keeper {
    /// A keeper of `id` played in `session` with `options`, when it is a
    /// track this device keeps: music downloads on, a downloads
    /// directory, and not here whole already, downloaded or kept (then
    /// only its last play is noted).
    pub(crate) async fn of(
        session: &Session,
        id: &MediaId,
        options: &PlaybackOptions,
    ) -> Option<Arc<Self>> {
        if id.kind() != spoolframe_types::MediaKind::Track {
            return None;
        }
        let shared = session.client.inner.downloads.clone();
        shared.store.as_ref()?;
        if shared.played(&session.server().to_string(), id).await {
            return None;
        }
        Some(Arc::new(Self {
            shared,
            session: session.clone(),
            id: id.clone(),
            from_start: options.start.is_none_or(|start| start.is_zero()),
            kind: OnceLock::new(),
            done: Arc::new(AtomicBool::new(false)),
            segments: AtomicUsize::new(0),
            state: tokio::sync::Mutex::new(State::Idle),
        }))
    }

    /// The playback is open, planned as `plan`: what it keeps follows
    /// from it. For an HLS play, the feed its segment reads go to, which
    /// the playback holds: a task on `runtime` writes them
    /// ([`SegmentFeed`]).
    pub(crate) fn attach(
        self: &Arc<Self>,
        plan: &PlaybackPlan,
        runtime: &tokio::runtime::Handle,
    ) -> Option<SegmentFeed> {
        let kind = Kind::of(plan);
        let _ = self.kind.set(kind);
        if kind == Kind::Other {
            self.done.store(true, Ordering::Relaxed);
        }
        if kind != Kind::Hls || !self.from_start {
            return None;
        }
        let (send, mut receive) = mpsc::channel(FEED_DEPTH);
        // The task owns the keeper, and the playback the sender: no cycle.
        let keeper = self.clone();
        let overflowed = Arc::new(AtomicBool::new(false));
        let gave_out = overflowed.clone();
        runtime.spawn(async move {
            while let Some(piece) = receive.recv().await {
                keeper.segment(piece).await;
                // Past an overflow nothing more comes: once what was queued
                // is written, the track is whole or it never will be.
                if gave_out.load(Ordering::Relaxed) && receive.is_empty() {
                    break;
                }
            }
            if gave_out.load(Ordering::Relaxed) {
                keeper.abandon().await;
            }
        });
        Some(SegmentFeed {
            send,
            done: self.done.clone(),
            overflowed,
        })
    }

    /// The media playlist of an HLS play lists `n` segments.
    pub(crate) fn set_segments(&self, n: usize) {
        self.segments.store(n, Ordering::Relaxed);
    }

    fn kind(&self) -> Kind {
        self.kind.get().copied().unwrap_or(Kind::Other)
    }

    /// Its part, in `parts`: the store's own listening parts directory.
    fn part(&self, parts: &std::path::Path) -> std::io::Result<PathBuf> {
        let key = kept_key(&self.session.server().to_string(), &self.id);
        // One playback's part: two playbacks of the same track do not
        // write over each other.
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
        let nonce = u64::from_le_bytes(nonce);
        Ok(parts.join(format!("{key}-{nonce:016x}.part")))
    }

    /// A direct read of the file of `size` bytes brought `bytes` at
    /// `offset`.
    pub(crate) async fn direct(&self, size: u64, offset: u64, bytes: &[u8]) {
        if self.done.load(Ordering::Relaxed) || !matches!(self.kind(), Kind::Direct(_)) {
            return;
        }
        let mut state = self.state.lock().await;
        if matches!(*state, State::Idle) {
            if size == 0 {
                return;
            }
            self.start(&mut state, size, Order::Direct).await;
        }
        let State::Writing { sink, .. } = &mut *state else {
            return;
        };
        let wrote = sink.writer.write_at(offset, bytes).await;
        self.wrote(&mut state, wrote).await;
    }

    /// A progressive read of `source` brought `chunk` at `offset`.
    pub(crate) async fn chunk(&self, source: &crate::Playback, offset: u64, chunk: &Chunk) {
        if self.done.load(Ordering::Relaxed) || !matches!(self.kind(), Kind::Progressive(_)) {
            return;
        }
        let mut state = self.state.lock().await;
        if matches!(*state, State::Idle) {
            // Only an encode from the track's start, read from its first
            // byte, is the whole track.
            if !(self.from_start && source.epoch == 0 && offset == 0) {
                self.give_up(&mut state);
                return;
            }
            let order = Order::Progressive { epoch: chunk.epoch };
            self.start(&mut state, u64::MAX, order).await;
        }
        let State::Writing {
            sink,
            order: Order::Progressive { epoch },
        } = &mut *state
        else {
            return;
        };
        // A seek: another encode, from elsewhere.
        if chunk.epoch != *epoch {
            self.give_up(&mut state);
            return;
        }
        let mut wrote = sink.writer.write_at(offset, &chunk.bytes).await;
        if wrote.is_ok() && chunk.complete {
            wrote = sink.writer.set_size(chunk.size);
        }
        self.wrote(&mut state, wrote).await;
    }

    /// Write an HLS play's `piece`. Kept once the init segment and every
    /// media segment the playlist lists are written, in order, from one
    /// encode; a segment skipped, a read from another encode or rung, or
    /// one from inside a segment not read up to there, keeps nothing.
    async fn segment(&self, piece: Piece) {
        let mut state = self.state.lock().await;
        if self.done.load(Ordering::Relaxed) {
            return;
        }
        if matches!(*state, State::Idle) {
            let order = SegmentOrder::new(piece.generation, piece.variant);
            self.start(&mut state, u64::MAX, Order::Segments(order))
                .await;
        }
        let State::Writing {
            sink,
            order: Order::Segments(order),
        } = &mut *state
        else {
            return;
        };
        // Where the file has got to, before the piece moves it.
        let at = order.at();
        let mut wrote = match order.take(&piece) {
            // Nothing to write, but the file may be whole now: a read that
            // only learned its segment is, or the playlist read since.
            Step::Nothing => Ok(()),
            Step::GiveUp => {
                self.give_up(&mut state);
                return;
            }
            Step::Write(blocks) => {
                let mut at = at;
                let mut wrote = Ok(());
                for bytes in blocks {
                    wrote = sink.writer.write_at(at, &bytes).await;
                    if wrote.is_err() {
                        break;
                    }
                    at += bytes.len() as u64;
                }
                wrote
            }
        };
        // The init segment and every media segment: the whole track.
        let segments = self.segments.load(Ordering::Relaxed);
        if wrote.is_ok() && segments > 0 && order.next as usize == segments + 1 {
            wrote = sink.writer.set_size(order.start);
        }
        self.wrote(&mut state, wrote).await;
    }

    /// `length` bytes at `offset` of a direct play's file, if they are
    /// here: read ahead, or the track kept whole. A read past the end is
    /// cut at it.
    pub(crate) async fn local(&self, size: u64, offset: u64, length: u64) -> Option<Vec<u8>> {
        let length = length.min(size.checked_sub(offset)?);
        if length == 0 {
            return None;
        }
        let path = match &*self.state.lock().await {
            State::Writing {
                sink,
                order: Order::Direct,
            } if sink.writer.has(offset, length) => sink.part.clone(),
            State::Kept(path) => path.clone(),
            _ => return None,
        };
        read_range(&path, offset, length).await.ok()
    }

    /// What a read ahead fetches next of a direct play's file: `None` once
    /// it is all here, kept, given up on, or not a direct play.
    pub(crate) async fn gap(&self) -> Option<(u64, u64)> {
        match &*self.state.lock().await {
            State::Writing {
                sink,
                order: Order::Direct,
            } => sink.writer.first_gap(AHEAD),
            _ => None,
        }
    }

    /// Open the part, `size` bytes (`u64::MAX` until known), to be
    /// written in `order`; given up on if it cannot be.
    async fn start(&self, state: &mut State, size: u64, order: Order) {
        let Some(store) = self.shared.store.as_ref() else {
            self.give_up(state);
            return;
        };
        let direct = matches!(order, Order::Direct);
        let opened = async {
            let part = self.part(&store.listening_parts().await?)?;
            let writer = BlockWriter::open(&part, size, 0).await?;
            // Only a direct play's part is read while it is written.
            let writer = if direct { writer } else { writer.unflushed() };
            Ok::<_, std::io::Error>((part, writer))
        };
        match opened.await {
            Ok((part, writer)) => {
                *state = State::Writing {
                    sink: Box::new(PartSink {
                        writer,
                        part,
                        container: self.kind().container(),
                        direct,
                    }),
                    order,
                };
            }
            Err(e) => {
                tracing::info!(error = %e, "a track is not kept from listening");
                self.give_up(state);
            }
        }
    }

    /// After a write: a failed one gives up; one that made the file whole
    /// keeps it.
    async fn wrote(&self, state: &mut State, wrote: std::io::Result<()>) {
        if let Err(e) = wrote {
            tracing::debug!(error = %e, "a track is not kept from listening");
            self.give_up(state);
            return;
        }
        if matches!(state, State::Writing { sink, .. } if sink.writer.is_complete()) {
            self.keep(state).await;
        }
    }

    /// Its feed overflowed and what it queued is written: a track not
    /// whole by now never will be, and its part goes.
    async fn abandon(&self) {
        let mut state = self.state.lock().await;
        if matches!(*state, State::Writing { .. }) {
            self.give_up(&mut state);
        }
    }

    fn give_up(&self, state: &mut State) {
        if let State::Writing { sink, .. } = &*state {
            sink.abort();
        }
        *state = State::Over;
        self.done.store(true, Ordering::Relaxed);
    }

    /// The whole file is here: it becomes an entry of the cache, with the
    /// track's details and artwork, and the cache is brought under its
    /// cap.
    async fn keep(&self, state: &mut State) {
        self.done.store(true, Ordering::Relaxed);
        let State::Writing { sink, .. } = std::mem::replace(state, State::Over) else {
            return;
        };
        let part = sink.part.clone();
        match self.kept(*sink).await {
            Ok(Some(media)) => *state = State::Kept(media),
            Ok(None) => {
                let _ = tokio::fs::remove_file(&part).await;
            }
            Err(e) => {
                tracing::info!(id = %self.id, error = %e, "a track played whole is not kept");
                let _ = tokio::fs::remove_file(&part).await;
            }
        }
    }

    async fn kept(&self, sink: PartSink) -> Result<Option<PathBuf>, crate::SdkError> {
        let PartSink {
            writer,
            part,
            container,
            direct,
        } = sink;
        let shared = &self.shared;
        let store = shared.store()?;
        let session = &self.session;
        let server = session.server();
        let user = session.user().clone();
        // Downloaded or kept meanwhile: that stands for it.
        if shared.played(&server.to_string(), &self.id).await {
            return Ok(None);
        }
        let size = {
            let mut writer = writer;
            writer.sync().await.map_err(super::disk)?;
            let written = tokio::fs::metadata(&part).await.map_err(super::disk)?;
            written.len()
        };
        let detail = session.item(&self.id).await?;
        let Item::Track(track) = &detail.item else {
            return Ok(None);
        };
        let (album, artist) = tokio::join!(
            session.item(&track.album_id),
            session.item(&track.artist_id)
        );
        let (album, artist) = (album.ok().map(|d| d.item), artist.ok().map(|d| d.item));
        let key = kept_key(&server.to_string(), &self.id);
        let mut m = Store::manifest(
            EntryKind::Track,
            key.clone(),
            server,
            user.user_id,
            user.username,
            detail.item.clone(),
            MediaTracks::default(),
            // The file as it is when it played direct; a conversion's
            // output is of no quality a download asks for.
            if direct {
                DownloadSource::Original
            } else {
                DownloadSource::Unknown
            },
            DownloadTracks::All,
            LocalWatch::default(),
            now(),
        );
        m.holds = vec![Hold::listening()];
        m.album = album;
        m.artist = artist;
        m.file = Some(DownloadFile {
            container,
            tracks: FileTracks {
                audio: vec![0],
                subtitles: Vec::new(),
            },
        });
        m.size = Some(size);
        m.offset = size;
        // Not hashed: only a download of the same size needs it, and
        // `music::kept_is` hashes it then.
        m.phase = DownloadPhase::Done;
        m.last_played_at = Some(now());
        let mut art = shared.kept_art.lock().clone();
        m.artwork = manager::fetch_artwork(session, store, &m, &mut art).await;
        shared.kept_art.lock().extend(art);
        let media = store.media(&m).expect("a kept track has its container");
        let m = {
            let (store, to) = (store.clone(), media.clone());
            shared
                .writing(move || {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (Keeper::kept)"
                    )]
                    let moved = std::fs::create_dir_all(store.dir(&m))
                        .and_then(|()| std::fs::rename(&part, &to));
                    moved.and_then(|()| store.write(&m)).map(|()| m)
                })
                .await?
                .map_err(super::disk)?
        };
        tracing::debug!(key, size, "a track played whole is kept");
        shared.emit(&m).await;
        music::evict(shared, Some(&key)).await?;
        Ok(Some(media))
    }
}

/// `length` bytes of the file at `path` from `offset`.
async fn read_range(path: &std::path::Path, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes).await?;
    Ok(bytes)
}

impl Drop for Keeper {
    fn drop(&mut self) {
        // Skipped part-way: what was written goes.
        if let State::Writing { sink, .. } = &*self.state.get_mut() {
            sink.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(n: u32, offset: u64, bytes: &[u8], size: u64) -> Piece {
        Piece {
            generation: 1,
            variant: 0,
            n,
            offset,
            bytes: bytes.to_vec(),
            size,
            complete: true,
        }
    }

    /// What `pieces` write, in order, or `None` once given up.
    fn written(pieces: &[Piece]) -> Option<Vec<u8>> {
        let mut order = SegmentOrder::new(1, 0);
        let mut file = Vec::new();
        for p in pieces {
            match order.take(p) {
                Step::Nothing => {}
                Step::Write(blocks) => blocks.into_iter().for_each(|b| file.extend(b)),
                Step::GiveUp => return None,
            }
        }
        Some(file)
    }

    #[test]
    fn in_order_reads_are_written_straight_through() {
        let pieces = [
            piece(0, 0, b"in", 4),
            piece(0, 2, b"it", 4),
            piece(1, 0, b"aa", 2),
        ];
        assert_eq!(written(&pieces).as_deref(), Some(&b"initaa"[..]));
    }

    #[test]
    fn a_segment_read_ahead_follows_the_one_before_it() {
        let pieces = [
            piece(0, 0, b"init", 4),
            piece(2, 0, b"bb", 2),
            piece(3, 0, b"c", 2),
            piece(1, 0, b"aa", 2),
            piece(3, 1, b"c", 2),
        ];
        assert_eq!(written(&pieces).as_deref(), Some(&b"initaabbcc"[..]));
    }

    #[test]
    fn a_read_again_or_overlapping_adds_only_what_is_new() {
        let pieces = [
            piece(0, 0, b"ini", 4),
            piece(0, 0, b"init", 4),
            piece(0, 0, b"init", 4),
        ];
        assert_eq!(written(&pieces).as_deref(), Some(&b"init"[..]));
    }

    /// A segment whose last bytes came before it was finished is whole
    /// once an answer with no bytes says so.
    #[test]
    fn an_answer_with_no_bytes_finishes_its_segment() {
        let mut growing = piece(0, 0, b"init", 4);
        growing.complete = false;
        let pieces = [growing, piece(0, 4, b"", 4), piece(1, 0, b"aa", 2)];
        assert_eq!(written(&pieces).as_deref(), Some(&b"initaa"[..]));
    }

    /// Two reads of a segment read ahead, one opened before the encode
    /// finished it: the slower one's last bytes do not make it unfinished
    /// again, and it follows the one before it.
    #[test]
    fn a_segment_read_ahead_whole_stays_whole() {
        let mut init = piece(0, 0, b"in", 4);
        init.complete = false;
        let mut slower = piece(1, 1, b"a", 2);
        slower.complete = false;
        let pieces = [
            init,
            piece(1, 0, b"aa", 2),
            slower,
            piece(0, 2, b"it", 4),
            piece(2, 0, b"bb", 2),
        ];
        assert_eq!(written(&pieces).as_deref(), Some(&b"initaabb"[..]));
    }

    /// A segment that claims more bytes than any the server makes gives
    /// the track up, read ahead or next, and nothing is reserved for it.
    #[test]
    fn a_segment_claiming_a_huge_size_gives_up() {
        let ahead = [piece(0, 0, b"in", 4), piece(1, 0, b"aa", u64::MAX)];
        let next = [piece(0, 0, b"in", SEGMENT_MAX + 1)];
        assert_eq!((written(&ahead), written(&next)), (None, None));
    }

    /// Several large segments read ahead at once reserve no more between
    /// them than may be held ahead, however large each says it is.
    #[test]
    fn segments_read_ahead_reserve_no_more_together_than_may_be_held() {
        let mut order = SegmentOrder::new(1, 0);
        order.take(&piece(0, 0, b"in", 4));
        for n in 1..=SEGMENTS_AHEAD {
            order.take(&piece(n, 0, b"a", 100 << 20));
        }
        assert_eq!(order.ahead.len(), SEGMENTS_AHEAD as usize);
        // Past the allowance, a segment's buffer grows only with the bytes
        // it is sent: a few here.
        assert!(
            order.reserved() < PENDING_MAX + 1024,
            "{}",
            order.reserved()
        );
    }

    #[test]
    fn a_skip_a_gap_or_another_encode_gives_up() {
        let far = [
            piece(0, 0, b"init", 4),
            piece(SEGMENTS_AHEAD + 2, 0, b"x", 1),
        ];
        let gap = [piece(0, 0, b"in", 4), piece(0, 3, b"t", 4)];
        let mut other = piece(1, 0, b"aa", 2);
        other.generation = 2;
        let encode = [piece(0, 0, b"init", 4), other];
        assert_eq!(
            (written(&far), written(&gap), written(&encode)),
            (None, None, None)
        );
    }
}
