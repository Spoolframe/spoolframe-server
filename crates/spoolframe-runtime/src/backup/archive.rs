//! A backup file (RFC-012): a zip of two entries, neither with zip's own
//! encryption. `README.txt`, in the clear, says what the file is and how
//! to restore it, and nothing about the server. `backup.sealed`
//! ([`super::sealed`]) holds an inner zip of the files and a manifest.
//!
//! What goes in is what cannot be made again (owner, 2026-12-08): the
//! database, the identity key and server id, the own relay's key (apps
//! that use the relay know it by that key), the secrets, the run-time
//! settings, and playlist covers people uploaded. Not the config file,
//! relay certificates, caches, previews, optimized copies, subtitles or
//! artwork, which the server makes again or which live outside the state
//! directory.
//!
//! Secrets go in unwrapped, protected by the backup's password alone. On
//! disk they are wrapped under the master key (RFC-013,
//! [`crate::sealing`]), sealed to the machine, which would open nothing
//! anywhere else: the master key, its sealed credential and the wrapped
//! files are never in a backup, and a restore wraps the secrets again
//! under a new master key for the machine it lands on.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use spoolframe_admin_api::backup::MIN_PASSWORD_CHARS;
use sqlx::Connection as _;
use zeroize::Zeroizing;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::sealed::{self, KdfParams, SealError, SealKey, SealWriter};
use crate::config::layers::RUNTIME_FILE;
use crate::identity::{KEY_FILE, RELAY_KEY_FILE, SERVER_ID_FILE};
use crate::store::DB_FILE;

/// The outer zip's entries.
pub const README: &str = "README.txt";
pub const SEALED: &str = "backup.sealed";

/// The inner zip's manifest entry.
const MANIFEST: &str = "manifest.json";

/// The manifest's format.
const MANIFEST_FORMAT: u32 = 1;

/// The files of the state directory a backup holds, besides the database:
/// each one optional but the key.
const STATE_FILES: [&str; 4] = [KEY_FILE, SERVER_ID_FILE, RELAY_KEY_FILE, RUNTIME_FILE];

/// The directories of the state directory whose files a backup holds, one
/// level each: the secrets (P3-10) and uploaded playlist covers (PX-53).
pub const STATE_DIRS: [&str; 2] = ["secrets", "images/playlists"];

const README_TEXT: &str = "\
This is a Spoolframe server backup.

It holds everything needed to rebuild the server: its identity, its
accounts, watch state and playlists, its settings and its secrets.
Everything but this note is in backup.sealed, encrypted with the password
chosen when the backup was made. No zip tool can open backup.sealed: only
spoolframe-server can.

To restore it, stop the server and run, as the user the server runs as
or as root:

    spoolframe-server restore <this file>

It asks for the password. To take single files out without restoring:

    spoolframe-server backup open <this file> <directory>

Anyone who has this file and its password can pose as the server and
reach its Plex. Keep the two apart.
";

/// Why a backup was not made or not opened.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Sealed(#[from] SealError),
    #[error("this is not a Spoolframe backup, or it is damaged ({0})")]
    NotABackup(String),
    #[error("the backup is damaged: {0}")]
    Damaged(String),
    #[error("the server has no identity key in {0}: there is nothing to back up yet")]
    NoKey(PathBuf),
    #[error(
        "the identity key in {path} is {found}, not {expected}, the server's: it changed while \
         the server ran; restart the server, then back up"
    )]
    KeyChanged {
        path: PathBuf,
        expected: String,
        found: String,
    },
    #[error(
        "the playlist covers kept changing while the backup was made: try again when no one is \
         changing them"
    )]
    Changing,
    #[error("cannot copy the database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("{0} exists already")]
    Exists(PathBuf),
    #[error("a backup is being made already; try again when it is done")]
    Busy,
    #[error(transparent)]
    Identity(#[from] crate::identity::IdentityError),
    #[error(transparent)]
    Sealing(#[from] crate::sealing::SealingError),
    /// A name no one can guess, or the download's token, could not be
    /// made.
    #[error(transparent)]
    NoRandomness(#[from] crate::files::NoRandomness),
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> BackupError + '_ {
    move |source| BackupError::Io {
        path: path.to_owned(),
        source,
    }
}

/// What a backup's manifest says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    /// The server version that made it.
    pub server_version: String,
    /// The database's last migration.
    pub migration: i64,
    /// The server's key, its public half.
    pub endpoint_id: String,
    pub server_id: Option<String>,
    /// Unix seconds.
    pub made_at: i64,
    pub files: Vec<ManifestFile>,
}

/// One file of a backup: its path in the state directory, size and
/// BLAKE3 hash (hex).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub blake3: String,
}

/// A backup made.
#[derive(Debug, Clone)]
pub struct Made {
    pub size: u64,
    pub endpoint_id: String,
}

/// A directory of the backup's own work, private, removed with whatever
/// is in it when dropped: a copy of the database holds password hashes.
/// With [`WorkDir::new_locked_in`], its [`WORK_LOCK`] is held until then.
pub(crate) struct WorkDir(PathBuf, Option<File>);

/// `dir` made with mode 0700, not its parents, and never through
/// anything there already: an error if the name is taken, by a link
/// above all. Its mode is never changed after: a path someone else can
/// swap is not one to chmod.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub(crate) fn new_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)
}

