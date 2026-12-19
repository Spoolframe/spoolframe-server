//! Files written whole and kept: each written beside its place, synced,
//! renamed into it, and the rename made durable by syncing the directory.
//! A crash leaves the old file or the new one, never half of one, and
//! never an earlier write lost behind a later one. The downloads' own
//! files are written so, and an app's storage in files may be (the FFI's
//! `FileStorage`).

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Each write's temporary file has its own name, so two writes of one
/// path never share one; with the process's id in it, so a sweep
/// ([`remove_temporaries`]) knows this process's own writes under way.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path`, whole, made durable before it returns. Its
/// directory is made if it is not there.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on a blocking thread: inside spawn_blocking (the downloads' on_disk and writing, Bridge's for FileStorage), or on the offline-db thread (playlist covers)"
)]
pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = temporary(path, bytes)?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    sync_dir(parent(path))
}

/// [`write`], only if there is no file at `path`: `false`, and nothing
/// written, if there is one. Atomic between processes (a link, which
/// fails on a name taken); where the filesystem has no links, a file
/// made in the instant between the look and the rename is written over.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (the downloads' writing)"
)]
pub fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    let temporary = temporary(path, bytes)?;
    let linked = match fs::hard_link(&temporary, path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(_) => match fs::symlink_metadata(path) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::rename(&temporary, path).map(|()| true)
            }
            Err(e) => Err(e),
        },
    };
    let _ = fs::remove_file(&temporary);
    let linked = linked?;
    if linked {
        sync_dir(parent(path))?;
    }
    Ok(linked)
}

/// [`write`], only if `path` still holds `expected`: `false`, and nothing
/// written, if another writer (another process on the same directory)
/// changed it since it was read. Compared just before the rename: a write
/// in the instant between is written over.
pub fn replace_if(path: &Path, expected: &[u8], bytes: &[u8]) -> std::io::Result<bool> {
    let temporary = temporary(path, bytes)?;
    swap_if(path, &temporary, expected)
}

/// [`replace_if`] that never makes `path`'s directory again: `false` when
/// it is gone (another process removed what it held), or goes before the
/// rename.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (the downloads' writing)"
)]
pub fn replace_existing_if(path: &Path, expected: &[u8], bytes: &[u8]) -> std::io::Result<bool> {
    if !parent(path).is_dir() {
        return Ok(false);
    }
    let temporary = match temporary_in(path, bytes, false) {
        Ok(temporary) => temporary,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match swap_if(path, &temporary, expected) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        swapped => swapped,
    }
}

