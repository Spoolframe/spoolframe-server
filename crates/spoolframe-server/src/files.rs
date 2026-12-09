//! Opening files that someone other than the server can change: media
//! and the subtitle files beside them (PX-09 B-1). And keeping the
//! server's own files to its own user (PX-11 finding 35), writing them so
//! a crash leaves them whole, and the stamp a cache keys a file by.

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;

/// `dir`, made if missing, as only the server's user may enter it
/// (PX-11 finding 35): a cache holds what users watch. One an older
/// server made open to everyone is closed.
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
pub fn make_private_dir(dir: &Path) -> std::io::Result<bool> {
    let created = !dir.exists();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    Ok(created)
}

/// `path` made new, mode 0600, open to read and write: an error if
/// anything is there, a link above all.
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// `dir` and its `making` directory, each private ([`private_dir`]), and
/// `making` emptied of what a stopped server was writing there: whether
/// it held anything. An error names the directory it is about.
pub fn fresh_making_dir(
    dir: &Path,
    making: &Path,
) -> Result<bool, (std::path::PathBuf, std::io::Error)> {
    let at = |dir: &Path| {
        let dir = dir.to_path_buf();
        move |e| (dir, e)
    };
    private_dir(dir).map_err(at(dir))?;
    let removed = match std::fs::remove_dir_all(making) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(at(making)(e)),
    };
    private_dir(making).map_err(at(making))?;
    Ok(removed)
}

/// `path`, made empty if missing, as only the server's user may read or
/// write it; one made open to everyone is closed.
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
mod tests {
    use super::*;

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