impl WorkDir {
    /// A new directory `<prefix><random>` in `parent`, a name no one can
    /// guess, made as [`new_private_dir`] makes one.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub(crate) fn new_in(parent: &Path, prefix: &str) -> Result<Self, BackupError> {
        let path = parent.join(format!("{prefix}{}", crate::files::random_hex(8)?));
        new_private_dir(&path).map_err(at(&path))?;
        Ok(Self(path, None))
    }

    /// [`Self::new_in`], its [`WORK_LOCK`] made and held: work a server
    /// starting meanwhile leaves alone.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub(crate) fn new_locked_in(parent: &Path, prefix: &str) -> Result<Self, BackupError> {
        let mut work = Self::new_in(parent, prefix)?;
        let lock = work.0.join(WORK_LOCK);
        let file = crate::files::create_private(&lock).map_err(at(&lock))?;
        file.try_lock().map_err(|e| at(&lock)(e.into()))?;
        work.1 = Some(file);
        Ok(work)
    }

    /// Whether the work directory `dir` is held by whoever made it: a
    /// running backup's, which nobody else removes.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub(crate) fn held(dir: &Path) -> bool {
        let Ok(file) = File::open(dir.join(WORK_LOCK)) else {
            return false;
        };
        matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Left where it is, not removed: what is in it is still needed.
    pub(crate) fn keep(self) {
        let mut this = std::mem::ManuallyDrop::new(self);
        drop(std::mem::take(&mut this.0));
        drop(this.1.take());
    }
}

impl Drop for WorkDir {
    // A copy of the database is no quick removal: async code that holds
    // one drops it on the blocking pool ([`drop_off_the_workers`]).
    #[expect(
        clippy::disallowed_methods,
        reason = "dropped on the blocking pool: OffTheWorkers, drop_off_the_workers, or restore's staging"
    )]
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `value`, whose `Drop` removes files ([`WorkDir`], [`Partial`]),
/// dropped on the blocking pool and waited for.
pub async fn drop_off_the_workers<T: Send + 'static>(value: T) {
    crate::files::run_blocking(move || drop(value)).await;
}

/// A value whose `Drop` removes files ([`WorkDir`], [`Partial`]), held by
/// async code: dropped with it, as a future cut off mid-await is, it goes
/// to the blocking pool to be dropped there, not on the async worker.
/// A [`WorkDir`]'s lock goes with it, held until its directory is gone.
/// Taken back with [`Self::into_inner`] for every path that ends well or
/// drops it itself ([`drop_off_the_workers`]).
struct OffTheWorkers<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> OffTheWorkers<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }

    fn get(&self) -> &T {
        self.0.as_ref().expect("held until taken")
    }

    fn into_inner(mut self) -> T {
        self.0.take().expect("held until taken")
    }
}

impl<T: Send + 'static> Drop for OffTheWorkers<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || drop(value));
            }
            // No runtime to hand it to (its end): dropped here.
            Err(_) => drop(value),
        }
    }
}

/// What a backup reads the server's secrets with: the master key from
/// `keys`, and the identity key's public half, when it is known already
/// (else read from the key file).
#[derive(Debug, Clone)]
pub struct Secrets {
    pub keys: crate::sealing::Keyring,
    pub endpoint_id: Option<String>,
}

/// Make a backup of the server whose state is in `state_dir` at `out`,
/// sealed under `password` with `params`. `out` is written under another
/// name ([`Partial`]) and linked into place once whole, mode 0600, and
/// never over a file that is there.
pub async fn create(
    state_dir: &Path,
    secrets: Secrets,
    out: &Path,
    password: Zeroizing<String>,
    params: KdfParams,
) -> Result<Made, BackupError> {
    let (partial, file) = {
        let out = out.to_owned();
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = Partial::new(&out);
            made
        })
        .await?
    };
    // Cut off while the backup is made, its removal is the blocking pool's.
    let partial = OffTheWorkers::new(partial);
    let made = match create_into(state_dir, secrets, file, out, password, params).await {
        Ok(made) => made,
        Err(e) => {
            drop_off_the_workers(partial.into_inner()).await;
            return Err(e);
        }
    };
    let partial = partial.into_inner();
    crate::files::run_blocking(move || {
        #[expect(
            clippy::disallowed_methods,
            reason = "inside spawn_blocking (run_blocking)"
        )]
        let finished = partial.finish();
        finished
    })
    .await?;
    Ok(made)
}

/// A backup file being written: `.<name>.<random>.partial` beside where
/// it goes, removed when dropped.
#[derive(Debug)]
pub struct Partial {
    path: PathBuf,
    out: PathBuf,
}

impl Partial {
    /// The partial file for `out`, made (mode 0600, never over anything)
    /// and open to write. An error if `out` exists.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn new(out: &Path) -> Result<(Self, File), BackupError> {
        if out.exists() {
            return Err(BackupError::Exists(out.to_owned()));
        }
        let name = out
            .file_name()
            .map_or_else(|| "backup".to_owned(), |n| n.to_string_lossy().into_owned());
        let path = out.with_file_name(format!(".{name}.{}.partial", crate::files::random_hex(8)?));
        let file = crate::files::create_private_where_asked(&path).map_err(at(&path))?;
        Ok((
            Self {
                path,
                out: out.to_owned(),
            },
            file,
        ))
    }

    /// The whole file, in place, its name on disk; not over a file that
    /// appeared meanwhile.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn finish(self) -> Result<(), BackupError> {
        fs::hard_link(&self.path, &self.out).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => BackupError::Exists(self.out.clone()),
            _ => at(&self.out)(e),
        })?;
        let parent = self
            .out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        crate::files::sync_dir(parent).map_err(at(parent))
    }
}

