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

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use super::archive::{self, BackupError, Manifest, WorkDir};

/// The file a running server holds locked in its state directory.
pub const LOCK_FILE: &str = ".lock";

/// What a restore's staging directory is called, before its random part.
pub const STAGING_PREFIX: &str = ".restoring-";

/// What the directory a restore moves the old state into is called,
/// before its random part.
pub const ASIDE_PREFIX: &str = ".before-restore-";

/// The file in a restore's staging directory that says it is one: only a
/// `.restoring-*` directory with it (or empty, cut off before it was
/// written) is a restore's to remove.
const STAGING_MARK: &str = ".staging";

/// What a restore writes, synced, before its first move, and removes once
/// its last is on disk: whoever takes the lock next finds a restore cut
/// off part way by it, and puts the old state back ([`recover`]).
pub const JOURNAL_FILE: &str = ".restore-journal";

/// What [`JOURNAL_FILE`] holds: the staging directory, the directory the
/// old state goes into (with `--replace`), and the names moved up from
/// staging into the state directory.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Journal {
    staging: String,
    aside: Option<String>,
    up: Vec<String>,
}

/// The lock a running server holds on its state directory, for its life:
/// a restore, or a second server, cannot take it.
#[derive(Debug)]
pub struct StateLock(#[allow(dead_code)] File);

/// Why a state directory's lock was not taken.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("a server is running on {0}; stop it first: one state directory has one server")]
    Running(PathBuf),
    #[error("cannot lock {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "a restore into {state_dir} was cut off part way, and what it moved cannot be put back \
         ({path}: {source}); nothing else was changed. {journal} lists what it moved: put the \
         old state back by hand from the .before-restore-* directory, then remove {journal}"
    )]
    CutOffRestore {
        state_dir: PathBuf,
        journal: PathBuf,
        path: PathBuf,
        source: io::Error,
    },
}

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
    /// A move failed part way: `undone` says whether everything was put
    /// back, and `aside` is where the old state is if it was not.
    #[error("{path}: {source}; {}", undo_said(.aside.as_deref(), *.undone))]
    Failed {
        path: PathBuf,
        source: io::Error,
        aside: Option<PathBuf>,
        undone: bool,
    },
}

fn undo_said(aside: Option<&Path>, undone: bool) -> String {
    match (undone, aside) {
        (true, _) => "the restore was undone, and the state directory is as it was".into(),
        (false, Some(aside)) => format!(
            "the restore could not be undone in full: what the state directory held is \
             in {}, and some of the backup's files are in the state directory",
            aside.display()
        ),
        (false, None) => "the restore could not be undone in full: some of the backup's \
             files are in the state directory"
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

/// Lock `state_dir`, which exists, for a server about to run there, or a
/// restore; [`LockError::Running`] if another one holds it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn lock_state(state_dir: &Path) -> Result<StateLock, LockError> {
    let path = state_dir.join(LOCK_FILE);
    let failed = |source| LockError::Io {
        path: path.clone(),
        source,
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(failed)?;
    let lock = match file.try_lock() {
        Ok(()) => StateLock(file),
        Err(fs::TryLockError::WouldBlock) => {
            return Err(LockError::Running(state_dir.to_owned()));
        }
        Err(fs::TryLockError::Error(e)) => return Err(failed(e)),
    };
    // Before anyone reads the directory: a restore cut off part way left
    // some of the old state and some of the backup's.
    recover(state_dir).map_err(|(path, source)| LockError::CutOffRestore {
        state_dir: state_dir.to_owned(),
        journal: state_dir.join(JOURNAL_FILE),
        path,
        source,
    })?;
    Ok(lock)
}

/// A plain name, one component: what a journal may name.
fn plain_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// Put back what a restore cut off part way (a kill, a power loss) left,
/// as its [`JOURNAL_FILE`] lists it, under the lock: the backup's files
/// moved up go back to staging, the old state comes back from aside, and
/// staging goes. Nothing to do without a journal.
///
/// Run again after it was itself cut off, it does no harm: the aside
/// directory goes only once everything in it is back, so one that is gone
/// says the old state is in place, and nothing more is moved up out of
/// the state directory, which holds the old state then, not the backup's.
/// The journal goes before staging does: a staging directory left by a
/// cut here is a marked one, which the next restore removes
/// ([`remove_stale_staging`]).
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn recover(state_dir: &Path) -> Result<(), (PathBuf, io::Error)> {
    let journal_path = state_dir.join(JOURNAL_FILE);
    let failed = |path: &Path| {
        let path = path.to_owned();
        move |e| (path, e)
    };
    let text = match crate::files::read_private(&journal_path, None) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(()),
        Err(e) => return Err((journal_path, e)),
    };
    let journal: Journal =
        serde_json::from_slice(&text).map_err(|e| (journal_path.clone(), io::Error::other(e)))?;
    let names_ok = journal.staging.starts_with(STAGING_PREFIX)
        && plain_component(&journal.staging)
        && journal
            .aside
            .as_deref()
            .is_none_or(|a| a.starts_with(ASIDE_PREFIX) && plain_component(a))
        && journal.up.iter().all(|n| plain_component(n));
    if !names_ok {
        return Err((
            journal_path,
            io::Error::other("it names something a restore never moves"),
        ));
    }
    tracing::warn!(
        state_dir = %state_dir.display(),
        "a restore was cut off part way: putting the state directory back as it was"
    );
    let staging = state_dir.join(&journal.staging);
    let aside = journal.aside.as_ref().map(|aside| state_dir.join(aside));
    // Gone, with a journal naming it: a recovery before this one put
    // everything in it back, so what the state directory holds is the old
    // state, and none of it is to be moved into staging.
    let aside_gone = match &aside {
        Some(aside) => match fs::symlink_metadata(aside) {
            Ok(_) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err((aside.clone(), e)),
        },
        None => false,
    };
    // The backup's files out first: every old name was aside before the
    // first of them moved up.
    if !aside_gone {
        for name in &journal.up {
            let (here, back) = (state_dir.join(name), staging.join(name));
            if fs::symlink_metadata(&back).is_err() && fs::symlink_metadata(&here).is_ok() {
                fs::rename(&here, &back).map_err(failed(&here))?;
            }
        }
    }
    if let Some(aside) = aside.filter(|_| !aside_gone) {
        for entry in fs::read_dir(&aside).map_err(failed(&aside))? {
            let name = entry.map_err(failed(&aside))?.file_name();
            let here = state_dir.join(&name);
            if fs::symlink_metadata(&here).is_ok() {
                return Err((here, io::ErrorKind::AlreadyExists.into()));
            }
            fs::rename(aside.join(&name), &here).map_err(failed(&here))?;
        }
        // Every name back on disk before the aside directory goes: its
        // going is what says so to a recovery after this one.
        crate::files::sync_dir(state_dir).map_err(failed(state_dir))?;
        fs::remove_dir(&aside).map_err(failed(&aside))?;
    }
    crate::files::sync_dir(state_dir).map_err(failed(state_dir))?;
    fs::remove_file(&journal_path).map_err(failed(&journal_path))?;
    crate::files::sync_dir(state_dir).map_err(failed(state_dir))?;
    // The state directory is whole: what is left in staging is the
    // backup's, marked, and the next restore removes it if this cannot.
    if let Err(e) = fs::remove_dir_all(&staging)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %staging.display(),
            error = %e,
            "cannot remove a cut-off restore's staging directory; the next restore removes it"
        );
    }
    Ok(())
}

