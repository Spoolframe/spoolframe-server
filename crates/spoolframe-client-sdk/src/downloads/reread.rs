//! Reading a done download back from the disk (FD-113). A download's
//! bytes are hashed as they are written, so it is done at its last byte;
//! what that cannot catch (a block written at the wrong offset, a bad
//! write to the disk) this does, afterwards. One file at a time, a step
//! at a time on the blocking pool, and only while the device is quiet
//! ([`super::Activity`]): no file being transferred, no playback the SDK
//! runs open ([`crate::ManagedPlayback`], until it is closed, paused or
//! not), and the app not in the background
//! ([`super::Downloads::set_app_state`]). Quiet is checked before each
//! step and between the MiB pieces of a step, on the thread that reads.
//! It gives way to each, and goes on where it stopped, on the same copy
//! of the file: one replaced meanwhile (deleted and downloaded again) is
//! left, and its new copy read back whole.
//!
//! A file that passes is marked so in its manifest
//! ([`Manifest::unverified`] cleared), so a pass is never repeated across
//! restarts; one cut off by a restart starts again from its first byte.
//! A file that does not pass is downloaded again; damaged a second time
//! in a row, its download fails ([`Manifest::rereads_failed`]). What is
//! found is written only over the manifest as it was read, so a download
//! removed meanwhile (by another client on the same directory too) is
//! never made again, and one changed meanwhile keeps the change: its
//! manifest is read again and what was found written over that.
//!
//! The page cache: a file read back seconds after it was written is
//! mostly still in the OS's cache, which would only hash again what the
//! transfer hashed. On Linux and Android each step first drops the
//! file's clean cached pages from where it reads on
//! (`posix_fadvise(DONTNEED)`; the file was synced at Done), so the step
//! reads storage unless another reader caches the pages again meanwhile.
//! On Apple platforms the read back's descriptor is opened with
//! `F_NOCACHE`, so its reads do not fill the cache; pages already cached
//! by another reader may still be served. Elsewhere the cache is not
//! bypassed. No platform bypasses the storage device's own cache.
//!
//! A Done file plays while it is read back: the app's own player of a
//! downloaded file is not a playback the SDK knows of.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::Digest as _;
use spoolframe_protocol::downloads::{DownloadFailure, DownloadState};
use tokio::sync::watch;

use super::store::{Manifest, Store, hash_read, hex, searchable_changed};
use super::{DownloadEvent, DownloadPhase, EntryKind, Shared, on_disk};

/// How much one turn on the blocking pool reads: between two, the device
/// is looked at again, and a client closing ends the read.
const STEP: u64 = 8 << 20;

/// Until the client is closed: read back each download that is due,
/// those left from before first, then each as it is done
/// ([`Shared::reread_later`]).
pub(super) async fn run(shared: Arc<Shared>) {
    let Some(store) = shared.store.clone() else {
        return;
    };
    let mut gate = Gate::of(&shared);
    // The directory's scan is a read of every manifest: not while busy.
    if gate.open(&shared).await.is_err() || queue_left(&shared, &store).await.is_err() {
        return;
    }
    loop {
        if check_due(&shared, &store, &mut gate).await.is_err() {
            return;
        }
        tokio::select! {
            () = shared.reread_wake.notified() => {}
            _ = gate.closed.wait_for(|closed| *closed) => return,
        }
    }
}

/// The client closed.
#[derive(Debug)]
struct Closed;

/// Queue the downloads left due from before (the app quit before their
/// reread passed): the whole directory is read once, at the start; after
/// that each is queued as it is done.
async fn queue_left(shared: &Shared, store: &Store) -> Result<(), Closed> {
    let store = store.clone();
    let left = on_disk(move || due(&store)).await.map_err(|_| Closed)?;
    shared.reread_queue.lock().extend(left);
    Ok(())
}

/// Read back every download queued, one at a time.
async fn check_due(shared: &Shared, store: &Store, gate: &mut Gate) -> Result<(), Closed> {
    loop {
        let Some(key) = shared.reread_queue.lock().pop_front() else {
            return Ok(());
        };
        let found = super::find_blocking(store, &key)
            .await
            .map_err(|_| Closed)?;
        if let Some(m) = found.filter(is_due) {
            reread(shared, store, &m, gate).await?;
        }
    }
}