impl Drop for Partial {
    // Async code that holds one drops it on the blocking pool when a
    // backup fails ([`drop_off_the_workers`]).
    #[expect(
        clippy::disallowed_methods,
        reason = "dropped on the blocking pool: OffTheWorkers or drop_off_the_workers (create, serve.rs's backup)"
    )]
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Make a backup of the server whose state is in `state_dir` into
/// `file`, open to write and empty, sealed under `password` with
/// `params`; errors writing it name `path`, where it goes. The database is copied with `VACUUM INTO` through a
/// connection of its own, so the server may keep running. Its work is
/// done in a private directory under the caches, removed afterwards
/// whatever happens.
pub async fn create_into(
    state_dir: &Path,
    secrets: Secrets,
    file: File,
    path: &Path,
    password: Zeroizing<String>,
    params: KdfParams,
) -> Result<Made, BackupError> {
    let Secrets { keys, endpoint_id } = secrets;
    let endpoint_id = match endpoint_id {
        Some(id) => id,
        // A key that cannot be opened says why: a sealed master key this
        // process was not given is not "no key".
        None => {
            let (state_dir, keys) = (state_dir.to_owned(), keys.clone());
            crate::files::run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let key = crate::identity::load_existing(&state_dir, &keys);
                key?.ok_or_else(|| BackupError::NoKey(state_dir.clone()))
            })
            .await?
            .public()
            .to_string()
        }
    };
    // The key first: it takes a second or so and 256 MiB, and nothing of
    // the server's is out in the clear yet while it does.
    let seal_key = crate::files::run_blocking(move || {
        let key = SealKey::derive(password.as_bytes(), params);
        drop(password);
        key
    })
    .await?;
    let cache = state_dir.join("cache");
    let backups = cache.join(BACKUPS_DIR);
    let work = crate::files::run_blocking(move || {
        for dir in [&cache, &backups] {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = new_private_dir(dir);
            match made {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(at(dir)(e)),
                _ => {}
            }
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "inside spawn_blocking (run_blocking)"
        )]
        let work = WorkDir::new_locked_in(&backups, WORK_PREFIX);
        work
    })
    .await?;
    // Cut off while the database is copied or the files listed, the
    // directory (a copy of the password hashes) is removed on the
    // blocking pool, its lock held until it is gone.
    let work = OffTheWorkers::new(work);
    let db = work.get().path().join(DB_FILE);
    // The database and the files it names are read at two moments: a
    // cover the copy names may be gone from the directory by the time it
    // is listed (a playlist's cover replaced meanwhile). Each cover the
    // copy names must be in the list, or the copy is made again.
    let mut tries = 0;
    let listed = async {
        loop {
            match tokio::fs::remove_file(&db).await {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(at(&db)(e)),
                _ => {}
            }
            let migration = snapshot_database(state_dir, &db).await?;
            let covers = covers_named(work.get().path()).await?;
            let files = {
                let (state_dir, db) = (state_dir.to_owned(), db.clone());
                crate::files::run_blocking(move || files_of(&state_dir, &db)).await?
            };
            if covers.iter().all(|cover| files.contains_key(cover)) {
                break Ok((migration, files));
            }
            tries += 1;
            if tries == SNAPSHOT_TRIES {
                return Err(BackupError::Changing);
            }
        }
    }
    .await;
    let (migration, files) = match listed {
        Ok(listed) => listed,
        Err(e) => {
            drop_off_the_workers(work.into_inner()).await;
            return Err(e);
        }
    };
    let work = work.into_inner();
    let state_dir = state_dir.to_owned();
    let path = path.to_owned();
    let made_endpoint = endpoint_id.clone();
    crate::files::run_blocking(move || {
        #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
        let server_id = crate::identity::read_server_id_text(&state_dir);
        let manifest = Manifest {
            format: MANIFEST_FORMAT,
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            migration,
            endpoint_id: made_endpoint,
            server_id,
            made_at: crate::store::now(),
            files: Vec::new(),
        };
        // Once, for every secret.
        #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
        let master = keys.find(&state_dir)?;
        #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
        let open = |from: &Path, label: &str, bytes| match &master {
            Some(master) => master.open(from, label, bytes),
            // Nothing wrapped, or why it does not open.
            None => keys.open(&state_dir, from, label, bytes),
        };
        let size = write_archive(file, &path, &files, manifest, seal_key, open)?;
        drop(work);
        Ok(Made { size, endpoint_id })
    })
    .await
}

/// Where in the caches web backups wait and every backup does its work:
/// emptied at start ([`super::Backups::new`]), so a backup cut off by a
/// crash leaves the database in the clear there only until then.
pub const BACKUPS_DIR: &str = "backups";

/// What a backup's work directory in [`BACKUPS_DIR`] is called, before
/// its random part.
pub(crate) const WORK_PREFIX: &str = "work-";

