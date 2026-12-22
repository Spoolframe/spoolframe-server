//! The lock a running server holds on its state directory, and the
//! recovery of a restore cut off part way, which whoever takes the lock
//! next runs first. A restore (`spoolframe_server::backup::restore`) writes the
//! journal this reads; the server, the CLI and sealing take the lock.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// The target of the lines `backup::restore` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const RESTORE_TARGET: &str = "spoolframe_server::backup::restore";

/// The file a running server holds locked in its state directory.
pub const LOCK_FILE: &str = ".lock";

/// What a restore's staging directory is called, before its random part.
pub const STAGING_PREFIX: &str = ".restoring-";

/// What the directory a restore moves the old state into is called,
/// before its random part.
pub const ASIDE_PREFIX: &str = ".before-restore-";

/// What a restore writes, synced, before its first move, and removes once
/// its last is on disk: whoever takes the lock next finds a restore cut
/// off part way by it, and puts the old state back ([`recover`]).
pub const JOURNAL_FILE: &str = ".restore-journal";

/// The file a restore puts in its staging directory once every move it
/// made is undone, before it cleans up: a [`recover`] that finds it moves
/// nothing, as what the state directory holds is its own again.
pub const UNDONE_MARK: &str = ".undone";

/// What [`JOURNAL_FILE`] holds: the staging directory, the directory the
/// old state goes into (with `--replace`), and the names moved up from
/// staging into the state directory.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Journal {
    pub staging: String,
    pub aside: Option<String>,
    pub up: Vec<String>,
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
/// (`remove_stale_staging` in `spoolframe_server::backup::restore`).
///
/// A journal whose restore undid its own moves, and said so in staging
/// ([`UNDONE_MARK`]) but could not clean up, moves nothing either: what
/// is left is cleared, as here.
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
        target: RESTORE_TARGET,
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
    // Every move undone by the restore itself: nothing goes into staging,
    // whatever is left in it.
    let undone = fs::symlink_metadata(staging.join(UNDONE_MARK)).is_ok();
    // The backup's files out first: every old name was aside before the
    // first of them moved up.
    if !aside_gone && !undone {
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
            target: RESTORE_TARGET,
            path = %staging.display(),
            error = %e,
            "cannot remove a cut-off restore's staging directory; the next restore removes it"
        );
    }
    Ok(())
}