/// `temporary` renamed to `path` if `path` holds `expected`, else removed.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by replace_if and replace_existing_if, on a blocking thread"
)]
fn swap_if(path: &Path, temporary: &Path, expected: &[u8]) -> std::io::Result<bool> {
    let replaced = match fs::read(path) {
        Ok(now) if now == expected => {
            #[cfg(test)]
            before_rename::run(path);
            fs::rename(temporary, path).map(|()| true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if !matches!(replaced, Ok(true)) {
        let _ = fs::remove_file(temporary);
    }
    let replaced = replaced?;
    if replaced {
        sync_dir(parent(path))?;
    }
    Ok(replaced)
}

/// What a test runs inside [`swap_if`]'s window, between the compare and
/// the rename: where another writer's change would be lost.
#[cfg(test)]
pub(crate) mod before_rename {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    type Hook = Box<dyn FnOnce() + Send>;

    static HOOKS: Mutex<Vec<(PathBuf, Hook)>> = Mutex::new(Vec::new());

    /// Run `hook` once, at the next swap of the file at `path`.
    pub(crate) fn set(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        HOOKS.lock().unwrap().push((path, Box::new(hook)));
    }

    pub(super) fn run(path: &Path) {
        let hook = {
            let mut hooks = HOOKS.lock().unwrap();
            let at = hooks.iter().position(|(p, _)| p == path);
            at.map(|at| hooks.remove(at).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// `bytes` written and synced to a temporary file of this process's
/// beside `path`, its directory made if it is not there.
fn temporary(path: &Path, bytes: &[u8]) -> std::io::Result<std::path::PathBuf> {
    temporary_in(path, bytes, true)
}

/// [`temporary`], its directory made only if `make_dir`.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by temporary and replace_existing_if, on a blocking thread"
)]
fn temporary_in(path: &Path, bytes: &[u8], make_dir: bool) -> std::io::Result<std::path::PathBuf> {
    let dir = parent(path);
    if make_dir {
        fs::create_dir_all(dir)?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let temporary = dir.join(format!(".{name}.{pid}.{n}.tmp"));
    let written = fs::File::create(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(temporary)
}

/// Remove `path`, made durable before it returns; one not there is fine.
#[expect(
    clippy::disallowed_methods,
    reason = "FileStorage's write, through Bridge's spawn_blocking, is its only caller"
)]
pub fn remove(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_dir(parent(path)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Remove the temporary files [`write`] left in `dir` when a crash cut it
/// short: `.<name>.<pid>.<n>.tmp` (`.<name>.<n>.tmp` before 0.17) of
/// another process. This process's are writes under way (another
/// storage on the same directory, as an Android Activity made again
/// while the old client still writes), and are left. A name from
/// [`file_name`] never starts with `.`.
#[expect(
    clippy::disallowed_methods,
    reason = "FileStorage::new, on the app's own thread, is its only caller"
)]
pub fn remove_temporaries(dir: &Path) -> std::io::Result<()> {
    let ours = format!(".{}.", std::process::id());
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(stem) = name.strip_suffix(".tmp").filter(|_| name.starts_with('.')) else {
            continue;
        };
        // `<stem>` ends `.<pid>.<n>`: ours where `<pid>` is.
        let mine = stem.rfind('.').is_some_and(|n| stem[..=n].ends_with(&ours));
        if !mine {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// A key as one file name: letters, digits, `-` and `_` as they are,
/// every other byte as `%XX`. Keys have slashes (`sessions/<id>`), and a
/// key of `..` must not leave the directory.
pub fn file_name(key: &str) -> String {
    let mut name = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name
}

fn parent(path: &Path) -> &Path {
    path.parent().expect("a file in a directory")
}

/// Make the renames, removals and new directories in `dir` durable.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on a blocking thread: by write and remove, and FileStorage::new on the app's own thread"
)]
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spoolframe-sdk-files-{}-{test}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// A file written only where there is none is not written over one
    /// another writer made first.
    #[test]
    fn write_new_keeps_a_file_there() {
        let dir = scratch("write-new");
        let path = dir.join("manifest.json");
        let first = write_new(&path, b"first").unwrap();
        let second = write_new(&path, b"second").unwrap();
        assert_eq!(
            (first, second, fs::read(&path).unwrap(), names(&dir)),
            (
                true,
                false,
                b"first".to_vec(),
                vec!["manifest.json".to_owned()]
            )
        );
    }

    /// A file replaced only if it is as read is not replaced once another
    /// writer changed it.
    #[test]
    fn replace_if_keeps_another_writer_s_change() {
        let dir = scratch("replace-if");
        let path = dir.join("manifest.json");
        write(&path, b"read").unwrap();
        write(&path, b"theirs").unwrap();
        let replaced = replace_if(&path, b"read", b"mine").unwrap();
        let again = replace_if(&path, b"theirs", b"mine").unwrap();
        assert_eq!(
            (replaced, again, fs::read(&path).unwrap(), names(&dir)),
            (
                false,
                true,
                b"mine".to_vec(),
                vec!["manifest.json".to_owned()]
            )
        );
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_write_replaces_the_file_and_leaves_nothing_beside_it() {
        let dir = scratch("write");
        let path = dir.join("manifest.json");
        write(&path, b"1").unwrap();
        write(&path, b"22").unwrap();
        assert_eq!(
            (fs::read(&path).unwrap(), names(&dir)),
            (b"22".to_vec(), vec!["manifest.json".to_owned()])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_s_temporary_files_are_removed_and_the_files_kept() {
        let dir = scratch("temporaries");
        write(&dir.join("servers"), b"[]").unwrap();
        fs::write(dir.join(".servers.9.tmp"), b"half").unwrap();
        remove_temporaries(&dir).unwrap();
        assert_eq!(names(&dir), ["servers"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A temporary file of this process is a write under way: a sweep
    /// leaves it, and removes another process's.
    #[test]
    fn a_sweep_leaves_this_process_s_writes_under_way() {
        let dir = scratch("ours");
        fs::create_dir_all(&dir).unwrap();
        let ours = format!(".session.{}.3.tmp", std::process::id());
        fs::write(dir.join(&ours), b"half").unwrap();
        fs::write(dir.join(".session.1.4.tmp"), b"half").unwrap();
        remove_temporaries(&dir).unwrap();
        assert_eq!(names(&dir), [ours]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_removed_file_is_gone_and_one_not_there_is_fine() {
        let dir = scratch("remove");
        let path = dir.join("servers");
        write(&path, b"[]").unwrap();
        remove(&path).unwrap();
        assert_eq!((path.exists(), remove(&path).is_ok()), (false, true));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_with_slashes_and_dots_is_one_name() {
        assert_eq!(file_name("sessions/../x"), "sessions%2F%2E%2E%2Fx");
    }
}
