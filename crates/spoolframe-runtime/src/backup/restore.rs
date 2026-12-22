//! Restoring a backup (RFC-012), by the CLI, with the server stopped.
//!
//! The backup is opened into a staging directory inside the state
//! directory, and only once its seal, every chunk and every file's hash
//! have checked are its files moved into place: a wrong password or a
//! damaged file changes nothing. What a state directory held is moved
//! aside, never deleted, and only with `--replace`; a failure part way
//! through the moves puts everything back.
//!
//! Run as root, the CLI acts as the state directory's owner once the
//! backup file is open ([`super::owner::AsOwner`]): the directory is
//! theirs to fill with links, and what is written is then theirs.
//!
//! The backup holds the secrets unwrapped (RFC-013). They are wrapped in
//! the staging directory, before anything is moved, under a new master
//! key kept there in the clear (`master.key`): the restore runs as the
//! state directory's owner and never calls `systemd-creds`, which needs
//! root. Where sealing is on, the next start seals the new key to this
//! machine (`spoolframe-server secrets seal`, the NixOS module's one-shot
//! unit), in place of whatever sealed key was there before.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::archive::{self, BackupError, Manifest, WorkDir};
use crate::files::state_lock::{
    ASIDE_PREFIX, JOURNAL_FILE, Journal, LockError, STAGING_PREFIX, UNDONE_MARK,
};
pub use crate::files::state_lock::{LOCK_FILE, StateLock, lock_state};

/// The file in a restore's staging directory that says it is one: only a
/// `.restoring-*` directory with it (or empty, cut off before it was
/// written) is a restore's to remove.
const STAGING_MARK: &str = ".staging";

/// Why a restore did not happen.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error(
        "a server is running on {0}; stop it first: a restore never writes \
         under a running server"
    )]
    Running(PathBuf),
    #[error(
        "{0} is not empty; restore into an empty state directory, or give --replace \
         to move what is there aside"
    )]
    NotEmpty(PathBuf),
    #[error(
        "this backup is from a newer server (its database is at migration {theirs}, \
         this server knows {ours}): restore it with that version or a later one"
    )]
    NewerServer { theirs: i64, ours: i64 },
    #[error(transparent)]
    Backup(#[from] BackupError),
    #[error(transparent)]
    Sealing(#[from] crate::sealing::SealingError),
    #[error(transparent)]
    CutOff(LockError),
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    /// A move failed part way: `undo` says how far it was put back, and
    /// `aside` is where the old state is if it was not.
    #[error("{path}: {source}; {}", undo_said(.aside.as_deref(), *.undo))]
    Failed {
        path: PathBuf,
        source: io::Error,
        aside: Option<PathBuf>,
        undo: Undo,
    },
}

/// How far a restore whose moves failed was put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undo {
    /// Every move undone, and what the restore made removed.
    Done,
    /// Every move undone, but what the restore made is not all removed:
    /// the next to take the state directory's lock clears it, moving
    /// nothing.
    AtNextLock,
    /// Not every move undone.
    Partial,
}

fn undo_said(aside: Option<&Path>, undo: Undo) -> String {
    match (undo, aside) {
        (Undo::Done, _) => "the restore was undone, and the state directory is as it was".into(),
        (Undo::AtNextLock, _) => "the restore was undone; what it left beside the state \
             directory's files is cleared at the server's next start, or by the next restore"
            .into(),
        (Undo::Partial, Some(aside)) => format!(
            "the restore could not be undone in full: what the state directory held is \
             in {}, and some of the backup's files are in the state directory",
            aside.display()
        ),
        (Undo::Partial, None) => "the restore could not be undone in full: some of the \
             backup's files are in the state directory"
            .into(),
    }
}

impl From<LockError> for RestoreError {
    fn from(e: LockError) -> Self {
        match e {
            LockError::Running(dir) => Self::Running(dir),
            LockError::Io { path, source } => Self::Io { path, source },
            e @ LockError::CutOffRestore { .. } => Self::CutOff(e),
        }
    }
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> RestoreError + '_ {
    move |source| RestoreError::Io {
        path: path.to_owned(),
        source,
    }
}

