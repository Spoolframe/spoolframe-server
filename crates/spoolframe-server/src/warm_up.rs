//! The next episode's disk woken ahead of its play
//! (`media.warm_next_episode`): when an episode starts, the first
//! [`WARM_BYTES`] of the show's next episode's file are read at the
//! lowest I/O priority, so a pool of disks asleep since the last episode
//! spins up while this one plays, not as the next one starts.
//!
//! A job of the next up hook ([`crate::next_up`]): only for a next
//! episode, never for an opened item, and not again for a file read in
//! the last [`WARM_AGAIN`] (the same episode started twice, or by two
//! people).

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;

use crate::metrics::Counter;
use crate::next_up::{AheadFor, NextUp, NextUpJob};
use crate::recent::Recent;

/// How much of the file is read: enough to wake every disk of a pool
/// the file is striped over, and the start a player asks for first.
pub const WARM_BYTES: u64 = 64 * 1024 * 1024;

/// How long a file read is not read again.
pub const WARM_AGAIN: Duration = Duration::from_secs(10 * 60);

/// The most files remembered as read lately.
const MAX_WARMED: usize = 1024;

/// Files read, and their bytes, since the server started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WarmUpCounts {
    pub files: u64,
    pub bytes: u64,
    pub failed: u64,
}

pub struct WarmUp {
    on: AtomicBool,
    /// Files read lately: not again for [`WARM_AGAIN`].
    warmed: Recent<PathBuf>,
    files: Counter,
    bytes: Counter,
    failed: Counter,
}

impl std::fmt::Debug for WarmUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WarmUp")
            .field("on", &self.on)
            .finish_non_exhaustive()
    }
}

impl WarmUp {
    /// Reading the next episode's files, on if `on`.
    pub fn new(on: bool) -> Self {
        Self {
            on: AtomicBool::new(on),
            warmed: Recent::new(WARM_AGAIN, MAX_WARMED),
            files: Counter::default(),
            bytes: Counter::default(),
            failed: Counter::default(),
        }
    }

    /// `media.warm_next_episode` changed: from the next episode on.
    pub fn set_on(&self, on: bool) {
        if self.on.swap(on, Ordering::SeqCst) != on {
            tracing::info!(on, "the next episode's disk woken ahead of its play");
        }
    }

    pub fn counts(&self) -> WarmUpCounts {
        WarmUpCounts {
            files: self.files.get(),
            bytes: self.bytes.get(),
            failed: self.failed.get(),
        }
    }

    /// Read the start of `next`'s file, if it is a next episode's and was
    /// not read lately.
    async fn warm(&self, next: &NextUp) {
        // An opened item may never be played: only a next episode's disk.
        if next.target.for_ != AheadFor::NextEpisode {
            return;
        }
        let Some(path) = next.path().await else {
            return;
        };
        if !self.warmed.due(path.to_owned()) {
            return;
        }
        let id = &next.target.id;
        let started = Instant::now();
        match read_start(path.to_owned(), WARM_BYTES).await {
            Ok(bytes) => {
                self.files.inc();
                self.bytes.add(bytes);
                // At info, as "read a subtitle ahead" is: at most once per
                // file in 10 minutes, and the only sign on a server without
                // metrics that the warm-up ran.
                tracing::info!(%id, path = %path.display(), bytes, secs = started.elapsed().as_secs_f32(), "the next episode's disk woken");
            }
            Err(e) => {
                self.failed.inc();
                tracing::warn!(%id, path = %path.display(), error = %e, "cannot wake the next episode's disk");
            }
        }
    }
}

impl NextUpJob for WarmUp {
    fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    fn work<'a>(&'a self, next: &'a NextUp) -> BoxFuture<'a, ()> {
        Box::pin(self.warm(next))
    }
}

/// Up to `limit` bytes of the file at `path`, read and thrown away on a
/// thread of its own at the lowest CPU and I/O priority, which ends with
/// the read: no thread a playback uses is ever slowed. How many were read.
async fn read_start(path: PathBuf, limit: u64) -> std::io::Result<u64> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("warm-up".into())
        .spawn(move || {
            spoolframe_media::sandbox::low_priority_this_thread();
            #[expect(clippy::disallowed_methods, reason = "on the warm-up's own thread")]
            let read = std::fs::File::open(&path)
                .and_then(|file| std::io::copy(&mut file.take(limit), &mut std::io::sink()));
            let _ = tx.send(read);
        })?;
    rx.await
        .unwrap_or_else(|_| Err(std::io::Error::other("the read's thread ended")))
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    /// Only the start of a file past the limit is read; a shorter file is
    /// read whole.
    #[tokio::test]
    async fn only_the_start_of_a_file_is_read() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-warm-up").await;
        let big = dir.as_ref().join("big.mkv");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(WARM_BYTES + 4096)
            .unwrap();
        assert_eq!(read_start(big, WARM_BYTES).await.unwrap(), WARM_BYTES);
        let small = dir.as_ref().join("small.mkv");
        std::fs::write(&small, [7u8; 1000]).unwrap();
        assert_eq!(read_start(small, WARM_BYTES).await.unwrap(), 1000);
        assert!(
            read_start(dir.as_ref().join("gone.mkv"), WARM_BYTES)
                .await
                .is_err()
        );
    }
}
