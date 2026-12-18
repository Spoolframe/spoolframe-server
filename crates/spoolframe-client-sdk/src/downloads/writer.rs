//! Saving a file's bytes as they come, in blocks at offsets: what a
//! download's transfer feeds (8 MiB reads, in order), and what a writer
//! fed from playback reads would (tracks kept from listening: blocks
//! in any order, as the player seeks). It knows which ranges it
//! has, is complete once it has them all, and checks the whole file's
//! SHA-256 when one is known before the file takes its final name.
//!
//! A download's writer ([`BlockWriter::open_hashed`]) hashes each block
//! as it is appended, so the check at the end needs no read of the file:
//! the last byte written, it is known at once whether the file is the
//! server's (FD-113). What that cannot catch, a bad write to the disk,
//! the download's read back afterwards (`reread`).

use std::path::{Path, PathBuf};

use sha2::Digest as _;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// A file being written, `size` bytes in all.
#[derive(Debug)]
pub(crate) struct BlockWriter {
    path: PathBuf,
    file: tokio::fs::File,
    size: u64,
    /// The ranges written, `[start, end)`, sorted, apart and not touching.
    have: Vec<(u64, u64)>,
    /// Bytes written since the last [`BlockWriter::sync`].
    unsynced: u64,
    /// Each write is flushed, for a read of the part that may follow
    /// ([`BlockWriter::unflushed`] turns it off).
    flush_each: bool,
    /// The SHA-256 of the bytes from the start, as they were appended;
    /// `None` for a writer not opened to hash, and once a block was
    /// written anywhere but at the end of them ([`BlockWriter::write_at`]),
    /// when [`BlockWriter::finish`] reads the file instead.
    hashed: Option<Hashed>,
}

/// The SHA-256 of a file's first `len` bytes, so far.
#[derive(Debug, Clone)]
struct Hashed {
    hasher: sha2::Sha256,
    len: u64,
}

/// The hash of a part's first `len` bytes, kept in memory between two
/// transfers of it ([`BlockWriter::hash_so_far`]).
#[derive(Debug, Clone)]
pub(crate) struct KeptHash {
    hasher: sha2::Sha256,
    len: u64,
}

/// Why [`BlockWriter::finish`] kept no file.
#[derive(Debug)]
pub(crate) enum Unfinished {
    /// Not every byte is there yet.
    Incomplete,
    /// Every byte is there, but they are not the file: another SHA-256.
    /// The part is removed.
    Damaged,
    Io(std::io::Error),
}