/// The last migration this server knows.
pub fn known_migration() -> i64 {
    crate::store::migrator()
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(0)
}

/// A restore done.
#[derive(Debug)]
pub struct Restored {
    pub manifest: Manifest,
    /// Where the state directory that was there went, with `--replace`.
    pub moved_aside: Option<PathBuf>,
}

/// Restore the backup `file`, open as `backup`, opened with `password`,
/// as `state_dir`.
/// Refused while a server runs there, over a state directory with
/// anything in it unless `replace`, and from a newer server. An older
/// server's database is migrated at the next start. The state
/// directory's lock is held throughout, so no server starts under it.
///
/// Everything happens inside the state directory, never by renaming it:
/// it may be a Docker volume or systemd's own directory, a mount point
/// that cannot be renamed, and nothing outside it is on its file system.
/// The backup is opened into `.restoring-<random>` there; what was there
/// is moved into `.before-restore-<random>`; then the opened files are
/// moved up. A state directory this made is removed again if the restore
/// fails.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn restore(
    backup: File,
    file: &Path,
    password: &[u8],
    state_dir: &Path,
    replace: bool,
) -> Result<Restored, RestoreError> {
    let created = crate::files::make_private_dir(state_dir).map_err(at(state_dir))?;
    let lock = lock_state(state_dir)?;
    let result = (|| {
        remove_stale_staging(state_dir)?;
        let occupied = occupied(state_dir)?;
        if occupied && !replace {
            return Err(RestoreError::NotEmpty(state_dir.to_owned()));
        }
        restore_into(backup, file, password, state_dir, occupied)
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(state_dir.join(LOCK_FILE));
        let _ = fs::remove_dir(state_dir);
    }
    drop(lock);
    result
}

/// Remove what a restore cut off by a crash while it opened the backup
/// left: its staging directory holds the backup's files in the clear.
/// Only a restore's own: named as it names one, a directory, and marked
/// ([`STAGING_MARK`]) or empty; anything else is the operator's, and is
/// left to the check for an empty state directory. Under the lock, so
/// never a restore that is running.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn remove_stale_staging(state_dir: &Path) -> Result<(), RestoreError> {
    for entry in fs::read_dir(state_dir).map_err(at(state_dir))? {
        let entry = entry.map_err(at(state_dir))?;
        let ours = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix(STAGING_PREFIX))
            .is_some_and(|random| {
                random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit())
            });
        let path = entry.path();
        if !ours || !entry.file_type().map_err(at(&path))?.is_dir() {
            continue;
        }
        let marked = fs::symlink_metadata(path.join(STAGING_MARK)).is_ok();
        let empty = fs::read_dir(&path).map_err(at(&path))?.next().is_none();
        if marked || empty {
            fs::remove_dir_all(&path).map_err(at(&path))?;
        }
    }
    Ok(())
}

/// `dir`'s entries, but those named in `skip`, in name order.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn entries(dir: &Path, skip: &[&str]) -> io::Result<Vec<std::ffi::OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if !skip.iter().any(|s| name == *s) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn restore_into(
    backup: File,
    file: &Path,
    password: &[u8],
    state_dir: &Path,
    occupied: bool,
) -> Result<Restored, RestoreError> {
    let staging = WorkDir::new_in(state_dir, STAGING_PREFIX)?;
    let mark = staging.path().join(STAGING_MARK);
    crate::files::create_private(&mark).map_err(at(&mark))?;
    let manifest = archive::open_file(backup, file, password, staging.path())?;
    let ours = known_migration();
    if manifest.migration > ours {
        return Err(RestoreError::NewerServer {
            theirs: manifest.migration,
            ours,
        });
    }
    staged_database(staging.path(), &manifest)?;
    crate::sealing::wrap_under_new_key(staging.path())?;
    // On disk before any is moved into place.
    for entry in &manifest.files {
        let path = staging.path().join(&entry.path);
        File::open(&path)
            .and_then(|f| f.sync_all())
            .map_err(at(&path))?;
    }
    let aside = install(staging, state_dir, occupied, &RealDisk)?;
    Ok(Restored {
        manifest,
        moved_aside: aside,
    })
}