/// The file in a backup's work directory its maker holds locked while it
/// works: a server that starts meanwhile removes only work no one holds
/// ([`super::Backups::new`]).
pub(crate) const WORK_LOCK: &str = ".lock";

/// How many times the database is copied before a backup gives up on
/// covers that keep changing.
const SNAPSHOT_TRIES: usize = 3;

/// The uploaded playlist covers the database copy in `dir` names, by
/// their paths in the state directory.
async fn covers_named(dir: &Path) -> Result<Vec<String>, BackupError> {
    let mut conn = crate::store::connect_existing(dir).await?;
    let art: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT art FROM playlists WHERE art IS NOT NULL")
            .fetch_all(&mut conn)
            .await?;
    conn.close().await?;
    Ok(art
        .iter()
        .filter_map(|art| art.parse().ok())
        .filter_map(|id| match crate::covers::local(&id) {
            Some(crate::covers::Local::Cover(hash)) => Some(format!("images/playlists/{hash}.jpg")),
            _ => None,
        })
        .collect())
}

/// Copy the database in `state_dir` to `dest` (made empty and 0600
/// first), consistent with what is committed, the WAL included; and say
/// its last migration.
pub(crate) async fn snapshot_database(state_dir: &Path, dest: &Path) -> Result<i64, BackupError> {
    let path = state_dir.join(DB_FILE);
    // As `Path::exists` said: a path that cannot be looked at is missing.
    if tokio::fs::metadata(&path).await.is_err() {
        return Err(BackupError::Io {
            path,
            source: io::Error::from(io::ErrorKind::NotFound),
        });
    }
    let mut conn = crate::store::connect_existing(state_dir).await?;
    {
        let dest = dest.to_owned();
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = crate::files::private_file(&dest);
            made.map_err(at(&dest))
        })
        .await?;
    }
    sqlx::query("VACUUM INTO ?1")
        .bind(dest.to_string_lossy().into_owned())
        .execute(&mut conn)
        .await?;
    let migration: Option<i64> =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&mut conn)
            .await?;
    conn.close().await?;
    Ok(migration.unwrap_or(0))
}

/// One file a backup holds: where it is read from, and, for a secret,
/// what it is wrapped as on disk ([`crate::sealing`]), so it goes in
/// unwrapped.
struct Source {
    path: PathBuf,
    wrapped_as: Option<&'static str>,
}

/// What goes in, by its path in the state directory: the database's
/// copy at `db`, and the rest from `state_dir`. Only regular files: a
/// link in the secrets could point anywhere. The identity key must be
/// there. What each secret is wrapped as follows from where it is, in
/// the one pass that lists it: a secret made meanwhile never goes in
/// still wrapped.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (create_into)"
)]
fn files_of(state_dir: &Path, db: &Path) -> Result<BTreeMap<String, Source>, BackupError> {
    let mut files = BTreeMap::new();
    files.insert(
        DB_FILE.to_owned(),
        Source {
            path: db.to_owned(),
            wrapped_as: None,
        },
    );
    for name in STATE_FILES {
        let path = state_dir.join(name);
        if crate::files::regular_file(&path).map_err(at(&path))? {
            let wrapped_as = crate::sealing::label_of(name);
            files.insert(name.to_owned(), Source { path, wrapped_as });
        } else if name == KEY_FILE {
            return Err(BackupError::NoKey(state_dir.to_owned()));
        }
    }
    for dir in STATE_DIRS {
        let dir_path = state_dir.join(dir);
        let entries = match fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(at(&dir_path)(e)),
        };
        for entry in entries {
            let entry = entry.map_err(at(&dir_path))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            // A secret's partial write (`.<name>.<pid>.<n>.new`).
            if !plain_name(&name)
                || !crate::files::regular_file(&entry.path()).map_err(at(&dir_path))?
            {
                continue;
            }
            let path = format!("{dir}/{name}");
            let wrapped_as = crate::sealing::label_of(&path);
            files.insert(
                path,
                Source {
                    path: entry.path(),
                    wrapped_as,
                },
            );
        }
    }
    Ok(files)
}

/// A file name a backup holds: one component, not hidden.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0']) && name != ".."
}

/// Whether `path` is one a backup may hold, so a restore writes nothing
/// else: the database, a state file, or a plain file in a state
/// directory. Never absolute, never `..`.
pub fn allowed(path: &str) -> bool {
    if path == DB_FILE || STATE_FILES.contains(&path) {
        return true;
    }
    STATE_DIRS.iter().any(|dir| {
        path.strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(plain_name)
    })
}

/// What [`copy_hashed`] could not do.
enum CopyError {
    Read(io::Error),
    Write(io::Error),
}

/// `r` copied to `w` through `buf`: how many bytes, and their BLAKE3
/// hash.
fn copy_hashed(
    r: &mut impl Read,
    w: &mut impl Write,
    buf: &mut [u8],
) -> Result<(u64, blake3::Hash), CopyError> {
    let mut hash = blake3::Hasher::new();
    let mut size = 0u64;
    loop {
        let n = r.read(buf).map_err(CopyError::Read)?;
        if n == 0 {
            return Ok((size, hash.finalize()));
        }
        hash.update(&buf[..n]);
        w.write_all(&buf[..n]).map_err(CopyError::Write)?;
        size += n as u64;
    }
}

