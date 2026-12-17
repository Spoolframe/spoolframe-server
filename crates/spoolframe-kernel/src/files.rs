//! Opening files that someone other than the server can change: media
//! and the subtitle files beside them (PX-09 B-1). And keeping the
//! server's own files to its own user (PX-11 finding 35), writing them so
//! a crash leaves them whole, and the stamp a cache keys a file by.

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;

pub mod owner;
pub mod state_lock;

/// `work`, which blocks on the disk, a child or the terminal, run on the
/// blocking pool and waited for: how async code runs the server's own
/// blocking helpers (MAINTAINER.md, Blocking I/O). A panic in it is
/// resumed here. It is cancelled only by a runtime shutting down, which
/// drops the caller too. It runs in the caller's span, under the caller's
/// subscriber: what it logs, and the spans it makes (a conversion's run),
/// are the caller's, as if it had run on the caller's task.
pub async fn run_blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let span = tracing::Span::current();
    let work = move || tracing::dispatcher::with_default(&dispatch, || span.in_scope(work));
    joined(tokio::task::spawn_blocking(work)).await
}

/// What `task` returned, awaited: a panic in it is resumed here, as if it
/// had been the caller's. Only a runtime shutting down cancels a task,
/// and that drops the caller too.
pub async fn joined<T>(task: tokio::task::JoinHandle<T>) -> T {
    match task.await {
        Ok(done) => done,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(e) => panic!("a task was cancelled: {e}"),
        },
    }
}

/// `dir`, made if missing, as only the server's user may enter it
/// (PX-11 finding 35): a cache holds what users watch. One an older
/// server made open to everyone is closed.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// `dir` and the directories above it made if missing, each only the
/// server's user may enter; whether `dir` was made. Unlike
/// [`private_dir`], one there already keeps its mode: the state directory
/// may be a path someone else can swap, and is not one to chmod.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn make_private_dir(dir: &Path) -> std::io::Result<bool> {
    let created = !dir.exists();
    if created {
        refuse_root_in_theirs(dir)?;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(created)
}

/// `path` made new, mode 0600, open to read and write: an error if
/// anything is there, a link above all. Run as root, refused in a
/// directory root does not own ([`refuse_root_in_theirs`]).
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    refuse_root_in_theirs(path)?;
    create_private_where_asked(path)
}

/// [`create_private`] for a file root was asked to write where it is,
/// outside the state directory (a backup's output): made as whoever runs
/// this, in a directory of anyone's.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn create_private_where_asked(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// The file the server keeps in the copy pool's and the download area's
/// directory, saying it is the server's own: what it may chmod and empty
/// a `making` of at start.
pub const OWNED_MARK: &str = ".spoolframe-owned";

/// The server's claim on area `dir` (`setting` names it): whether it may
/// treat `dir` as its own. One with [`OWNED_MARK`] is; so is one missing
/// or empty, and one from before the mark: `in_use` (a file the store
/// names is in it), or its `making` holds only names `ours` takes. Any
/// other is someone else's folder, refused untouched, saying what to do.
#[expect(
    clippy::disallowed_methods,
    reason = "reached only inside spawn_blocking (fresh_making_dir, from optimized.rs and downloads.rs at start)"
)]
fn claim_area(
    dir: &Path,
    making: &Path,
    setting: &str,
    in_use: bool,
    ours: impl Fn(&str) -> bool,
) -> std::io::Result<()> {
    let mark = dir.join(OWNED_MARK);
    let owned = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(e),
        Ok(mut entries) => {
            std::fs::symlink_metadata(&mark).is_ok_and(|m| m.is_file())
                || entries.next().is_none()
                || in_use
                || holds_only(making, ours)
        }
    };
    if !owned {
        return Err(std::io::Error::other(format!(
            "{setting} is {}, which holds files the server did not put there: set {setting} \
             to a new or empty directory, or, if it is this server's own, create the empty \
             file {}",
            dir.display(),
            mark.display()
        )));
    }
    private_dir(dir)?;
    if std::fs::symlink_metadata(&mark).is_err() {
        replace_private(
            &mark,
            b"spoolframe-server keeps its files here and removes those it no longer wants.\n",
        )?;
    }
    Ok(())
}

/// Whether `making` is a directory whose every entry `ours` takes.
#[expect(
    clippy::disallowed_methods,
    reason = "reached only inside spawn_blocking (fresh_making_dir, from optimized.rs and downloads.rs at start)"
)]
fn holds_only(making: &Path, ours: impl Fn(&str) -> bool) -> bool {
    if !std::fs::symlink_metadata(making).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    std::fs::read_dir(making).is_ok_and(|entries| {
        entries
            .into_iter()
            .all(|e| e.is_ok_and(|e| e.file_name().to_str().is_some_and(&ours)))
    })
}