impl From<std::io::Error> for Unfinished {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl BlockWriter {
    /// Write the file of `size` bytes at `path`, keeping the first `kept`
    /// bytes already there: those known to be on disk (synced), or the
    /// file's length if that is less (what came after the last sync may
    /// be lost). The file is cut there.
    pub async fn open(path: &Path, size: u64, kept: u64) -> std::io::Result<Self> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .await?;
        let kept = kept.min(file.metadata().await?.len()).min(size);
        file.set_len(kept).await?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            size,
            have: if kept > 0 {
                vec![(0, kept)]
            } else {
                Vec::new()
            },
            unsynced: 0,
            flush_each: true,
            hashed: None,
        })
    }

    /// [`BlockWriter::open`] for a file written in order from the start
    /// ([`BlockWriter::append`]), hashed as it is written. The bytes kept
    /// are hashed with `kept_hash`, the hash this process took of them
    /// when they were synced ([`BlockWriter::hash_so_far`]), when it is
    /// of exactly those bytes; else (after a restart) read back from the
    /// disk and hashed now, off the async threads, a MiB at a time while
    /// `go_on` says so: `None` once it says stop (the download paused or
    /// removed, the client closing), with nothing more read. A download
    /// that goes on after a pause or a restart is hashed whole.
    pub async fn open_hashed(
        path: &Path,
        size: u64,
        kept: u64,
        kept_hash: Option<KeptHash>,
        go_on: impl FnMut() -> bool + Send + 'static,
    ) -> std::io::Result<Option<Self>> {
        let mut writer = Self::open(path, size, kept).await?;
        let len = writer.contiguous();
        let hasher = match kept_hash.filter(|h| h.len == len) {
            Some(kept) => kept.hasher,
            None => {
                let path = writer.path.clone();
                match blocking(move || hash_prefix(&path, len, go_on)).await?? {
                    Some(hasher) => hasher,
                    None => return Ok(None),
                }
            }
        };
        writer.hashed = Some(Hashed { hasher, len });
        Ok(Some(writer))
    }

    /// The hash of the bytes from the start, as they were appended: kept
    /// when they are synced, so a transfer that goes on in this process
    /// needs no read of them ([`BlockWriter::open_hashed`]).
    pub fn hash_so_far(&self) -> Option<KeptHash> {
        self.hashed.as_ref().map(|h| KeptHash {
            hasher: h.hasher.clone(),
            len: h.len,
        })
    }

    /// This writer with no flush after each write: for a part nothing
    /// reads until it is whole. [`BlockWriter::sync`] flushes it.
    pub fn unflushed(mut self) -> Self {
        self.flush_each = false;
        self
    }

    /// Write `bytes` at `offset`. A block past the end is refused; one
    /// over bytes already there writes them again. The hash of a writer
    /// opened to hash is let go of: [`BlockWriter::finish`] reads the
    /// file instead.
    pub async fn write_at(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.hashed = None;
        self.write(offset, bytes).await
    }

    /// Write `bytes` after the bytes there from the start, and hash them
    /// on the blocking pool once written: what a download's transfer
    /// does with each read.
    pub async fn append(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        let offset = self.contiguous();
        // Taken first: a write that fails leaves no hash behind it.
        let hashed = self.hashed.take();
        self.write(offset, &bytes).await?;
        if let Some(mut hashed) = hashed.filter(|h| h.len == offset) {
            self.hashed = Some(
                blocking(move || {
                    hashed.hasher.update(&bytes);
                    hashed.len += bytes.len() as u64;
                    hashed
                })
                .await?,
            );
        }
        Ok(())
    }

    async fn write(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        let end = offset.saturating_add(bytes.len() as u64);
        if end > self.size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{end} is past the file's {} bytes", self.size),
            ));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.file.seek(std::io::SeekFrom::Start(offset)).await?;
        self.file.write_all(bytes).await?;
        // Done, not only handed to tokio's file: a read of the part may
        // follow (a track read ahead, played from it).
        if self.flush_each {
            self.file.flush().await?;
        }
        self.unsynced += bytes.len() as u64;
        self.add(offset, end);
        Ok(())
    }

    fn add(&mut self, start: u64, end: u64) {
        let (mut start, mut end) = (start, end);
        self.have.retain(|&(s, e)| {
            if e < start || s > end {
                true
            } else {
                start = start.min(s);
                end = end.max(e);
                false
            }
        });
        let at = self.have.partition_point(|&(s, _)| s < start);
        self.have.insert(at, (start, end));
    }

    /// How many bytes from the start are all there: where an in-order
    /// writer goes on.
    pub fn contiguous(&self) -> u64 {
        match self.have.first() {
            Some(&(0, end)) => end,
            _ => 0,
        }
    }

    /// The file is `size` bytes after all: a stream's size (a
    /// conversion's output) is known only at its end, so its writer is
    /// opened with [`u64::MAX`]. Less than what was written is refused.
    pub fn set_size(&mut self, size: u64) -> std::io::Result<()> {
        if self.have.last().is_some_and(|&(_, end)| end > size) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{size} bytes is less than was written"),
            ));
        }
        self.size = size;
        Ok(())
    }

    /// Every byte of `[offset, offset + len)` is written.
    pub fn has(&self, offset: u64, len: u64) -> bool {
        let end = offset.saturating_add(len);
        self.have.iter().any(|&(s, e)| s <= offset && end <= e)
    }

    /// The first range not written yet, at most `max` bytes of it; `None`
    /// once complete, or while the size is not known.
    pub fn first_gap(&self, max: u64) -> Option<(u64, u64)> {
        if self.size == u64::MAX {
            return None;
        }
        let mut at = 0;
        for &(s, e) in &self.have {
            if s > at {
                break;
            }
            at = at.max(e);
        }
        let end = self
            .have
            .iter()
            .map(|&(s, _)| s)
            .find(|&s| s > at)
            .unwrap_or(self.size);
        (at < self.size).then(|| (at, (end - at).min(max)))
    }

    pub fn is_complete(&self) -> bool {
        self.contiguous() == self.size
    }

    pub fn unsynced(&self) -> u64 {
        self.unsynced
    }

    /// Put what was written on disk: after this, [`BlockWriter::contiguous`]
    /// is safe to save as what a reopen keeps.
    pub async fn sync(&mut self) -> std::io::Result<()> {
        self.file.flush().await?;
        self.file.sync_data().await?;
        self.unsynced = 0;
        Ok(())
    }

    /// The whole file, renamed to `dest` once its SHA-256 is `sha256`
    /// (when one is known): the hash made as it was appended, with no
    /// read of the file, else the file read whole.
    pub async fn finish(mut self, dest: &Path, sha256: Option<&str>) -> Result<(), Unfinished> {
        if !self.is_complete() {
            return Err(Unfinished::Incomplete);
        }
        self.sync().await?;
        drop(self.file);
        if let Some(expected) = sha256 {
            let actual = match self.hashed.take() {
                Some(hashed) if hashed.len == self.size => {
                    super::store::hex(&hashed.hasher.finalize())
                }
                _ => super::store::sha256_file(&self.path).await?,
            };
            if actual != expected {
                let _ = tokio::fs::remove_file(&self.path).await;
                return Err(Unfinished::Damaged);
            }
        }
        tokio::fs::rename(&self.path, dest).await?;
        Ok(())
    }
}