/// The last migration this server knows.
pub fn known_migration() -> i64 {
    sqlx::migrate!("./migrations")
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
    let name = |path: &Path| {
        path.file_name()
            .expect("a name of its own")
            .to_string_lossy()
            .into_owned()
    };
    let staging_name = name(staging.path());
    let aside = if occupied {
        let aside = state_dir.join(format!("{ASIDE_PREFIX}{}", crate::files::random_hex(8)));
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
    crate::identity::write_new(
        &journal_path,
        &serde_json::to_vec(&journal).expect("a journal serializes"),
    )
    .and_then(|()| crate::files::sync_dir(state_dir))
    .map_err(at(&journal_path))?;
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
                fs::rename(&from, &to).map_err(|e| (from.clone(), e))?;
                moved.push((from, to));
            }
        }
        for entry in &up {
            let (from, to) = (staging.path().join(entry), state_dir.join(entry));
            fs::rename(&from, &to).map_err(|e| (to.clone(), e))?;
            moved.push((from, to));
        }
        Ok(())
    };
    if let Err((path, source)) = moves() {
        // Back the way they came, the restored files out first.
        let undone = moved
            .iter()
            .rev()
            .all(|(from, to)| fs::rename(to, from).is_ok());
        let _ = crate::files::sync_dir(state_dir);
        if undone {
            if let Some(aside) = &aside {
                let _ = fs::remove_dir(aside);
            }
            let _ = fs::remove_file(&journal_path);
            let _ = crate::files::sync_dir(state_dir);
        } else {
            // Left with its journal for the next to take the lock: what
            // it moves back goes into staging, which stays for it.
            staging.keep();
        }
        return Err(RestoreError::Failed {
            path,
            source,
            aside,
            undone,
        });
    }
    crate::files::sync_dir(state_dir).map_err(at(state_dir))?;
    if let Some(aside) = &aside {
        crate::files::sync_dir(aside).map_err(at(aside))?;
    }
    // Every move on disk: the restore is done, and nothing to put back.
    fs::remove_file(&journal_path).map_err(at(&journal_path))?;
    crate::files::sync_dir(state_dir).map_err(at(state_dir))?;
    drop(staging);
    Ok(Restored {
        manifest,
        moved_aside: aside,
    })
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
            crate::store::key_saved::mark_key_saved_if_table(
                &mut conn,
                &manifest.endpoint_id,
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