/// The keys of the downloads done whose file is still to be read back,
/// oldest first.
fn due(store: &Store) -> Vec<String> {
    store
        .scan()
        .into_iter()
        .filter(is_due)
        .map(|m| m.key)
        .collect()
}

fn is_due(m: &Manifest) -> bool {
    m.phase == DownloadPhase::Done && m.unverified && m.sha256.is_some()
}

/// What stops a reread: the device not quiet, or the client closing.
struct Gate {
    activity: watch::Receiver<super::Activity>,
    closed: watch::Receiver<bool>,
}

impl Gate {
    fn of(shared: &Shared) -> Self {
        Self {
            activity: shared.activity.subscribe(),
            closed: shared.closed.subscribe(),
        }
    }

    /// Until the device is quiet: whether that had to be waited for. The
    /// client closing is [`Closed`]. `shared` is only for a test's hold.
    #[cfg_attr(
        not(any(test, feature = "test-holds")),
        expect(unused_variables, reason = "the hold is a test's")
    )]
    async fn open(&mut self, shared: &Shared) -> Result<bool, Closed> {
        let mut waited = false;
        loop {
            if *self.closed.borrow_and_update() {
                return Err(Closed);
            }
            if self.activity.borrow_and_update().quiet() {
                return Ok(waited);
            }
            if !waited {
                #[cfg(any(test, feature = "test-holds"))]
                shared.holds.reread_waiting.wait().await;
            }
            waited = true;
            // Both senders are the client's downloads', which this holds.
            tokio::select! {
                _ = self.activity.changed() => {}
                _ = self.closed.changed() => {}
            }
        }
    }
}

/// Which copy of a file: a file deleted and made again under the same
/// name (a download removed and downloaded again) is another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl FileId {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                modified: meta.modified().ok(),
                len: meta.len(),
            }
        }
    }

    /// The copy at `path` now; `None` with none there.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (reread)"
    )]
    fn at(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Self::of(&meta))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A done file being read back: the one copy it was opened as, and the
/// hash of what was read of it so far.
struct Reading {
    path: PathBuf,
    file: std::fs::File,
    id: FileId,
    hasher: sha2::Sha256,
    at: u64,
}

/// What one step of a [`Reading`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stepped {
    /// Read [`STEP`] bytes; there is more.
    More,
    /// The device became busy: stopped where it was, to go on later.
    Paused,
    /// Read to the end.
    End,
    /// The file at its path is another copy now: this one is left.
    Replaced,
}

impl Reading {
    /// Open `path` to read it back.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (reread)"
    )]
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let file = std::fs::File::open(&path)?;
        uncached(&file);
        let id = FileId::of(&file.metadata()?);
        Ok(Self {
            path,
            file,
            id,
            hasher: sha2::Sha256::new(),
            at: 0,
        })
    }

    /// Read on at most [`STEP`] bytes while `quiet` says the device is.
    /// Blocking: on the blocking pool only.
    fn step(&mut self, quiet: impl Fn() -> bool) -> std::io::Result<Stepped> {
        if !quiet() {
            return Ok(Stepped::Paused);
        }
        if FileId::at(&self.path)? != Some(self.id) {
            return Ok(Stepped::Replaced);
        }
        drop_cached(&self.file, self.at);
        let hashed = hash_read(&mut self.file, &mut self.hasher, STEP, &quiet)?;
        self.at += hashed.read;
        Ok(if hashed.at_end {
            Stepped::End
        } else if hashed.read < STEP {
            Stepped::Paused
        } else {
            Stepped::More
        })
    }
}

/// The file's clean pages cached from `from` on are dropped, so what is
/// read next comes from storage (Linux, Android).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn drop_cached(file: &std::fs::File, from: u64) {
    use std::os::fd::AsRawFd as _;
    // A offset too large for this off_t (32-bit Android): from the start.
    let from = libc::off_t::try_from(from).unwrap_or(0);
    // SAFETY: the descriptor is open for the call; fadvise touches no
    // memory of ours, and its advice is only advice.
    let _ = unsafe { libc::posix_fadvise(file.as_raw_fd(), from, 0, libc::POSIX_FADV_DONTNEED) };
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn drop_cached(_file: &std::fs::File, _from: u64) {}