/// The SHA-256 so far of `path`'s first `len` bytes; `None` when `go_on`
/// stopped it first.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (BlockWriter::open_hashed)"
)]
fn hash_prefix(
    path: &Path,
    len: u64,
    mut go_on: impl FnMut() -> bool,
) -> std::io::Result<Option<sha2::Sha256>> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut stopped = false;
    let hashed = super::store::hash_read(&mut file, &mut hasher, len, || {
        stopped = !go_on();
        !stopped
    })?;
    if stopped {
        return Ok(None);
    }
    if hashed.read != len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("{} of the {len} bytes kept were read", hashed.read),
        ));
    }
    Ok(Some(hasher))
}

/// `work` on the blocking pool: hashing a block, or reading the bytes
/// kept, holds no async thread. A panic in it goes on here.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => Ok(done),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sf-sdk-writer-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// As a player seeks: the end first, then the start, then the middle.
    #[tokio::test]
    async fn blocks_in_any_order_make_the_whole_file() {
        let dir = dir("order");
        let film: Vec<u8> = (0..100u8).collect();
        let mut writer = BlockWriter::open(&dir.join("part"), 100, 0).await.unwrap();
        writer.write_at(70, &film[70..]).await.unwrap();
        assert_eq!(writer.contiguous(), 0);
        writer.write_at(0, &film[..30]).await.unwrap();
        assert_eq!(writer.contiguous(), 30);
        assert!(!writer.is_complete());
        writer.write_at(25, &film[25..75]).await.unwrap();
        assert!(writer.is_complete());
        writer
            .finish(&dir.join("done"), Some(&sha(&film)))
            .await
            .unwrap();
        assert_eq!(std::fs::read(dir.join("done")).unwrap(), film);
        assert!(!dir.join("part").exists());
    }

    /// What a read ahead fetches next: the first bytes missing, up to the
    /// next written, at most so many at once.
    #[tokio::test]
    async fn the_first_gap_is_what_is_missing_from_the_start() {
        let dir = dir("first-gap");
        let mut writer = BlockWriter::open(&dir.join("part"), 100, 0).await.unwrap();
        assert_eq!(writer.first_gap(30), Some((0, 30)));
        writer.write_at(0, &[1; 10]).await.unwrap();
        writer.write_at(50, &[1; 10]).await.unwrap();
        assert_eq!(writer.first_gap(100), Some((10, 40)));
        assert!(writer.has(52, 8) && !writer.has(55, 10));
        writer.write_at(10, &[1; 40]).await.unwrap();
        assert_eq!(writer.first_gap(100), Some((60, 40)));
        writer.write_at(60, &[1; 40]).await.unwrap();
        assert_eq!(writer.first_gap(100), None);
        let stream = BlockWriter::open(&dir.join("stream"), u64::MAX, 0)
            .await
            .unwrap();
        assert_eq!(stream.first_gap(100), None);
    }

    #[tokio::test]
    async fn a_file_with_a_gap_does_not_finish() {
        let dir = dir("gap");
        let mut writer = BlockWriter::open(&dir.join("part"), 10, 0).await.unwrap();
        writer.write_at(0, &[1; 4]).await.unwrap();
        writer.write_at(6, &[1; 4]).await.unwrap();
        assert!(matches!(
            writer.finish(&dir.join("done"), None).await,
            Err(Unfinished::Incomplete)
        ));
        assert!(!dir.join("done").exists());
    }

    #[tokio::test]
    async fn a_whole_file_of_other_bytes_is_damaged_and_removed() {
        let dir = dir("damaged");
        let mut writer = BlockWriter::open(&dir.join("part"), 3, 0).await.unwrap();
        writer.write_at(0, b"abd").await.unwrap();
        assert!(matches!(
            writer.finish(&dir.join("done"), Some(&sha(b"abc"))).await,
            Err(Unfinished::Damaged)
        ));
        assert!(!dir.join("part").exists() && !dir.join("done").exists());
    }

    #[tokio::test]
    async fn with_no_hash_known_a_whole_file_is_kept_as_it_is() {
        let dir = dir("no-hash");
        let mut writer = BlockWriter::open(&dir.join("part"), 3, 0).await.unwrap();
        writer.write_at(0, b"abc").await.unwrap();
        writer.finish(&dir.join("done"), None).await.unwrap();
        assert_eq!(std::fs::read(dir.join("done")).unwrap(), b"abc");
    }

    /// A conversion's output, whose size is told at its end.
    #[tokio::test]
    async fn a_stream_of_unknown_size_is_complete_once_its_size_is_told() {
        let dir = dir("stream");
        let mut writer = BlockWriter::open(&dir.join("part"), u64::MAX, 0)
            .await
            .unwrap();
        writer.write_at(0, b"abc").await.unwrap();
        writer.write_at(3, b"de").await.unwrap();
        assert!(!writer.is_complete());
        assert!(writer.set_size(4).is_err());
        writer.set_size(5).unwrap();
        assert!(writer.is_complete());
        writer.finish(&dir.join("done"), None).await.unwrap();
        assert_eq!(std::fs::read(dir.join("done")).unwrap(), b"abcde");
    }

    #[tokio::test]
    async fn a_block_past_the_end_is_refused() {
        let dir = dir("past");
        let mut writer = BlockWriter::open(&dir.join("part"), 4, 0).await.unwrap();
        assert!(writer.write_at(2, &[0; 3]).await.is_err());
        assert_eq!(writer.contiguous(), 0);
    }

    /// A download's piece that came damaged: the file it makes is not
    /// the server's, and is refused at its last byte.
    #[tokio::test]
    async fn a_corrupted_piece_is_refused_at_the_end() {
        let dir = dir("hashed-damaged");
        let film: Vec<u8> = (0..100u8).collect();
        let mut writer = BlockWriter::open_hashed(&dir.join("part"), 100, 0, None, || true)
            .await
            .unwrap()
            .unwrap();
        writer.append(film[..50].to_vec()).await.unwrap();
        let mut piece = film[50..].to_vec();
        piece[3] ^= 1;
        writer.append(piece).await.unwrap();
        assert!(matches!(
            writer.finish(&dir.join("done"), Some(&sha(&film))).await,
            Err(Unfinished::Damaged)
        ));
        assert!(!dir.join("part").exists() && !dir.join("done").exists());
    }

    /// FD-113: at the last byte the file is not read again, so the wait
    /// for it to be done does not grow with its size. Shown by changing
    /// the part on the disk behind the writer: the check is of the bytes
    /// as they were written (what changed on the disk is reread's).
    #[tokio::test]
    async fn the_last_byte_is_checked_without_reading_the_file() {
        let dir = dir("hashed-no-read");
        let part = dir.join("part");
        let film: Vec<u8> = (0..100u8).collect();
        let mut writer = BlockWriter::open_hashed(&part, 100, 0, None, || true)
            .await
            .unwrap()
            .unwrap();
        writer.append(film[..60].to_vec()).await.unwrap();
        writer.append(film[60..].to_vec()).await.unwrap();
        writer.sync().await.unwrap();
        let mut behind = film.clone();
        behind[10] ^= 1;
        std::fs::write(&part, &behind).unwrap();
        writer
            .finish(&dir.join("done"), Some(&sha(&film)))
            .await
            .unwrap();
        assert_eq!(std::fs::read(dir.join("done")).unwrap(), behind);
    }

    /// Cut off part way (a pause, or the app quit) and opened again from
    /// the bytes kept: the file is hashed whole, those bytes too.
    #[tokio::test]
    async fn a_download_opened_again_from_what_it_kept_is_hashed_whole() {
        let dir = dir("hashed-resume");
        let part = dir.join("part");
        let film: Vec<u8> = (0..100u8).collect();
        let mut first = BlockWriter::open_hashed(&part, 100, 0, None, || true)
            .await
            .unwrap()
            .unwrap();
        first.append(film[..40].to_vec()).await.unwrap();
        first.sync().await.unwrap();
        drop(first);
        let mut again = BlockWriter::open_hashed(&part, 100, 40, None, || true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.contiguous(), 40);
        again.append(film[40..].to_vec()).await.unwrap();
        again.sync().await.unwrap();
        // A byte after those kept changed behind it: passing all the same
        // shows the end was not read, so the bytes kept were hashed when
        // it opened.
        let mut behind = film.clone();
        behind[90] ^= 1;
        std::fs::write(&part, &behind).unwrap();
        again
            .finish(&dir.join("done"), Some(&sha(&film)))
            .await
            .unwrap();
    }

    /// Codex/Opus P2: a transfer that goes on in the same process takes
    /// the hash kept when its bytes were synced, and reads none of them
    /// back. Shown by changing the kept bytes behind it: they are not
    /// read, so the file still checks as it was written.
    #[tokio::test]
    async fn a_transfer_going_on_in_this_process_reads_nothing_back() {
        let dir = dir("hashed-kept");
        let part = dir.join("part");
        let film: Vec<u8> = (0..100u8).collect();
        let mut first = BlockWriter::open_hashed(&part, 100, 0, None, || true)
            .await
            .unwrap()
            .unwrap();
        first.append(film[..40].to_vec()).await.unwrap();
        first.sync().await.unwrap();
        let kept = first.hash_so_far();
        drop(first);
        let mut behind = film[..40].to_vec();
        behind[5] ^= 1;
        std::fs::write(&part, &behind).unwrap();
        let mut again = BlockWriter::open_hashed(&part, 100, 40, kept, || true)
            .await
            .unwrap()
            .unwrap();
        again.append(film[40..].to_vec()).await.unwrap();
        again
            .finish(&dir.join("done"), Some(&sha(&film)))
            .await
            .unwrap();
    }

    /// Codex #10: after a restart, the kept bytes' hash stops when told
    /// to (the download paused or removed, the client closing), with
    /// nothing more read; told nothing, it hashes them all.
    #[tokio::test]
    async fn the_hash_of_the_bytes_kept_stops_when_told() {
        let dir = dir("hashed-stop");
        let part = dir.join("part");
        std::fs::write(&part, vec![3u8; 3 << 20]).unwrap();
        let looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = looks.clone();
        let stopped = BlockWriter::open_hashed(&part, 4 << 20, 3 << 20, None, move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 1
        })
        .await
        .unwrap();
        let whole = BlockWriter::open_hashed(&part, 4 << 20, 3 << 20, None, || true)
            .await
            .unwrap();
        assert_eq!(
            (
                stopped.is_none(),
                looks.load(std::sync::atomic::Ordering::Relaxed),
                whole.map(|w| w.contiguous())
            ),
            (true, 2, Some(3 << 20))
        );
    }

    /// A block written anywhere but at the end lets the hash go: the
    /// file is read whole at the end instead, and checked all the same.
    #[tokio::test]
    async fn a_block_written_out_of_order_is_checked_by_reading_the_file() {
        let dir = dir("hashed-out-of-order");
        let part = dir.join("part");
        let film: Vec<u8> = (0..100u8).collect();
        let mut writer = BlockWriter::open_hashed(&part, 100, 0, None, || true)
            .await
            .unwrap()
            .unwrap();
        writer.append(film.clone()).await.unwrap();
        writer.write_at(10, &[0; 5]).await.unwrap();
        assert!(matches!(
            writer.finish(&dir.join("done"), Some(&sha(&film))).await,
            Err(Unfinished::Damaged)
        ));
    }

    /// The offset saved is behind what was written after the last sync:
    /// on reopen what is past it is cut, and what was saved is kept
    /// unless the file is shorter.
    #[tokio::test]
    async fn a_reopen_keeps_the_saved_bytes_or_the_file_s_length_if_shorter() {
        let dir = dir("reopen");
        let part = dir.join("part");
        std::fs::write(&part, vec![7u8; 1000]).unwrap();
        let writer = BlockWriter::open(&part, 2000, 600).await.unwrap();
        assert_eq!(writer.contiguous(), 600);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 600);
        drop(writer);
        let writer = BlockWriter::open(&part, 2000, 5000).await.unwrap();
        assert_eq!(writer.contiguous(), 600);
    }
}