/// The last name in `path`, as a journal holds it.
fn name(path: &Path) -> String {
    path.file_name()
        .expect("a name of its own")
        .to_string_lossy()
        .into_owned()
}

/// What [`install`] does to the file system and must survive failing:
/// [`RealDisk`], or in a test, one that fails where told.
trait Disk {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    fn remove_dir(&self, dir: &Path) -> io::Result<()>;
    fn remove_file(&self, file: &Path) -> io::Result<()>;
}

struct RealDisk;

#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
impl Disk for RealDisk {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        crate::files::sync_dir(dir)
    }
    fn remove_dir(&self, dir: &Path) -> io::Result<()> {
        fs::remove_dir(dir)
    }
    fn remove_file(&self, file: &Path) -> io::Result<()> {
        fs::remove_file(file)
    }
}

/// Move the opened backup in `staging` into `state_dir`, what is there
/// moved aside first when `occupied`: where it went, if anywhere.
///
/// Once its [`Journal`] may be on disk, staging is the journal's: whoever
/// takes the lock next reads both to put the state directory back. So
/// from there on, staging is kept whatever fails, and goes only once the
/// journal is gone. A staging directory left with no journal is a marked
/// one, which the next restore removes.
///
/// A failed move is undone here; once every one is, staging says so
/// ([`UNDONE_MARK`]) before anything is cleaned up, so the next lock
/// moves nothing if the cleanup fails.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn install(
    staging: WorkDir,
    state_dir: &Path,
    occupied: bool,
    disk: &dyn Disk,
) -> Result<Option<PathBuf>, RestoreError> {
    let staging_name = name(staging.path());
    let aside = if occupied {
        let aside = state_dir.join(format!(
            "{ASIDE_PREFIX}{}",
            crate::files::random_hex(8).map_err(BackupError::from)?
        ));
        archive::new_private_dir(&aside).map_err(at(&aside))?;
        Some(aside)
    } else {
        None
    };
    // On disk before the first move: a restore cut off from here on is
    // put back by whoever takes the lock next.
    let up = entries(staging.path(), &[STAGING_MARK]).map_err(at(staging.path()))?;
    let journal = Journal {
        staging: staging_name.clone(),
        aside: aside.as_deref().map(name),
        up: up
            .iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect(),
    };
    let journal_path = state_dir.join(JOURNAL_FILE);
    if let Err(e) = crate::identity::write_new(
        &journal_path,
        &serde_json::to_vec(&journal).expect("a journal serializes"),
    )
    .and_then(|()| disk.sync_dir(state_dir))
    {
        // Put in place whole or not at all; there, it is staging's.
        if !matches!(fs::symlink_metadata(&journal_path), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            staging.keep();
        }
        return Err(at(&journal_path)(e));
    }
    // Each rename done, from and to, so a failure can undo them.
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut moves = || -> Result<(), (PathBuf, io::Error)> {
        if let Some(aside) = &aside {
            let aside_name = name(aside);
            let names = entries(
                state_dir,
                &[LOCK_FILE, JOURNAL_FILE, &staging_name, &aside_name],
            )
            .map_err(|e| (state_dir.to_owned(), e))?;
            for entry in names {
                let (from, to) = (state_dir.join(&entry), aside.join(&entry));
                disk.rename(&from, &to).map_err(|e| (from.clone(), e))?;
                moved.push((from, to));
            }
        }
        for entry in &up {
            let (from, to) = (staging.path().join(entry), state_dir.join(entry));
            disk.rename(&from, &to).map_err(|e| (to.clone(), e))?;
            moved.push((from, to));
        }
        Ok(())
    };
    if let Err((path, source)) = moves() {
        // Back the way they came, the restored files out first.
        let undone = moved
            .iter()
            .rev()
            .all(|(from, to)| disk.rename(to, from).is_ok());
        let undo = if undone {
            // Said in staging, on disk, before the first step that may
            // fail and leave the journal: then the next lock moves
            // nothing. Only once the journal is gone does staging go.
            let mark = staging.path().join(UNDONE_MARK);
            let cleaned = crate::files::create_private(&mark)
                .and_then(|file| file.sync_all())
                .and_then(|()| disk.sync_dir(staging.path()))
                .and_then(|()| disk.sync_dir(state_dir))
                .and_then(|()| match &aside {
                    Some(aside) => disk.remove_dir(aside),
                    None => Ok(()),
                })
                .and_then(|()| disk.remove_file(&journal_path))
                .and_then(|()| disk.sync_dir(state_dir));
            if cleaned.is_ok() {
                Undo::Done
            } else {
                staging.keep();
                Undo::AtNextLock
            }
        } else {
            // Left with its journal for the next to take the lock: what
            // it moves back goes into staging, which stays for it.
            staging.keep();
            Undo::Partial
        };
        return Err(RestoreError::Failed {
            path,
            source,
            aside,
            undo,
        });
    }
    // Every move on disk, then the journal gone: the restore is done, and
    // nothing to put back. Until then, a failure leaves the journal to
    // undo the restore at the next lock, and staging with it.
    let finished = disk
        .sync_dir(state_dir)
        .map_err(at(state_dir))
        .and_then(|()| match &aside {
            Some(aside) => disk.sync_dir(aside).map_err(at(aside)),
            None => Ok(()),
        })
        .and_then(|()| disk.remove_file(&journal_path).map_err(at(&journal_path)))
        .and_then(|()| disk.sync_dir(state_dir).map_err(at(state_dir)));
    if let Err(e) = finished {
        staging.keep();
        return Err(e);
    }
    drop(staging);
    Ok(aside)
}