/// The descriptor's reads go around the cache (Apple platforms).
#[cfg(target_vendor = "apple")]
fn uncached(file: &std::fs::File) {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open for the call; F_NOCACHE takes an int
    // and touches no memory of ours.
    let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) };
}

#[cfg(not(target_vendor = "apple"))]
fn uncached(_file: &std::fs::File) {}

/// Read `m`'s file back and hash it, giving way while the device is
/// busy: passed, it is no longer due; damaged, it is downloaded again,
/// or fails the second time in a row. One changed meanwhile (removed,
/// downloaded again) is left; one whose file was replaced is queued
/// again, for its new copy.
async fn reread(
    shared: &Shared,
    store: &Store,
    m: &Manifest,
    gate: &mut Gate,
) -> Result<(), Closed> {
    let (Some(path), Some(expected)) = (store.media(m), m.sha256.clone()) else {
        return Ok(());
    };
    #[cfg(any(test, feature = "test-holds"))]
    shared.holds.reread_starting.wait().await;
    // Opening reads nothing: the first step's gate is the loop's.
    let opened = {
        let path = path.clone();
        on_disk(move || Reading::open(path))
            .await
            .map_err(|_| Closed)?
    };
    let (copy, passed) = match opened {
        Ok(mut reading) => loop {
            // Paused: what the download is now decides whether it goes on.
            if gate.open(shared).await? && !still_due(store, m).await? {
                return Ok(());
            }
            let (quiet, closed) = (gate.activity.clone(), gate.closed.clone());
            let (back, stepped) = on_disk(move || {
                let stepped = reading.step(|| quiet.borrow().quiet() && !*closed.borrow());
                (reading, stepped)
            })
            .await
            .map_err(|_| Closed)?;
            reading = back;
            #[cfg(any(test, feature = "test-holds"))]
            shared.holds.reread_stepped.wait().await;
            match stepped {
                Ok(Stepped::More | Stepped::Paused) => {}
                Ok(Stepped::End) => {
                    let digest = hex(&reading.hasher.finalize());
                    break (Some(reading.id), digest == expected);
                }
                Ok(Stepped::Replaced) => {
                    tracing::debug!(
                        key = m.key,
                        "a download's file was replaced while it was read back; its new copy is read back"
                    );
                    shared.reread_queue.lock().push_back(m.key.clone());
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(key = m.key, error = %e, "a download's file was not read back; read at the next start");
                    return Ok(());
                }
            }
        },
        // Gone, with its manifest still done: as damaged.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, false),
        Err(e) => {
            tracing::warn!(key = m.key, error = %e, "a download's file was not opened to read back; read at the next start");
            return Ok(());
        }
    };
    if let Err(e) = decide(shared, store, m, path, copy, passed).await {
        tracing::warn!(key = m.key, error = %e, "what reading a download back found was not kept");
    }
    #[cfg(any(test, feature = "test-holds"))]
    shared.holds.reread_decided.wait().await;
    Ok(())
}

/// `m` is still the download due that was being read back.
async fn still_due(store: &Store, m: &Manifest) -> Result<bool, Closed> {
    let (store, key, sha256) = (store.clone(), m.key.clone(), m.sha256.clone());
    on_disk(move || {
        store
            .find(&key)
            .is_some_and(|now| is_due(&now) && now.sha256 == sha256)
    })
    .await
    .map_err(|_| Closed)
}

/// What one try of [`decide`]'s came to.
enum Decided {
    /// Nothing: the download went, or is no longer the one due.
    Left,
    /// Nothing: another client changed its manifest since it was read.
    Changed,
    /// Its file is another copy than the one read: read back again.
    Replaced,
    /// The download as it is now.
    Written(Box<Manifest>),
}

/// The reason a download fails when its file is damaged on the disk
/// twice in a row.
const DAMAGED_AGAIN: &str =
    "The file was damaged on this device's storage twice; check the storage, then try again";

/// How many times [`decide`] writes what was found over a manifest that
/// another client changed under it, before it reads the file back again.
const DECIDE_TRIES: usize = 8;