/// `dir` claimed ([`claim_area`]) and its `making` directory private and
/// emptied of what a stopped server was writing there: whether it held
/// anything. An error names the directory it is about.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (optimized.rs and downloads.rs, at start)"
)]
pub fn fresh_making_dir(
    dir: &Path,
    making: &Path,
    setting: &str,
    in_use: bool,
    ours: impl Fn(&str) -> bool,
) -> Result<bool, (std::path::PathBuf, std::io::Error)> {
    let at = |dir: &Path| {
        let dir = dir.to_path_buf();
        move |e| (dir, e)
    };
    claim_area(dir, making, setting, in_use, ours).map_err(at(dir))?;
    let removed = match std::fs::remove_dir_all(making) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(at(making)(e)),
    };
    private_dir(making).map_err(at(making))?;
    Ok(removed)
}

/// Refuse, run as root, to make `path` in a directory someone else owns
/// (the nearest one above it that exists): a command that forgot to act
/// as the state directory's owner (RFC-012) fails here, at once, rather
/// than leave a file of root's that stops the server's next start.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn refuse_root_in_theirs(path: &Path) -> std::io::Result<()> {
    if !is_root() {
        return Ok(());
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let (uid, _) = owner::owner_of(parent)?;
    root_may_write(0, uid, path)
}

/// Whether a process of `euid` may make `path` in a directory `owner`
/// owns: anyone but root may, and root only in its own.
fn root_may_write(euid: u32, owner: u32, path: &Path) -> std::io::Result<()> {
    if euid == 0 && owner != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "will not make {} as root in a directory user {owner} owns: run as root, a \
                 command acts as the state directory's owner there",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Whether this process runs as root (its effective user id is 0).
pub fn is_root() -> bool {
    // SAFETY: geteuid(2) only reads the process's effective user id.
    unsafe { libc::geteuid() == 0 }
}

/// What [`read_private`] refuses: a file others have a mode bit on, which
/// may already be someone else's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("readable by others (mode {mode:o}; want {want:o})")]
pub struct Exposed {
    pub mode: u32,
    pub want: u32,
}

impl Exposed {
    /// The [`Exposed`] an error from [`read_private`] carries, if it is one.
    pub fn of(e: &std::io::Error) -> Option<Self> {
        e.get_ref()?.downcast_ref::<Self>().copied()
    }
}

/// `path` opened to read, `None` if nothing is there: its last component
/// never followed as a link, never waited on (a FIFO), close-on-exec, and
/// refused unless what was opened is a regular file. With `want_mode`,
/// refused ([`Exposed`]) when others have any mode bit on it. Checked on
/// the open file, so nothing can be swapped in between.
pub fn open_private(path: &Path, want_mode: Option<u32>) -> std::io::Result<Option<std::fs::File>> {
    open_private_here(path, want_mode)
}

/// [`open_private`], where it is called.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by open_private and read_private, which block by design"
)]
fn open_private_here(
    path: &Path,
    want_mode: Option<u32>,
) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if let Some(want) = want_mode
        && mode & 0o077 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            Exposed { mode, want },
        ));
    }
    Ok(Some(file))
}

/// What [`open_private`] opens, read whole, zeroed when dropped: how every
/// secret, key and the runtime layer are read.
pub fn read_private(
    path: &Path,
    want_mode: Option<u32>,
) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
    use std::io::Read as _;
    let Some(mut file) = open_private_here(path, want_mode)? else {
        return Ok(None);
    };
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Whether `path` is a regular file itself, not a link: `false` when
/// nothing is there.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn regular_file(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// `dir`'s new, renamed and removed names on disk. Blocking by design
/// (`clippy.toml` bans it): each caller says where it runs it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// A name beside `path`, in its directory: `name` given `path`'s own file
/// name.
pub fn sibling(path: &Path, name: impl FnOnce(&str) -> String) -> std::path::PathBuf {
    let own = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    path.with_file_name(name(&own))
}