/// Check the database a restore opened into `staging` against `manifest`,
/// which named its last migration, and record there that the identity
/// it restores is saved: the backup it came from is a copy of the key,
/// and that backup's own copy of the database predates its record of
/// being made. `auto` sealing and the backup banner go by that record.
fn staged_database(staging: &Path, manifest: &Manifest) -> Result<(), RestoreError> {
    let db = staging.join(crate::store::DB_FILE);
    let damaged = |why: String| RestoreError::Backup(BackupError::Damaged(why));
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| (None, e.to_string()))?;
        runtime.block_on(async {
            use sqlx::Connection as _;
            let failed = |e: sqlx::Error| (None, e.to_string());
            let mut conn = crate::store::connect_existing(staging)
                .await
                .map_err(failed)?;
            let migration: Option<i64> =
                sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(failed)?;
            if migration.unwrap_or(0) != manifest.migration {
                return Err((
                    Some(migration.unwrap_or(0)),
                    "its migration is not the manifest's".to_owned(),
                ));
            }
            // Checked against the key it restores before this runs.
            let key: spoolframe_protocol::EndpointKey = manifest
                .endpoint_id
                .parse()
                .map_err(|_| (None, "its endpoint id is not a key".to_owned()))?;
            crate::store::key_saved::mark_key_saved_if_table(
                &mut conn,
                &key,
                crate::store::key_saved::SavedBy::Backup,
                crate::store::now(),
            )
            .await
            .map_err(failed)?;
            conn.close().await.map_err(failed)
        })
    };
    // A runtime of its own, on a thread of its own: a restore is called
    // from inside one, or from none.
    std::thread::scope(|s| s.spawn(run).join())
        .expect("checking the database does not panic")
        .map_err(|(migration, why)| match migration {
            Some(found) => damaged(format!(
                "its database is at migration {found}, and its manifest says {}",
                manifest.migration
            )),
            None => damaged(format!(
                "its database ({}) does not open: {why}",
                db.display()
            )),
        })
}

