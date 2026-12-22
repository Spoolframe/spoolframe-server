//! What the bridge reads a playback through, with no SDK types. An app
//! reads over the client SDK (the `sdk` feature gives
//! `SdkSource`); the server reads its own segments.

use std::future::Future;

use tokio::sync::watch;

use crate::Error;

/// Which HLS playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestKind {
    /// The top playlist, naming the variants.
    Multivariant,
    /// A variant's segments.
    Media,
    /// The subtitle rendition's WebVTT segments.
    Subtitles,
}

/// Part of a segment, read whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub bytes: Vec<u8>,
    /// The segment's bytes written so far: all of it once `complete`.
    pub size: u64,
    /// The encode has finished it: no more bytes will come.
    pub complete: bool,
    pub epoch: u32,
}

/// A WebVTT subtitle segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtitle {
    pub bytes: Vec<u8>,
}

/// A playback, read. Called from many requests at once.
pub trait Source: Send + Sync + 'static {
    /// What [`Self::changes`] carries. The bridge asks whether it
    /// changed, and of a direct play's, whether the file did
    /// ([`Self::file_changed`]); an HLS read keeps the one it opened
    /// under, to ask whether its segment's bytes did
    /// ([`Self::segment_changed`]).
    type Snapshot: Clone + Send + Sync + 'static;
    /// A segment's answer, its bytes arriving.
    type Segment: Segment;

    /// The playback after each change: a seek, a subtitle change, or a
    /// resume behind the player's back. A segment read begun before a
    /// change that may be of its bytes ([`Self::segment_changed`]) is not
    /// continued after it.
    fn changes(&self) -> watch::Receiver<Self::Snapshot>;

    /// Whether the playback was planned again since it was served. The app
    /// then serves the new plan under a new token.
    fn replanned(&self) -> bool;

    /// Whether the direct playback's file may not be the one this source
    /// served at first, the playback now `now` after a change
    /// ([`Self::changes`]): a range read on past such a change could join
    /// two files' bytes. By default every change counts; a source whose
    /// changes mostly leave the file as it is (a resume, a seek, a new
    /// verdict on the link) says which do not, and a direct play's body
    /// goes on through them.
    fn file_changed(&self, now: &Self::Snapshot) -> bool {
        let _ = now;
        true
    }

    /// Whether an HLS segment read opened with the playback `was` may now,
    /// the playback `now`, be of other bytes: another encode, plan or
    /// handle. Such a read is cut, and the player asks for the segment
    /// again. By default every change counts; a source whose changes may
    /// leave the encode as it was (a new verdict on the link) says which
    /// do not, and a segment read goes on through them.
    fn segment_changed(&self, was: &Self::Snapshot, now: &Self::Snapshot) -> bool {
        let _ = (was, now);
        true
    }

    /// Up to `length` bytes of a direct playback's file from `offset`; none
    /// past its end.
    fn read(&self, offset: u64, length: u64)
    -> impl Future<Output = Result<Vec<u8>, Error>> + Send;

    /// [`Self::read`], its bytes handed on as they arrive: the bridge
    /// sends a direct playback's first bytes while the rest of the range
    /// is on the link. Dropping the answer gives the read up. By default
    /// the range is read whole and handed on as one piece.
    #[cfg(feature = "http")]
    fn read_stream(
        &self,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<FileRead, Error>> + Send {
        async move { self.read(offset, length).await.map(FileRead::whole) }
    }

    /// An HLS playlist. For a media playlist, `variant` is the ladder rung
    /// (0 when there is one encode). It is 0 for the other kinds.
    fn manifest(
        &self,
        kind: ManifestKind,
        variant: u32,
    ) -> impl Future<Output = Result<String, Error>> + Send;

    /// Up to `length` bytes of HLS segment `n` (0 is the init segment) of
    /// rung `variant` from `offset`. A read past what is encoded may wait,
    /// and may come back empty.
    fn read_segment(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Chunk, Error>> + Send;

    /// [`Self::read_segment`], its bytes handed on as they arrive.
    fn segment_stream(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> impl Future<Output = Result<Self::Segment, Error>> + Send;

    /// HLS subtitle segment `n` (from 1).
    fn read_subtitle_segment(&self, n: u32)
    -> impl Future<Output = Result<Subtitle, Error>> + Send;
}

/// One answer for part of a direct playback's file
/// ([`Source::read_stream`]): how many bytes it carries, then the bytes
/// piece by piece as they arrive. Dropped, the read is given up.
#[cfg(feature = "http")]
pub struct FileRead {
    sent: u64,
    pieces: futures_util::stream::BoxStream<'static, Result<bytes::Bytes, Error>>,
}

#[cfg(feature = "http")]
impl FileRead {
    /// An answer of `sent` bytes, arriving as `pieces` yields them.
    pub fn new(
        sent: u64,
        pieces: impl futures_util::Stream<Item = Result<bytes::Bytes, Error>> + Send + 'static,
    ) -> Self {
        Self {
            sent,
            pieces: Box::pin(pieces),
        }
    }

    /// An answer read whole, handed on as one piece.
    pub fn whole(bytes: Vec<u8>) -> Self {
        let sent = bytes.len() as u64;
        let piece = (!bytes.is_empty()).then(|| Ok(bytes::Bytes::from(bytes)));
        Self::new(sent, futures_util::stream::iter(piece))
    }

    /// The bytes this answer carries: fewer than asked for at the end of
    /// the file, or when the source sends a range in parts.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// The next piece, as much as arrived; `None` once it all did. An
    /// error part-way ends the answer. Cancel-safe: a piece is never lost
    /// to a dropped call.
    pub async fn next(&mut self) -> Result<Option<bytes::Bytes>, Error> {
        futures_util::StreamExt::next(&mut self.pieces)
            .await
            .transpose()
    }
}

#[cfg(feature = "http")]
impl std::fmt::Debug for FileRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileRead")
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

/// One answer for a segment, its bytes arriving: its size and whether it is
/// whole first, then the body piece by piece.
pub trait Segment: Send + Sized + 'static {
    /// The bytes this answer carries.
    fn sent(&self) -> u64;
    /// The segment's bytes written so far: all of it once [`Self::complete`].
    fn size(&self) -> u64;
    /// The encode has finished the segment.
    fn complete(&self) -> bool;
    fn epoch(&self) -> u32;
    /// The next piece, as much as arrived; `None` once all `sent()` bytes
    /// did. [`Error::Resumed`](crate::Error::Resumed) or [`Error::Restarted`](crate::Error::Restarted) if
    /// the encode was replaced since it opened; any other error part-way,
    /// read on with [`Self::reopen`].
    fn next(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send;
    /// Read on from where this answer stopped, up to `length` bytes, from
    /// the encode it was opened in or not at all.
    fn reopen(&self, length: u64) -> impl Future<Output = Result<Self, Error>> + Send;
}

/// A segment read's watch on its playback: whether a change since it
/// opened may have changed the segment's bytes
/// ([`Source::segment_changed`]). A change that did not (a new verdict on
/// the link) is taken as seen, and the read goes on.
pub(crate) struct Encode<S: Source> {
    changes: watch::Receiver<S::Snapshot>,
    opened: S::Snapshot,
}

impl<S: Source> Encode<S> {
    /// The playback as `source` is now.
    pub(crate) fn of(source: &S) -> Self {
        let mut changes = source.changes();
        let opened = changes.borrow_and_update().clone();
        Self { changes, opened }
    }

    /// Whether the segment's bytes may have changed since [`Self::of`]. A
    /// source that stopped telling its changes counts as changed.
    pub(crate) fn changed(&mut self, source: &S) -> bool {
        match self.changes.has_changed() {
            Ok(false) => false,
            Ok(true) => {
                let now = self.changes.borrow_and_update().clone();
                source.segment_changed(&self.opened, &now)
            }
            Err(_) => true,
        }
    }
}