/// Keep what reading `m`'s file back found: `passed`, or not. Written only
/// over the manifest as it is read here, with the file at `path` still
/// the `copy` read; a damaged file goes, and its download is prepared
/// again, or fails the second time in a row. A manifest another client
/// changed between the read and the write (a rename, a hold) is read
/// again and the verdict written over it: dropped, a damaged file would
/// stay Done and playable until the next start's scan.
async fn decide(
    shared: &Shared,
    store: &Store,
    m: &Manifest,
    path: PathBuf,
    copy: Option<FileId>,
    passed: bool,
) -> Result<(), crate::SdkError> {
    // Damaged: as the manager moves it, not while it moves an add-on of it.
    let claim = shared.claim(&m.key);
    let _claimed = match passed {
        true => None,
        false => Some(claim.lock().await),
    };
    for _ in 0..DECIDE_TRIES {
        match decide_once(shared, store, m, path.clone(), copy, passed).await? {
            Decided::Changed => {}
            Decided::Left => return Ok(()),
            Decided::Replaced => {
                shared.reread_queue.lock().push_back(m.key.clone());
                return Ok(());
            }
            Decided::Written(now) => return told(shared, *now, passed).await,
        }
    }
    tracing::info!(
        key = m.key,
        "a download kept changing while what reading it back found was written; it is read back again"
    );
    shared.reread_queue.lock().push_back(m.key.clone());
    Ok(())
}

/// One try of [`decide`]'s: the manifest read, and the verdict written
/// over it if no one changed it since.
async fn decide_once(
    shared: &Shared,
    store: &Store,
    m: &Manifest,
    path: PathBuf,
    copy: Option<FileId>,
    passed: bool,
) -> Result<Decided, crate::SdkError> {
    // Read first, as it is now; written below only over these bytes:
    // another client on the same directory may change or remove it
    // between.
    let read = {
        let (store, m) = (store.clone(), m.clone());
        on_disk(move || store.read_with_bytes(&m))
            .await?
            .map_err(super::disk)?
    };
    let Some((bytes, before)) = read else {
        return Ok(Decided::Left);
    };
    if !is_due(&before) || before.sha256 != m.sha256 {
        return Ok(Decided::Left);
    }
    #[cfg(any(test, feature = "test-holds"))]
    shared.holds.reread_deciding.wait().await;
    let store = store.clone();
    shared
        .writing(move || -> std::io::Result<Decided> {
            if FileId::at(&path)? != copy {
                return Ok(Decided::Replaced);
            }
            let mut now = before.clone();
            now.unverified = false;
            if passed {
                now.rereads_failed = 0;
            } else if now.rereads_failed > 0 {
                now.rereads_failed = 0;
                now.offset = 0;
                now.phase = DownloadPhase::Failed {
                    reason: DAMAGED_AGAIN.to_owned(),
                    cause: DownloadFailure::Other,
                };
            } else {
                now.rereads_failed = 1;
                now.offset = 0;
                // Asked about again: the server let it go once it was
                // done, and prepares it anew when it has not.
                now.phase = DownloadPhase::Preparing {
                    server: DownloadState::Waiting,
                };
            }
            if !store.replace_if(&bytes, &now, searchable_changed(&before, &now))? {
                return Ok(Decided::Changed);
            }
            if !passed {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (reread::decide)"
                )]
                let removed = std::fs::remove_file(&path);
                if let Err(e) = removed
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(key = now.key, error = %e, "a damaged download's file was not removed");
                }
            }
            Ok(Decided::Written(Box::new(now)))
        })
        .await?
        .map_err(super::disk)
}

/// Tell what [`decide`] wrote: `now`, the download as it is.
async fn told(shared: &Shared, now: Manifest, passed: bool) -> Result<(), crate::SdkError> {
    if passed {
        // Nothing an app shows changed.
        return Ok(());
    }
    let again = matches!(now.phase, DownloadPhase::Preparing { .. });
    tracing::warn!(
        key = now.key,
        again,
        "a done download's file read back is damaged"
    );
    // One profile's view for both: the Changed that shows it preparing
    // (or failed) is never missed by one told it is damaged.
    let generation = shared.locks.profile_generation();
    if shared.shown(&now).is_ok() {
        shared.send(generation, DownloadEvent::Changed(shared.view(&now)));
        if again {
            shared.send(
                generation,
                DownloadEvent::Damaged {
                    key: now.key.clone(),
                },
            );
        }
    }
    if now.kind == EntryKind::Track {
        shared.emit_music(&now).await;
    }
    if again {
        shared.rouse(&now.key);
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
#[path = "reread_tests.rs"]
mod tests;