/// A buffer for [`copy_hashed`], zeroized: it holds files in the clear.
fn copy_buffer() -> Zeroizing<Vec<u8>> {
    Zeroizing::new(vec![0u8; 64 * 1024])
}

/// The directory whose files a backup keeps as they are: images do not
/// compress.
const STORED_DIR: &str = "images/";

/// The backup, written to `file`: each of `files`, a secret opened with
/// `open`, and the manifest last.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (create_into)"
)]
fn write_archive(
    file: File,
    partial: &Path,
    files: &BTreeMap<String, Source>,
    mut manifest: Manifest,
    key: SealKey,
    open: impl Fn(
        &Path,
        &str,
        Zeroizing<Vec<u8>>,
    ) -> Result<Zeroizing<Vec<u8>>, crate::sealing::SealingError>,
) -> Result<u64, BackupError> {
    let zip_error = |e: zip::result::ZipError| BackupError::Io {
        path: partial.to_owned(),
        source: io::Error::other(e),
    };
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut outer = ZipWriter::new(file);
    outer.start_file(README, stored).map_err(zip_error)?;
    outer
        .write_all(README_TEXT.as_bytes())
        .map_err(at(partial))?;
    outer
        .start_file(SEALED, stored.large_file(true))
        .map_err(zip_error)?;
    let seal = SealWriter::with_key(&mut outer, key)?;
    let mut inner = ZipWriter::new_stream(seal);
    let deflated = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(true);
    let kept = stored.large_file(true);
    let mut buf = copy_buffer();
    for (path, source) in files {
        let options = if path.starts_with(STORED_DIR) {
            kept
        } else {
            deflated
        };
        let from = &source.path;
        inner.start_file(path, options).map_err(zip_error)?;
        let copied = match source.wrapped_as {
            // A secret: small, opened in memory, and in the clear only
            // there and inside the seal.
            Some(label) => {
                let bytes = crate::files::read_private(from, None)
                    .and_then(|bytes| bytes.ok_or_else(|| io::ErrorKind::NotFound.into()))
                    .map_err(at(from))?;
                let plain = open(from, label, bytes)?;
                // The manifest names the key the archive holds, these
                // bytes: one that differs (replaced while the server ran)
                // would make a backup no restore opens.
                if path == KEY_FILE {
                    let found = crate::identity::secret_key(from, &plain)?
                        .public()
                        .to_string();
                    if found != manifest.endpoint_id {
                        return Err(BackupError::KeyChanged {
                            path: from.to_owned(),
                            expected: manifest.endpoint_id.clone(),
                            found,
                        });
                    }
                }
                copy_hashed(&mut plain.as_slice(), &mut inner, &mut buf)
            }
            None => {
                let mut file = File::open(from).map_err(at(from))?;
                copy_hashed(&mut file, &mut inner, &mut buf)
            }
        };
        let (size, hash) = copied.map_err(|e| match e {
            CopyError::Read(e) => at(from)(e),
            CopyError::Write(e) => at(partial)(e),
        })?;
        manifest.files.push(ManifestFile {
            path: path.clone(),
            size,
            blake3: hash.to_hex().to_string(),
        });
    }
    // Last, once every file's hash is known.
    inner.start_file(MANIFEST, deflated).map_err(zip_error)?;
    let json = serde_json::to_vec_pretty(&manifest).expect("a manifest serializes");
    inner.write_all(&json).map_err(at(partial))?;
    let seal = inner.finish().map_err(zip_error)?.into_inner();
    seal.finish().map_err(at(partial))?;
    let file = outer.finish().map_err(zip_error)?;
    file.sync_all().map_err(at(partial))?;
    Ok(file.metadata().map_err(at(partial))?.len())
}

/// Open the backup `file` with `password` into `into`, a directory that
/// exists, is private and empty: each file at its path in the state
/// directory, its size and hash checked against the manifest, and the
/// manifest checked to name every file the backup holds and nothing
/// else. The seal is checked in full before any file is written. On an
/// error `into` may hold part of the backup: the caller removes it.
/// Nothing is synced: a restore syncs what it keeps.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn open(file: &Path, password: &[u8], into: &Path) -> Result<Manifest, BackupError> {
    open_file(File::open(file).map_err(at(file))?, file, password, into)
}

