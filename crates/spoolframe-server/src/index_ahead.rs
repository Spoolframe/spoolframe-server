//! Keyframes read ahead of any play (`experimental.index_ahead`).
//!
//! An HLS playback with its video copied is cut at the film's keyframes
//! (PX-25). Matroska and MP4 list them in an index, read in moments; a
//! transport stream (`.ts`, `.m2ts`) lists none, so its first such play
//! reads every packet of the file first: 155 s for a 58 GB remux on the
//! dev server, past the 135 s an app waits for the playback to start.
//! With the switch on, each such file is read before anyone plays it, and
//! the list is kept on disk ([`spoolframe_media::KeyframeStore`]).
//!
//! The items come from the walk shared with the background OCR
//! ([`crate::ahead`]): the newest first, then every movie and episode.
//!
//! One file at a time, at the lowest CPU and I/O priority, and started
//! only while no conversion runs and no playback is being prepared
//! ([`Encoding`]). A read is one ffprobe run that cannot be paused: once
//! started it runs to its end, at that priority, even if an encode starts.
//! A play of the file being read waits for that read rather than starting
//! another ([`spoolframe_media::Prober::keyframes_ahead`]).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures_util::future::BoxFuture;
use spoolframe_media::{Ahead, ProbeError, Prober};
use spoolframe_types::MediaId;

use crate::ahead::{AheadJob, AheadWalk, AheadWorker};
use crate::encode::Encoding;
use crate::metrics::Counter;

/// The keyframes read ahead's worker.
pub type IndexAhead = AheadWorker<IndexJob>;

/// Keyframes read ahead: each file's read with ffprobe.
pub struct IndexJob {
    prober: Arc<Prober>,
    scanned: Counter,
    failed: Counter,
    read_bytes: Counter,
    /// ms spent reading.
    read_ms: Counter,
}

/// The reads ahead's work now, and done since the server started.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexAheadCounts {
    pub queued: u64,
    pub scanned: u64,
    pub failed: u64,
    pub read_bytes: u64,
    pub read_seconds: f64,
}

impl IndexAhead {
    /// Reads ahead, on if `on`, fed by `walk`, each started only while
    /// nothing in `encoding` runs.
    pub fn start(
        walk: &Arc<AheadWalk>,
        prober: Arc<Prober>,
        encoding: Encoding,
        on: bool,
    ) -> Arc<Self> {
        let job = IndexJob {
            prober,
            scanned: Counter::default(),
            failed: Counter::default(),
            read_bytes: Counter::default(),
            read_ms: Counter::default(),
        };
        AheadWorker::spawn(walk, job, encoding, None, on)
    }

    /// The work now, and what was done.
    pub fn counts(&self) -> IndexAheadCounts {
        let job = self.job();
        IndexAheadCounts {
            queued: self.queued(),
            scanned: job.scanned.get(),
            failed: job.failed.get(),
            read_bytes: job.read_bytes.get(),
            read_seconds: job.read_ms.get() as f64 / 1000.0,
        }
    }
}

impl AheadJob for IndexJob {
    const WHAT: &'static str = "keyframes read ahead";

    fn work<'a>(
        &'a self,
        worker: &'a IndexAhead,
        id: &'a MediaId,
        path: &'a Path,
    ) -> BoxFuture<'a, bool> {
        Box::pin(self.read(worker, id, path))
    }
}

impl IndexJob {
    /// Read `path`'s keyframes once nothing converts; whether it is
    /// settled: read, kept, indexed, or failed for a reason of the
    /// file's. Given up, its ffprobe killed, when the switch is turned
    /// off or the server stops; a play waiting on it then reads the file
    /// itself.
    async fn read(&self, worker: &IndexAhead, id: &MediaId, path: &Path) -> bool {
        worker
            .wait_for(None, || !worker.going() || worker.encoding().running() == 0)
            .await;
        if !worker.going() {
            return false;
        }
        let started = Instant::now();
        let read = tokio::select! {
            read = self.prober.keyframes_ahead(path) => read,
            () = worker.wait_for(None, || !worker.going()) => {
                tracing::debug!(%id, "keyframes read ahead given up");
                return false;
            }
        };
        match read {
            Ok(Ahead::Scanned { bytes }) => {
                let took = started.elapsed();
                self.scanned.inc();
                self.read_bytes.add(bytes);
                self.read_ms.add(took.as_millis() as u64);
                tracing::info!(%id, bytes, secs = took.as_secs_f32(), "keyframes read ahead");
                true
            }
            Ok(Ahead::Known | Ahead::Indexed) => true,
            Err(e) => {
                self.failed.inc();
                self.read_ms.add(started.elapsed().as_millis() as u64);
                tracing::warn!(%id, error = %e, "cannot read keyframes ahead");
                // A timeout is the moment's (a busy disk at the idle
                // priority), not the file's: the next walk tries again.
                !matches!(e, ProbeError::TimedOut { .. })
            }
        }
    }
}