/// The OS gave no random bytes. Nothing secret or unique is made
/// without them: the operation that asked is refused.
#[derive(Debug, thiserror::Error)]
#[error("the OS gave no random bytes")]
pub struct NoRandomness(#[source] getrandom::Error);

impl From<NoRandomness> for std::io::Error {
    fn from(e: NoRandomness) -> Self {
        Self::other(e)
    }
}

/// `buf` filled with random bytes from the OS.
pub fn fill_random(buf: &mut [u8]) -> Result<(), NoRandomness> {
    fill_from(getrandom::fill, buf)
}

/// `buf` filled by `source`: the OS's, or a test's that fails.
fn fill_from(
    source: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
    buf: &mut [u8],
) -> Result<(), NoRandomness> {
    source(buf).map_err(NoRandomness)
}

/// `bytes` random bytes from the OS, as hex: a name or a secret no one
/// can guess. In `files`, not at the crate root: lib.rs declares only
/// modules, so every path to an item is a module edge (layers.py).
pub fn random_hex(bytes: usize) -> Result<String, NoRandomness> {
    let mut buf = vec![0u8; bytes];
    fill_random(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// `bytes` in place as `path`, mode 0600: written beside it and renamed
/// over it, so a crash leaves the old file or the new one; the directory
/// synced after.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn replace_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_private_unsynced(path, bytes)?;
    match path.parent() {
        Some(dir) => sync_dir(dir),
        None => Ok(()),
    }
}

/// [`replace_private`] but for the directory's sync, which the caller does
/// once for many files: the file itself is on disk before the rename.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn replace_private_unsynced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let suffix = random_hex(8)?;
    let partial = sibling(path, |name| format!(".{name}.{suffix}.new"));
    let written = (|| {
        let mut file = create_private(&partial)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&partial, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// `path`, made empty if missing, as only the server's user may read or
/// write it; one made open to everyone is closed.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// `path` opened to read without waiting, if what it leads to is a
/// regular file: a FIFO swapped in for a file does not hold the read until
/// something writes to it, and a FIFO, device or directory is refused.
/// Links are followed: a library's media may be reached through them.
pub async fn open_nonblocking(path: &Path) -> std::io::Result<tokio::fs::File> {
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .await?;
    if !file.metadata().await?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// `path` opened to read if it is a regular file and its last component
/// is not a symlink, which a consumer who can write to a library folder
/// could point anywhere the server can read; not a FIFO or a device
/// either. O_NOFOLLOW guards the last component only: a link among the
/// directories above it is followed, as it is for the media. A subtitle
/// file may be replaced during its playback (P2-11), so it is checked on
/// every open rather than pinned at the start.
pub async fn open_regular(path: &Path) -> std::io::Result<tokio::fs::File> {
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .await?;
    if !file.metadata().await?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// Whether `path` is a regular file itself, not a symlink, before a path
/// is handed to ffmpeg, which follows links. A swap after this check still
/// reaches ffmpeg; what it then reads is parsed as a subtitle, not served.
pub async fn is_regular(path: &Path) -> std::io::Result<()> {
    if tokio::fs::symlink_metadata(path).await?.is_file() {
        Ok(())
    } else {
        Err(std::io::Error::other("not a regular file"))
    }
}

/// `bytes` written to `path` and synced, ready to be renamed into place:
/// after a power loss the final name never holds an empty or partial file
/// (review 2026-10-11 L19).
pub async fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::File::create(path).await?;
    file.write_all(bytes).await?;
    file.sync_all().await
}

/// A file's size and modification time (nanoseconds).
pub async fn stamp(path: &Path) -> std::io::Result<(u64, u128)> {
    let meta = tokio::fs::metadata(path).await?;
    let modified = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok((meta.len(), modified))
}

/// A file's size and modification time as one string, `"<size>
/// <nanoseconds>"`: how a row keeps them, to tell the file as it was
/// from the file now (PX-03's syncs, PX-37's copies).
pub async fn stamp_text(path: &Path) -> std::io::Result<String> {
    let (size, modified) = stamp(path).await?;
    Ok(format!("{size} {modified}"))
}

/// A cache key's hash of `parts`, each ended by a NUL so no two lists of
/// parts run together into one.
pub fn hash_parts(parts: &[String]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    hash.finalize()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    /// An OS that gives no random bytes is an error, not a panic, and the
    /// error keeps why the OS said no, through an `io::Error` too.
    #[test]
    fn no_random_bytes_is_an_error_with_its_cause() {
        let mut buf = [0u8; 8];
        let refused = fill_from(|_| Err(getrandom::Error::UNSUPPORTED), &mut buf).unwrap_err();
        let io = std::io::Error::from(refused);
        let ours = io.get_ref().expect("our error inside");
        assert_eq!(ours.to_string(), "the OS gave no random bytes");
        let cause = ours.source().expect("the OS's cause");
        assert_eq!(cause.to_string(), getrandom::Error::UNSUPPORTED.to_string());
    }

    /// Root makes nothing in a directory another user owns; anyone else,
    /// and root in its own, may.
    #[test]
    fn root_makes_private_files_only_in_its_own_directories() {
        let path = Path::new("/var/lib/spoolframe/master.key");
        let err = root_may_write(0, 1000, path).unwrap_err();
        assert!(
            err.to_string().contains("/var/lib/spoolframe/master.key"),
            "{err}"
        );
        assert!(root_may_write(0, 0, path).is_ok());
        assert!(root_may_write(1000, 1000, path).is_ok());
        assert!(root_may_write(1000, 0, path).is_ok());
    }

    #[tokio::test]
    async fn media_that_is_not_a_regular_file_is_not_opened() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-files-media").await;
        let dir = tmp.as_ref();
        std::fs::create_dir(dir.join("Movie.mkv")).unwrap();
        assert!(open_nonblocking(&dir.join("Movie.mkv")).await.is_err());
        std::fs::write(dir.join("Film.mkv"), b"film").unwrap();
        std::os::unix::fs::symlink(dir.join("Film.mkv"), dir.join("Linked.mkv")).unwrap();
        assert!(open_nonblocking(&dir.join("Linked.mkv")).await.is_ok());
    }

    #[tokio::test]
    async fn a_symlink_to_a_regular_file_is_not_opened() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-files-symlink").await;
        let dir = tmp.as_ref();
        std::fs::write(dir.join("secret"), b"key").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), dir.join("Movie.srt")).unwrap();
        assert!(open_regular(&dir.join("Movie.srt")).await.is_err());
        assert!(is_regular(&dir.join("Movie.srt")).await.is_err());
        assert!(open_regular(&dir.join("secret")).await.is_ok());
    }
}