/// [`open`] of the backup `file`, open already as `outer_file`: a restore
/// run as root opens the file as root, then acts as the state
/// directory's owner.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
pub fn open_file(
    outer_file: File,
    file: &Path,
    password: &[u8],
    into: &Path,
) -> Result<Manifest, BackupError> {
    let mut outer =
        ZipArchive::new(outer_file).map_err(|e| BackupError::NotABackup(e.to_string()))?;
    let mut sealed = outer
        .by_name(SEALED)
        .map_err(|_| BackupError::NotABackup(format!("it has no {SEALED}")))?;
    let payload_path = into.join(".payload.zip");
    let mut payload = crate::files::create_private(&payload_path).map_err(at(&payload_path))?;
    let result = (|| {
        sealed::open_into(&mut sealed, password, &mut payload)?;
        let mut inner = ZipArchive::new(&mut payload)
            .map_err(|e| BackupError::Damaged(format!("its contents are not readable: {e}")))?;
        let manifest: Manifest = {
            let mut entry = inner
                .by_name(MANIFEST)
                .map_err(|_| BackupError::Damaged("it has no manifest".into()))?;
            let mut json = Vec::new();
            entry.read_to_end(&mut json).map_err(at(file))?;
            serde_json::from_slice(&json)
                .map_err(|e| BackupError::Damaged(format!("its manifest: {e}")))?
        };
        if manifest.format != MANIFEST_FORMAT {
            return Err(BackupError::Damaged(format!(
                "its manifest is format {}, which this server does not know",
                manifest.format
            )));
        }
        let mut expected: BTreeMap<&str, &ManifestFile> = BTreeMap::new();
        for entry in &manifest.files {
            if !allowed(&entry.path) || expected.insert(&entry.path, entry).is_some() {
                return Err(BackupError::Damaged(format!(
                    "it names {:?}, which a backup does not hold",
                    entry.path
                )));
            }
        }
        let mut buf = copy_buffer();
        for i in 0..inner.len() {
            let mut entry = inner
                .by_index(i)
                .map_err(|e| BackupError::Damaged(e.to_string()))?;
            let name = entry
                .name()
                .map_err(|e| BackupError::Damaged(e.to_string()))?
                .into_owned();
            if name == MANIFEST {
                continue;
            }
            let Some(want) = expected.remove(name.as_str()) else {
                return Err(BackupError::Damaged(format!(
                    "it holds {name:?}, which its manifest does not name"
                )));
            };
            let dest = into.join(&name);
            if let Some(parent) = dest.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(at(parent))?;
            }
            let mut out = crate::files::create_private(&dest).map_err(at(&dest))?;
            let (size, hash) =
                copy_hashed(&mut entry, &mut out, &mut buf).map_err(|e| match e {
                    CopyError::Read(e) => BackupError::Damaged(format!("{name}: {e}")),
                    CopyError::Write(e) => at(&dest)(e),
                })?;
            if size != want.size || hash.to_hex().as_str() != want.blake3 {
                return Err(BackupError::Damaged(format!(
                    "{name} is not what its manifest says"
                )));
            }
        }
        if let Some(missing) = expected.keys().next() {
            return Err(BackupError::Damaged(format!("{missing} is missing")));
        }
        // What a restore cannot do without, checked before anything is
        // moved: the database, and the identity key the manifest names.
        if !manifest.files.iter().any(|f| f.path == DB_FILE) {
            return Err(BackupError::Damaged("it holds no database".into()));
        }
        if !manifest.files.iter().any(|f| f.path == KEY_FILE) {
            return Err(BackupError::Damaged("it holds no identity key".into()));
        }
        let key_path = into.join(KEY_FILE);
        let key = Zeroizing::new(fs::read(&key_path).map_err(at(&key_path))?);
        let key = crate::identity::secret_key(&key_path, &key)
            .map_err(|_| BackupError::Damaged("its identity key is not a key".into()))?;
        if key.public().to_string() != manifest.endpoint_id {
            return Err(BackupError::Damaged(format!(
                "its identity key is not {}, the server its manifest names",
                manifest.endpoint_id
            )));
        }
        Ok(manifest)
    })();
    drop(payload);
    let _ = fs::remove_file(&payload_path);
    result
}

/// The entries of the backup `file`'s outer zip, which anyone can read.
#[expect(
    clippy::disallowed_methods,
    reason = "the integration tests are its only caller"
)]
pub fn list(file: &Path) -> Result<Vec<String>, BackupError> {
    let outer = ZipArchive::new(File::open(file).map_err(at(file))?)
        .map_err(|e| BackupError::NotABackup(e.to_string()))?;
    Ok(outer
        .file_names()
        .filter_map(Result::ok)
        .map(Into::into)
        .collect())
}

/// A backup's file name: `spoolframe-<server>-<date>.zip`, the server's
/// name kept to letters, digits and dashes.
pub fn file_name(server: &str, unix_secs: i64) -> String {
    let mut name = crate::config::slug(server);
    if name.is_empty() {
        name = "server".into();
    }
    let date = spoolframe_types::date::CalendarDate::of_unix(unix_secs)
        .map_or_else(String::new, |d| format!("-{d}"));
    format!("spoolframe-{name}{date}.zip")
}

/// A long random password: 30 letters and digits in six groups of five,
/// about 150 bits, with no letters that read as digits.
pub fn generate_password() -> Result<Zeroizing<String>, crate::files::NoRandomness> {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut bytes = Zeroizing::new([0u8; 30]);
    crate::files::fill_random(bytes.as_mut())?;
    let mut out = Zeroizing::new(String::with_capacity(35));
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            out.push('-');
        }
        out.push(ALPHABET[usize::from(b & 31)] as char);
    }
    Ok(out)
}