/// Whether `state_dir` holds anything but its lock: run once a cut-off
/// restore's staging directory is gone.
fn occupied(state_dir: &Path) -> Result<bool, RestoreError> {
    Ok(!entries(state_dir, &[LOCK_FILE])
        .map_err(at(state_dir))?
        .is_empty())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_lock_fails_until_the_first_is_dropped() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-state-lock").await;
        let dir = tmp.as_ref();
        let lock = lock_state(dir).unwrap();
        assert!(matches!(lock_state(dir), Err(LockError::Running(_))));
        drop(lock);
        assert!(lock_state(dir).is_ok());
    }

    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != LOCK_FILE)
            .map(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                (name, fs::read(&p).unwrap_or_default())
            })
            .collect();
        found.sort();
        found
    }

    /// A restore killed half way through its moves: the old state partly
    /// aside, some of the backup's files moved up. Whoever takes the lock
    /// next (the server's start, a restore, `secrets seal`) puts the old
    /// state back and removes the rest, before anything reads it.
    #[tokio::test]
    async fn a_restore_cut_off_part_way_is_put_back_by_the_next_lock() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-journal").await;
        let dir = tmp.as_ref();
        for (name, bytes) in [("endpoint.key", "old key"), ("spoolframe.db", "old db")] {
            fs::write(dir.join(name), bytes).unwrap();
        }
        let before = tree(dir);
        let staging = dir.join(format!("{STAGING_PREFIX}0123456789abcdef"));
        let aside = dir.join(format!("{ASIDE_PREFIX}0123456789abcdef"));
        fs::create_dir(&staging).unwrap();
        fs::create_dir(&aside).unwrap();
        fs::write(staging.join(STAGING_MARK), b"").unwrap();
        for (name, bytes) in [("endpoint.key", "new key"), ("spoolframe.db", "new db")] {
            fs::write(staging.join(name), bytes).unwrap();
        }
        let journal = Journal {
            staging: staging.file_name().unwrap().to_string_lossy().into_owned(),
            aside: Some(aside.file_name().unwrap().to_string_lossy().into_owned()),
            up: vec!["endpoint.key".into(), "spoolframe.db".into()],
        };
        fs::write(
            dir.join(JOURNAL_FILE),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        // Every old name aside, and one of the backup's moved up.
        for name in ["endpoint.key", "spoolframe.db"] {
            fs::rename(dir.join(name), aside.join(name)).unwrap();
        }
        fs::rename(staging.join("endpoint.key"), dir.join("endpoint.key")).unwrap();

        drop(lock_state(dir).unwrap());
        assert_eq!(tree(dir), before);
    }

    /// A step of [`install`]'s, for [`Failing`] to fail.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        Sync,
        RemoveDir,
        RemoveFile,
    }

    /// A disk that fails the first rename to `move_to`, and from then on each of
    /// the steps in `then`; or, with `sync_once_in_place`, every sync
    /// once that file holds the backup's key.
    struct Failing {
        move_to: Option<PathBuf>,
        then: &'static [Step],
        sync_once_in_place: Option<PathBuf>,
        failed: std::cell::Cell<bool>,
    }

    impl Failing {
        fn fails(&self, step: Step) -> io::Result<()> {
            if self.failed.get() && self.then.contains(&step) {
                return Err(io::Error::other("injected"));
            }
            Ok(())
        }
    }

    impl Disk for Failing {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            // Once: the undo moves the old file back to the same name.
            if !self.failed.get() && self.move_to.as_deref() == Some(to) {
                self.failed.set(true);
                return Err(io::Error::other("injected"));
            }
            RealDisk.rename(from, to)
        }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            if let Some(key) = &self.sync_once_in_place
                && fs::read(key).is_ok_and(|bytes| bytes == b"new key")
            {
                return Err(io::Error::other("injected"));
            }
            self.fails(Step::Sync)?;
            RealDisk.sync_dir(dir)
        }
        fn remove_dir(&self, dir: &Path) -> io::Result<()> {
            self.fails(Step::RemoveDir)?;
            RealDisk.remove_dir(dir)
        }
        fn remove_file(&self, file: &Path) -> io::Result<()> {
            self.fails(Step::RemoveFile)?;
            RealDisk.remove_file(file)
        }
    }

    /// A state directory with the old state in it, and a staging
    /// directory in it with the backup's: the old state as [`tree`] reads it.
    fn staged(dir: &Path) -> (WorkDir, Vec<(String, Vec<u8>)>) {
        for (name, bytes) in [("endpoint.key", "old key"), ("spoolframe.db", "old db")] {
            fs::write(dir.join(name), bytes).unwrap();
        }
        let before = tree(dir);
        let staging = WorkDir::new_in(dir, STAGING_PREFIX).unwrap();
        fs::write(staging.path().join(STAGING_MARK), b"").unwrap();
        for (name, bytes) in [("endpoint.key", "new key"), ("spoolframe.db", "new db")] {
            fs::write(staging.path().join(name), bytes).unwrap();
        }
        (staging, before)
    }

    /// A restore whose moves are done but which fails before its journal
    /// is gone (here a directory's sync, failing once the backup's key is
    /// in place) leaves staging beside the journal: the next lock undoes
    /// the restore, and the old state is as it was.
    #[tokio::test]
    async fn a_restore_failing_after_its_moves_is_undone_by_the_next_lock() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-late-failure").await;
        let dir = tmp.as_ref();
        let (staging, before) = staged(dir);
        let key = dir.join("endpoint.key");
        let disk = Failing {
            move_to: None,
            then: &[],
            sync_once_in_place: Some(key.clone()),
            failed: Default::default(),
        };
        let result = install(staging, dir, true, &disk);
        assert!(
            matches!(&result, Err(RestoreError::Io { source, .. }) if source.to_string() == "injected"),
            "{result:?}"
        );
        assert_eq!(
            fs::read(&key).unwrap(),
            b"new key",
            "failed after the moves"
        );

        drop(lock_state(dir).unwrap());
        assert_eq!(tree(dir), before);
    }

    /// A restore whose move fails, every move then undone, but whose
    /// cleanup fails after (a sync, the aside directory's removal, the
    /// journal's, or both): it says the rest is cleared at the next lock,
    /// and the next lock leaves the old state as it is and clears the rest.
    #[tokio::test]
    async fn a_restore_undone_but_not_cleaned_up_keeps_the_old_state() {
        for then in [
            &[Step::Sync][..],
            &[Step::RemoveDir],
            &[Step::RemoveFile],
            &[Step::RemoveDir, Step::RemoveFile],
        ] {
            let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-undone-left").await;
            let dir = tmp.as_ref();
            let (staging, before) = staged(dir);
            let disk = Failing {
                // The second of the backup's files: the first is up.
                move_to: Some(dir.join("spoolframe.db")),
                then,
                sync_once_in_place: None,
                failed: Default::default(),
            };
            let result = install(staging, dir, true, &disk);
            assert!(
                matches!(
                    &result,
                    Err(RestoreError::Failed {
                        undo: Undo::AtNextLock,
                        ..
                    })
                ),
                "{then:?}: {result:?}"
            );
            assert_eq!(fs::read(dir.join("endpoint.key")).unwrap(), b"old key");

            drop(lock_state(dir).unwrap());
            assert_eq!(tree(dir), before, "{then:?}");
        }
    }

    /// A journal whose restore undid its moves and said so in staging:
    /// the next lock moves none of the state directory's files into
    /// staging, even where staging no longer holds the backup's.
    #[tokio::test]
    async fn a_journal_of_an_undone_restore_moves_nothing() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-undone-journal").await;
        let dir = tmp.as_ref();
        for (name, bytes) in [("endpoint.key", "old key"), ("spoolframe.db", "old db")] {
            fs::write(dir.join(name), bytes).unwrap();
        }
        let before = tree(dir);
        let staging = dir.join(format!("{STAGING_PREFIX}0123456789abcdef"));
        let aside = dir.join(format!("{ASIDE_PREFIX}0123456789abcdef"));
        fs::create_dir(&staging).unwrap();
        fs::create_dir(&aside).unwrap();
        fs::write(staging.join(STAGING_MARK), b"").unwrap();
        fs::write(staging.join(UNDONE_MARK), b"").unwrap();
        let journal = Journal {
            staging: staging.file_name().unwrap().to_string_lossy().into_owned(),
            aside: Some(aside.file_name().unwrap().to_string_lossy().into_owned()),
            up: vec!["endpoint.key".into(), "spoolframe.db".into()],
        };
        fs::write(
            dir.join(JOURNAL_FILE),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        drop(lock_state(dir).unwrap());
        assert_eq!(tree(dir), before);
    }

    /// A recovery cut off itself while it removed staging, the old state
    /// back in place and the aside directory gone: the next one leaves
    /// the old state as it is, and moves none of it into staging.
    #[tokio::test]
    async fn a_recovery_cut_off_while_it_removed_staging_keeps_the_old_state() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-recover-twice").await;
        let dir = tmp.as_ref();
        for (name, bytes) in [("endpoint.key", "old key"), ("spoolframe.db", "old db")] {
            fs::write(dir.join(name), bytes).unwrap();
        }
        let staging = dir.join(format!("{STAGING_PREFIX}0123456789abcdef"));
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join(STAGING_MARK), b"").unwrap();
        // Half removed: the backup's key gone already, its database not.
        fs::write(staging.join("spoolframe.db"), b"new db").unwrap();
        let journal = Journal {
            staging: staging.file_name().unwrap().to_string_lossy().into_owned(),
            aside: Some(format!("{ASIDE_PREFIX}0123456789abcdef")),
            up: vec!["endpoint.key".into(), "spoolframe.db".into()],
        };
        fs::write(
            dir.join(JOURNAL_FILE),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        drop(lock_state(dir).unwrap());
        assert_eq!(
            tree(dir),
            [
                ("endpoint.key".to_owned(), b"old key".to_vec()),
                ("spoolframe.db".to_owned(), b"old db".to_vec()),
            ]
        );
    }

    /// A recovery cut off once staging was gone, before its journal
    /// went: the state directory is whole, and the next lock is taken.
    #[tokio::test]
    async fn a_recovery_cut_off_after_staging_went_finishes() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-recover-late").await;
        let dir = tmp.as_ref();
        fs::write(dir.join("endpoint.key"), b"old key").unwrap();
        let journal = Journal {
            staging: format!("{STAGING_PREFIX}0123456789abcdef"),
            aside: Some(format!("{ASIDE_PREFIX}0123456789abcdef")),
            up: vec!["endpoint.key".into()],
        };
        fs::write(
            dir.join(JOURNAL_FILE),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        drop(lock_state(dir).unwrap());
        assert_eq!(
            tree(dir),
            [("endpoint.key".to_owned(), b"old key".to_vec())]
        );
    }

    /// Something of the operator's named like a staging directory is
    /// never removed: only a restore's own, marked one is.
    #[tokio::test]
    async fn only_a_restore_s_own_staging_directory_is_removed() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-restore-stale").await;
        let dir = tmp.as_ref();
        let notes = dir.join(".restoring-notes");
        fs::create_dir(&notes).unwrap();
        fs::write(notes.join("todo"), b"mine").unwrap();
        let unmarked = dir.join(format!("{STAGING_PREFIX}fedcba9876543210"));
        fs::create_dir(&unmarked).unwrap();
        fs::write(unmarked.join("x"), b"mine too").unwrap();
        let ours = dir.join(format!("{STAGING_PREFIX}0123456789abcdef"));
        fs::create_dir(&ours).unwrap();
        fs::write(ours.join(STAGING_MARK), b"").unwrap();
        fs::write(ours.join(crate::store::DB_FILE), b"hashes").unwrap();
        remove_stale_staging(dir).unwrap();
        assert!(notes.join("todo").exists());
        assert!(unmarked.join("x").exists());
        assert!(!ours.exists());
    }

    #[test]
    fn this_server_knows_its_own_last_migration() {
        assert!(known_migration() >= 70);
    }
}