/// Why `password` will not do for a backup, if it will not.
pub fn weak_password(password: &str) -> Option<String> {
    let chars = password.chars().count();
    if chars < MIN_PASSWORD_CHARS {
        return Some(format!(
            "a backup's password needs at least {MIN_PASSWORD_CHARS} characters ({chars} given)"
        ));
    }
    let distinct: std::collections::BTreeSet<char> = password.chars().collect();
    if distinct.len() < 5 {
        return Some("a backup's password needs more than a few different characters".into());
    }
    None
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_holds_only_the_state_it_names() {
        for path in [
            "spoolframe.db",
            "endpoint.key",
            "server.id",
            "runtime.ucl",
            "relay.key",
            "secrets/plex-token",
            "images/playlists/ab12.jpg",
        ] {
            assert!(allowed(path), "{path}");
        }
        for path in [
            "/etc/passwd",
            "../endpoint.key",
            "secrets/../endpoint.key",
            "secrets/a/b",
            "secrets/.hidden",
            "secrets/",
            "cache/artwork/x.jpg",
            "images/posters/x.jpg",
            "subtitles/x.srt",
            "spoolframe.db-wal",
        ] {
            assert!(!allowed(path), "{path}");
        }
    }

    /// Each file the sealing lists as a secret goes into a backup opened,
    /// as what it is wrapped as: the two lists never drift apart.
    #[tokio::test]
    async fn every_secret_the_sealing_lists_goes_in_unwrapped() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-secret-list").await;
        let dir = tmp.as_ref();
        let keys = crate::sealing::Keyring::default();
        crate::identity::load_or_create(dir, &keys).unwrap();
        crate::identity::load_or_create_at(dir, RELAY_KEY_FILE, &keys).unwrap();
        crate::config::secrets::Secrets::new(dir)
            .set("plex-token", "abc")
            .await
            .unwrap();
        let files = files_of(dir, &dir.join("copy.db")).unwrap();
        let listed = crate::sealing::secret_files(dir).unwrap();
        assert_eq!(listed.len(), 3);
        for (path, label) in listed {
            let name = path.strip_prefix(dir).unwrap().to_str().unwrap();
            assert_eq!(files[name].wrapped_as, Some(label), "{name}");
        }
    }

    /// A state directory a server ran in: its database and identity key.
    async fn ran(test: &str) -> (spoolframe_test_dir::TestDir, PathBuf) {
        let tmp = spoolframe_test_dir::TestDir::new(test).await;
        let dir = tmp.as_ref().join("state");
        crate::files::make_private_dir(&dir).unwrap();
        crate::store::Store::open(&dir).await.unwrap().close().await;
        crate::identity::load_or_create(&dir, &Default::default()).unwrap();
        (tmp, dir)
    }

    async fn backup(dir: &Path, endpoint_id: Option<String>) -> Result<Made, BackupError> {
        let out = dir.with_file_name(format!(
            "backup-{}.zip",
            crate::files::random_hex(4).unwrap()
        ));
        let secrets = Secrets {
            keys: Default::default(),
            endpoint_id,
        };
        let password = Zeroizing::new("a long backup password".to_owned());
        create(dir, secrets, &out, password, KdfParams::TEST).await
    }

    /// The copy of the database names a cover the directory no longer
    /// holds (replaced meanwhile): the backup copies again, and gives up
    /// rather than hold a playlist whose cover it lacks.
    #[tokio::test]
    async fn a_cover_the_database_copy_names_must_be_in_the_backup() {
        let (_tmp, dir) = ran("spoolframe-backup-cover-gone").await;
        let hash = "0123456789abcdef0123456789abcdef";
        let mut conn = crate::store::connect_existing(&dir).await.unwrap();
        sqlx::query(
            "INSERT INTO playlists (id, owner, name, kinds, created_at, updated_at, art) \
             VALUES ('p1', 'local:x', 'P', 1, 0, 0, ?1)",
        )
        .bind(crate::covers::cover_id(hash).to_string())
        .execute(&mut conn)
        .await
        .unwrap();
        conn.close().await.unwrap();
        assert!(matches!(
            backup(&dir, None).await,
            Err(BackupError::Changing)
        ));
        let covers = dir.join("images/playlists");
        fs::create_dir_all(&covers).unwrap();
        fs::write(covers.join(format!("{hash}.jpg")), b"cover").unwrap();
        backup(&dir, None).await.unwrap();
    }

    /// The identity key is in every backup, and is the one the manifest
    /// names, even when the server says its id from memory.
    #[tokio::test]
    async fn a_backup_holds_the_identity_key_its_manifest_names() {
        let (_tmp, dir) = ran("spoolframe-backup-key-checked").await;
        let id = crate::identity::load_existing(&dir, &Default::default())
            .unwrap()
            .unwrap()
            .public()
            .to_string();
        let other = iroh::SecretKey::generate().public().to_string();
        assert!(matches!(
            backup(&dir, Some(other)).await,
            Err(BackupError::KeyChanged { .. })
        ));
        assert_eq!(
            backup(&dir, Some(id.clone())).await.unwrap().endpoint_id,
            id
        );
        fs::remove_file(dir.join(KEY_FILE)).unwrap();
        assert!(matches!(
            backup(&dir, Some(id)).await,
            Err(BackupError::NoKey(_))
        ));
    }

    /// A sealed backup whose manifest is whole but which lacks the
    /// database, or whose key is another server's, is refused as it is
    /// opened: a restore never replaces a working server with it.
    #[tokio::test]
    async fn a_backup_without_its_database_or_with_another_key_does_not_open() {
        let (tmp, dir) = ran("spoolframe-backup-required").await;
        let key = crate::identity::load_existing(&dir, &Default::default())
            .unwrap()
            .unwrap();
        let raw = tmp.as_ref().join("raw.key");
        fs::write(&raw, key.to_bytes()).unwrap();
        let other = tmp.as_ref().join("other.key");
        fs::write(&other, iroh::SecretKey::generate().to_bytes()).unwrap();
        let db = tmp.as_ref().join("copy.db");
        fs::write(&db, b"SQLite format 3\0").unwrap();
        let source = |path: &Path| Source {
            path: path.to_owned(),
            wrapped_as: None,
        };
        for (case, files, want) in [
            ("no database", vec![(KEY_FILE, &raw)], "no database"),
            (
                "another key",
                vec![(KEY_FILE, &other), (DB_FILE, &db)],
                "identity key is not",
            ),
        ] {
            let files: BTreeMap<String, Source> = files
                .into_iter()
                .map(|(name, path)| (name.to_owned(), source(path)))
                .collect();
            let manifest = Manifest {
                format: MANIFEST_FORMAT,
                server_version: "test".into(),
                migration: 1,
                endpoint_id: key.public().to_string(),
                server_id: None,
                made_at: 0,
                files: Vec::new(),
            };
            let out = tmp.as_ref().join(format!("{}.zip", case.replace(' ', "-")));
            let password = b"a long backup password";
            let seal_key = SealKey::derive(password, KdfParams::TEST).unwrap();
            write_archive(
                File::create(&out).unwrap(),
                &out,
                &files,
                manifest,
                seal_key,
                |_, _, bytes| Ok(bytes),
            )
            .unwrap();
            let into = tmp
                .as_ref()
                .join(format!("{}-opened", case.replace(' ', "-")));
            fs::create_dir(&into).unwrap();
            let err = open(&out, password, &into).unwrap_err().to_string();
            assert!(err.contains(want), "{case}: {err}");
        }
    }

    /// What each secret is wrapped as follows from its place alone.
    #[test]
    fn a_secret_s_label_is_known_from_where_it_is() {
        use crate::sealing::{SECRET_LABEL, label_of};
        assert_eq!(label_of(KEY_FILE), Some(KEY_FILE));
        assert_eq!(label_of(RELAY_KEY_FILE), Some(RELAY_KEY_FILE));
        assert_eq!(label_of("secrets/plex-token"), Some(SECRET_LABEL));
        for not in [
            "secrets/",
            "secrets/.new",
            "secrets/a/b",
            "server.id",
            "images/x.jpg",
        ] {
            assert_eq!(label_of(not), None, "{not}");
        }
    }

    /// A server that starts while the CLI makes a backup leaves that
    /// backup's work alone, and removes work no one holds.
    #[tokio::test]
    async fn a_starting_server_leaves_a_running_backup_s_work_alone() {
        let (_tmp, dir) = ran("spoolframe-backup-work-held").await;
        let backups = dir.join("cache").join(BACKUPS_DIR);
        fs::create_dir_all(&backups).unwrap();
        let work = WorkDir::new_locked_in(&backups, WORK_PREFIX).unwrap();
        fs::write(work.path().join(DB_FILE), b"a copy").unwrap();
        let path = work.path().to_owned();
        super::super::Backups::new(&dir, KdfParams::TEST).unwrap();
        assert!(path.join(DB_FILE).exists());
        drop(work);
        let left = backups.join("work-abandoned");
        fs::create_dir(&left).unwrap();
        fs::write(left.join(DB_FILE), b"a copy").unwrap();
        super::super::Backups::new(&dir, KdfParams::TEST).unwrap();
        assert!(!left.exists());
    }

    /// The backups' directory made a link to one of the operator's: a
    /// start leaves what is there as it is.
    #[tokio::test]
    async fn a_linked_backups_directory_is_left_alone() {
        let (_tmp, dir) = ran("spoolframe-backup-linked").await;
        let theirs = dir.join("elsewhere");
        fs::create_dir_all(theirs.join(format!("{WORK_PREFIX}kept"))).unwrap();
        fs::write(theirs.join("sentinel"), b"mine").unwrap();
        fs::write(
            theirs.join(format!("{WORK_PREFIX}kept")).join(DB_FILE),
            b"mine too",
        )
        .unwrap();
        fs::create_dir_all(dir.join("cache")).unwrap();
        std::os::unix::fs::symlink(&theirs, dir.join("cache").join(BACKUPS_DIR)).unwrap();
        super::super::Backups::new(&dir, KdfParams::TEST).unwrap();
        assert_eq!(fs::read(theirs.join("sentinel")).unwrap(), b"mine");
        assert_eq!(
            fs::read(theirs.join(format!("{WORK_PREFIX}kept")).join(DB_FILE)).unwrap(),
            b"mine too"
        );
    }

    #[test]
    fn a_file_name_says_the_server_and_the_date() {
        assert_eq!(
            file_name("Den's Media!", 1_796_688_000),
            "spoolframe-den-s-media-2026-12-08.zip"
        );
        assert_eq!(file_name("", 0), "spoolframe-server-1970-01-01.zip");
    }

    #[test]
    fn a_generated_password_is_long_and_never_the_same() {
        let one = generate_password().unwrap();
        assert_eq!(one.len(), 35);
        assert!(weak_password(&one).is_none());
        assert_ne!(*one, *generate_password().unwrap());
    }

    #[test]
    fn a_short_or_samey_password_is_weak() {
        assert!(weak_password("short").is_some());
        assert!(weak_password("aaaaaaaaaaaaaaaa").is_some());
        assert!(weak_password("correct horse battery").is_none());
    }
}
