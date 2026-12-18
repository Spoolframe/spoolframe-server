//! The server's Iroh secret key: its permanent identity (ARCHITECTURE §11).
//!
//! Clients pin the server's `EndpointId` (P1-13) and federation will use it
//! as the server's name (§27), so the key is made once and then only ever
//! loaded. A key file that exists but cannot be used is a fatal error,
//! never a reason to make a new one: that would silently break every pin.
//!
//! On disk the key is wrapped under the server's master key (RFC-013,
//! [`crate::sealing`]), and keeps its name: a server older than RFC-013
//! expects 32 bytes there and refuses the wrapped file. A plain key of 32
//! bytes, an older server's, is still read, and wrapped at the next start.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use iroh::{EndpointId, KeyParsingError, SecretKey};
use spoolframe_protocol::server_id::SERVER_ID_BYTES;
use spoolframe_protocol::{EndpointKey, InvalidServerId, ServerId};

use crate::sealing::{Keyring, MasterKey};

/// `id`'s key, as the wire and the store carry it.
pub fn endpoint_key(id: &EndpointId) -> EndpointKey {
    EndpointKey::from_bytes(*id.as_bytes())
}

/// The iroh id of `key`, to dial or to verify with: `Err` if its bytes
/// are not a point on the curve, which an [`EndpointKey`] does not check.
pub fn endpoint_id(key: &EndpointKey) -> Result<EndpointId, KeyParsingError> {
    EndpointId::from_bytes(key.as_bytes())
}

/// The key file's name inside the state directory.
pub const KEY_FILE: &str = "endpoint.key";

/// The server id's file inside the state directory, beside the key.
pub const SERVER_ID_FILE: &str = "server.id";

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("cannot read the server key {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the server key {path} is not a key ({len} bytes, expected 32)")]
    Malformed { path: PathBuf, len: usize },
    #[error(
        "the server key {path} is readable by others (mode {mode:o}); \
         run `chmod 600 {path}`"
    )]
    Exposed { path: PathBuf, mode: u32 },
    #[error("cannot create {path}: {source}")]
    Create {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "the server id {path} is not one ({source}); restore it from a backup: \
         a new one would leave every app passkey behind"
    )]
    MalformedServerId {
        path: PathBuf,
        source: InvalidServerId,
    },
    #[error(
        "{state_dir} has no server key ({KEY_FILE}), but {why}: this server ran before, and a \
         new key would make it a new server that no app knows. Nothing was changed. Put its \
         identity back: restore a backup (`spoolframe-server restore <file>`), or the key from \
         its recovery phrase (`spoolframe-server identity restore`). Or keep the data under a \
         new identity: `spoolframe-server identity new --replace`"
    )]
    Lost { state_dir: PathBuf, why: String },
    #[error(transparent)]
    Sealing(#[from] crate::sealing::SealingError),
}

/// The key of a relay of the operator's own (P6-04): its identity, apart
/// from the server's, in a state directory of the relay's own (a server's
/// is refused: `spoolframe_server::own_relay::key_in`).
pub const RELAY_KEY_FILE: &str = "relay.key";

/// The key in `state_dir`, made (with mode `0600`) if there is none yet,
/// and only in a state directory no server ran in ([`refuse_lost`]); the
/// master key that wraps it from `keys`.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn load_or_create(state_dir: &Path, keys: &Keyring) -> Result<SecretKey, IdentityError> {
    refuse_lost(state_dir)?;
    load_or_create_at(state_dir, KEY_FILE, keys)
}

/// [`IdentityError::Lost`] if `state_dir` has no key but a server ran
/// there: it has a server id, or a database with a user in it. A key
/// made then would be a new identity under the old data, which every app
/// that pinned the server refuses; a key lost is put back from a backup
/// or its phrase, or replaced on purpose (`identity new --replace`). A
/// state directory with nothing of a server's in it is new, and is given
/// a key. Run before anything is made at start, the master key included.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn refuse_lost(state_dir: &Path) -> Result<(), IdentityError> {
    let lost = |why: String| IdentityError::Lost {
        state_dir: state_dir.to_owned(),
        why,
    };
    let key = state_dir.join(KEY_FILE);
    match fs::symlink_metadata(&key) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(source) => return Err(IdentityError::Read { path: key, source }),
    }
    let id = state_dir.join(SERVER_ID_FILE);
    match fs::symlink_metadata(&id) {
        Ok(_) => return Err(lost(format!("it has a server id ({SERVER_ID_FILE})"))),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(source) => return Err(IdentityError::Read { path: id, source }),
    }
    let db = state_dir.join(crate::store::DB_FILE);
    match fs::symlink_metadata(&db) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(IdentityError::Read { path: db, source }),
    }
    match users_in(state_dir) {
        Ok(0) => Ok(()),
        Ok(n) => Err(lost(format!(
            "its database ({}) has {n} user(s)",
            crate::store::DB_FILE
        ))),
        Err(e) => Err(lost(format!(
            "its database ({}) is there and cannot be read to tell whether a server ran ({e})",
            crate::store::DB_FILE
        ))),
    }
}

/// How many users `state_dir`'s database has, which exists: none in one
/// without the table yet. On a runtime and a thread of its own: called
/// from inside one, or from none.
fn users_in(state_dir: &Path) -> Result<i64, String> {
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            use sqlx::Connection as _;
            let mut conn = crate::store::connect_existing(state_dir)
                .await
                .map_err(|e| e.to_string())?;
            let has_table: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'users')",
            )
            .fetch_one(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
            let users = if has_table {
                sqlx::query_scalar("SELECT count(*) FROM users")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|e| e.to_string())?
            } else {
                0
            };
            let _ = conn.close().await;
            Ok(users)
        })
    };
    std::thread::scope(|s| s.spawn(run).join()).map_err(|_| "it panicked".to_owned())?
}

/// The key in `state_dir`'s `file`, made (with mode `0600`) if there is
/// none yet: [`load_or_create`]'s, for another key.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn load_or_create_at(
    state_dir: &Path,
    file: &str,
    keys: &Keyring,
) -> Result<SecretKey, IdentityError> {
    sweep_partials(state_dir);
    let path = state_dir.join(file);
    match read_key_file(&path)? {
        Some(bytes) => secret_key(&path, &keys.open(state_dir, &path, file, bytes)?),
        None => create(state_dir, &path, file, keys),
    }
}

/// The key file at `path` as it is on disk, `None` if there is none.
/// Like ssh: a key others can read may already be someone else's, and
/// serving with it would hide that.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn read_key_file(path: &Path) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, IdentityError> {
    crate::files::read_private(path, Some(0o600)).map_err(|source| match crate::files::Exposed::of(
        &source,
    ) {
        Some(exposed) => IdentityError::Exposed {
            path: path.to_owned(),
            mode: exposed.mode,
        },
        None => IdentityError::Read {
            path: path.to_owned(),
            source,
        },
    })
}

/// The key in `state_dir`, if there is one: never made. What a backup
/// and the recovery phrase read (RFC-012), which must not make a server
/// an identity it never had.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn load_existing(state_dir: &Path, keys: &Keyring) -> Result<Option<SecretKey>, IdentityError> {
    let path = state_dir.join(KEY_FILE);
    read_key_file(&path)?
        .map(|bytes| secret_key(&path, &keys.open(state_dir, &path, KEY_FILE, bytes)?))
        .transpose()
}

/// The key in `state_dir`'s `file`, opened with `master` if it is
/// wrapped, `None` if there is none: never made. A file wrapped under
/// another key, or by a newer server, is [`IdentityError::Sealing`].
pub fn load_with(
    state_dir: &Path,
    file: &str,
    master: &MasterKey,
) -> Result<Option<SecretKey>, IdentityError> {
    let path = state_dir.join(file);
    read_key_file(&path)?
        .map(|bytes| secret_key(&path, &master.open(&path, file, bytes)?))
        .transpose()
}

/// The key `bytes`, read from `path` and opened: 32 bytes, or
/// [`IdentityError::Malformed`].
pub fn secret_key(path: &Path, bytes: &[u8]) -> Result<SecretKey, IdentityError> {
    let secret: zeroize::Zeroizing<[u8; 32]> =
        zeroize::Zeroizing::new(bytes.try_into().map_err(|_| IdentityError::Malformed {
            path: path.to_owned(),
            len: bytes.len(),
        })?);
    Ok(SecretKey::from_bytes(&secret))
}

/// The server id in `state_dir` ([`ServerId`]), made (with mode `0600`)
/// if there is none yet. It is apart from the key, so a new key keeps it.
/// A file that exists but cannot be used is fatal, as the key's is: a new
/// id would leave every app passkey behind. It is no secret (it goes
/// wherever the passkeys sync), but it is written as privately as the key.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn load_or_create_server_id(state_dir: &Path) -> Result<ServerId, IdentityError> {
    sweep_partials(state_dir);
    let path = state_dir.join(SERVER_ID_FILE);
    match fs::read_to_string(&path) {
        // A newline is what an editor or `echo` leaves.
        Ok(text) => ServerId::parse(text.trim_end_matches('\n'))
            .map_err(|source| IdentityError::MalformedServerId { path, source }),
        Err(e) if e.kind() == ErrorKind::NotFound => create_server_id(state_dir, &path),
        Err(source) => Err(IdentityError::Read { path, source }),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn create_server_id(state_dir: &Path, path: &Path) -> Result<ServerId, IdentityError> {
    let failed = |source| IdentityError::Create {
        path: path.to_owned(),
        source,
    };
    crate::files::make_private_dir(state_dir).map_err(failed)?;
    let mut bytes = [0; SERVER_ID_BYTES];
    crate::files::fill_random(&mut bytes).map_err(|e| failed(e.into()))?;
    let id = ServerId::from_bytes(bytes);
    // If another process made one in the meantime, fail rather than
    // overwrite it.
    write_new(path, id.as_str().as_bytes()).map_err(failed)?;
    tracing::info!(path = %path.display(), server_id = %id, "created the server id");
    Ok(id)
}

/// `key` written as `state_dir`'s `file`, wrapped under the master key
/// (from `keys`, made if there is none yet): a new file, mode 0600, never
/// over anything there. How the server and `identity restore` write a
/// key.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn write_key(
    state_dir: &Path,
    file: &str,
    key: &SecretKey,
    keys: &Keyring,
) -> Result<(), IdentityError> {
    let path = state_dir.join(file);
    let master = keys.key_or_create(state_dir)?;
    let plain = zeroize::Zeroizing::new(key.to_bytes());
    master
        .wrap(file, plain.as_ref())
        .map_err(std::io::Error::from)
        .and_then(|wrapped| write_new(&path, &wrapped))
        .map_err(|source| IdentityError::Create { path, source })
}

/// `bytes` written to `path`, a new file (mode 0600, never over anything
/// there), and synced, its directory too: how every key file and server
/// id is written. A new name not yet on disk could be lost to a power cut
/// after the server has served with it.
pub fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_new_with(path, |file| file.write_all(bytes))
}

/// [`write_new`], the file's contents written by `write`: whole and
/// synced under a name beside it, then put into place without writing over a file there ([`place_new`]),
/// which fails as creating it would if `path` is there. Whoever finds `path` reads
/// all of it: a write that fails part way, the disk full, leaves nothing
/// there to be taken for a key at the next start.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by write_new, which blocks by design"
)]
fn write_new_with(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let partial = partial_beside(path)?;
    let mut file = crate::files::create_private(&partial)?;
    let linked = write(&mut file)
        .and_then(|()| file.sync_all())
        .and_then(|()| place_new(&partial, path, Placing::ALL));
    let _ = fs::remove_file(&partial);
    linked?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => crate::files::sync_dir(dir),
        _ => Ok(()),
    }
}

/// The ways `from` may be put under the name `to`, none of which writes
/// over a file there.
#[derive(Clone, Copy)]
struct Placing {
    /// `renameat2` with `RENAME_NOREPLACE`, where the kernel and the
    /// filesystem have it.
    rename_noreplace: bool,
    /// A hard link, where the filesystem has them.
    link: bool,
}

impl Placing {
    const ALL: Self = Self {
        rename_noreplace: true,
        link: true,
    };
}

/// `from` given the name `to`, failing with `AlreadyExists` if `to` is
/// taken: by `renameat2` where there is one, else a hard link (after
/// which `from` stays for the caller to remove), else a rename after a
/// check that `to` is free, which a file made in between can beat.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by write_new_with, which blocks by design"
)]
fn place_new(from: &Path, to: &Path, placing: Placing) -> std::io::Result<()> {
    if placing.rename_noreplace {
        match rename_noreplace(from, to) {
            Err(e) if e.kind() == ErrorKind::Unsupported => {}
            done => return done,
        }
    }
    if placing.link {
        match fs::hard_link(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(e),
            // The filesystem has no hard links, or not here.
            Err(_) => {}
        }
    }
    match fs::symlink_metadata(to) {
        Ok(_) => Err(ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(from, to),
        Err(e) => Err(e),
    }
}

/// `from` renamed to `to` unless `to` exists; `Unsupported` where the
/// system cannot do that atomically.
#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cstr = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(ErrorKind::InvalidInput))
    };
    let (from, to) = (cstr(from)?, cstr(to)?);
    // SAFETY: both are NUL-terminated strings that outlive the call.
    let done = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if done == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP) => Err(ErrorKind::Unsupported.into()),
        _ => Err(e),
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_noreplace(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

/// The partial file a new `path` is written to before it takes its
/// name: `.<name>.<hex>.new` beside it, as [`sweep_partials`] finds it.
fn partial_beside(path: &Path) -> std::io::Result<PathBuf> {
    let suffix = crate::files::random_hex(8)?;
    Ok(crate::files::sibling(path, |name| {
        format!(".{name}.{suffix}.new")
    }))
}

/// Remove the files a cut left in `dir`: the hidden `.<name>.<hex>.new`
/// that [`write_new_with`] and [`replace_keeping`] write beside a file
/// before it takes its name. Run at start, when none is being written.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by load_or_create_at and load_or_create_server_id, which block by design"
)]
fn sweep_partials(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_partial = name
            .strip_prefix('.')
            .and_then(|rest| rest.strip_suffix(".new"))
            .and_then(|rest| rest.rsplit_once('.'))
            .is_some_and(|(_, hex)| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_partial && entry.file_type().is_ok_and(|t| t.is_file()) {
            tracing::info!(file = name, "removing a file a cut left");
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `bytes` written to the new partial file `path` and synced, for
/// [`replace_keeping`] to link into place.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by replace_keeping, which blocks by design"
)]
fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = crate::files::create_private(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// `bytes` in place as `path`, which holds something else, that kept as
/// `kept` (or a name beside it no one has): the new file written whole
/// and synced under another name, the old one linked to its new name,
/// then the new one renamed over it and the directory synced. At no
/// point is `path` missing, so a cut leaves the old file there, or the
/// new one. Where the old one was kept.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn replace_keeping(path: &Path, bytes: &[u8], kept: PathBuf) -> std::io::Result<PathBuf> {
    let partial = partial_beside(path)?;
    let replaced = (|| {
        write_new_file(&partial, bytes)?;
        let kept = link_beside(path, kept)?;
        fs::rename(&partial, path)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            crate::files::sync_dir(dir)?;
        }
        Ok(kept)
    })();
    if replaced.is_err() {
        let _ = fs::remove_file(&partial);
    }
    replaced
}

/// A second name for `path`: `kept`, or, if that is taken, a name beside
/// it no one has; never over a file there, as a rename would be.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by replace_keeping, which blocks by design"
)]
fn link_beside(path: &Path, mut kept: PathBuf) -> std::io::Result<PathBuf> {
    loop {
        match fs::hard_link(path, &kept) {
            Ok(()) => return Ok(kept),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let mut name = kept.into_os_string();
                name.push(format!("-{}", crate::files::random_hex(4)?));
                kept = name.into();
            }
            Err(e) => return Err(e),
        }
    }
}

/// The server id in `state_dir` as its file says it, trimmed, never
/// parsed or made: what a backup's manifest and `identity phrase` show.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn read_server_id_text(state_dir: &Path) -> Option<String> {
    fs::read_to_string(state_dir.join(SERVER_ID_FILE))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// The fingerprint a person compares with a client's before it pins this
/// key (P1-21).
pub fn fingerprint(key: &SecretKey) -> String {
    spoolframe_protocol::fingerprint::fingerprint(key.public().as_bytes())
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn create(
    state_dir: &Path,
    path: &Path,
    file: &str,
    keys: &Keyring,
) -> Result<SecretKey, IdentityError> {
    crate::files::make_private_dir(state_dir).map_err(|source| IdentityError::Create {
        path: path.to_owned(),
        source,
    })?;
    let key = SecretKey::generate();
    // If another process made the key in the meantime, fail rather than
    // overwrite it.
    write_key(state_dir, file, &key, keys)?;
    tracing::info!(path = %path.display(), endpoint_id = %key.public(), "created the server key");
    Ok(key)
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// A key goes to the wire's form and back; bytes that are not a
    /// point on the curve do not make an iroh id.
    #[test]
    fn an_endpoint_key_is_the_iroh_id_s_bytes() {
        let id = SecretKey::generate().public();
        let key = endpoint_key(&id);
        assert_eq!(key.to_string(), id.to_string());
        assert_eq!(endpoint_id(&key).unwrap(), id);
        // y = 2 has no x on the curve: 64 hex digits, and no key.
        let mut off = [0u8; 32];
        off[0] = 2;
        assert!(endpoint_id(&EndpointKey::from_bytes(off)).is_err());
    }

    /// A directory of the test's own, removed when dropped, and a state
    /// directory in it, not made yet.
    async fn state_dir(test: &str) -> (spoolframe_test_dir::TestDir, PathBuf) {
        let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-identity-{test}")).await;
        let dir = tmp.as_ref().join("state");
        (tmp, dir)
    }

    #[tokio::test]
    async fn a_new_key_is_created_private() {
        let (_tmp, dir) = state_dir("create").await;
        load_or_create(&dir, &Keyring::default()).unwrap();
        let mode = fs::metadata(dir.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn the_same_key_is_loaded_again() {
        let (_tmp, dir) = state_dir("reload").await;
        let first = load_or_create(&dir, &Keyring::default()).unwrap();
        let second = load_or_create(&dir, &Keyring::default()).unwrap();
        assert_eq!(first.public(), second.public());
    }

    #[tokio::test]
    async fn an_unreadable_key_is_fatal_and_left_alone() {
        let (_tmp, dir) = state_dir("unreadable").await;
        load_or_create(&dir, &Keyring::default()).unwrap();
        let path = dir.join(KEY_FILE);
        let before = fs::read(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let result = load_or_create(&dir, &Keyring::default());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            matches!(result, Err(IdentityError::Read { .. })),
            "{result:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn a_key_of_the_wrong_size_is_fatal() {
        let (_tmp, dir) = state_dir("malformed").await;
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(KEY_FILE);
        fs::write(&path, b"short").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            load_or_create(&dir, &Keyring::default()),
            Err(IdentityError::Malformed { len: 5, .. })
        ));
    }

    #[tokio::test]
    async fn a_key_others_can_read_is_refused() {
        let (_tmp, dir) = state_dir("exposed").await;
        load_or_create(&dir, &Keyring::default()).unwrap();
        let path = dir.join(KEY_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_or_create(&dir, &Keyring::default()).unwrap_err();
        assert!(err.to_string().contains("chmod 600"), "{err}");
    }

    /// How a server older than RFC-013 (0.20) reads its key file, as its
    /// `identity::load` did: 32 bytes, or not a key and a fatal error.
    fn older_server_reads(bytes: &[u8]) -> Result<SecretKey, usize> {
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| bytes.len())?;
        Ok(SecretKey::from_bytes(&bytes))
    }

    /// RFC-013: the key is wrapped on disk under its old name, so an older
    /// server refuses it instead of finding no key and making another.
    #[tokio::test]
    async fn a_new_key_is_wrapped_and_an_older_server_refuses_it() {
        let (_tmp, dir) = state_dir("wrapped").await;
        let key = load_or_create(&dir, &Keyring::default()).unwrap();
        let on_disk = fs::read(dir.join(KEY_FILE)).unwrap();
        assert!(crate::sealing::is_wrapped(&on_disk));
        assert!(!on_disk.windows(32).any(|w| w == key.to_bytes()));
        assert_eq!(older_server_reads(&on_disk).err(), Some(on_disk.len()));
        assert_eq!(
            load_or_create(&dir, &Keyring::default()).unwrap().public(),
            key.public()
        );
    }

    /// An older server's key, 32 bytes in the clear, is still the key.
    #[tokio::test]
    async fn an_older_server_s_plain_key_is_read() {
        let (_tmp, dir) = state_dir("plain").await;
        fs::create_dir_all(&dir).unwrap();
        let key = SecretKey::from_bytes(&[3u8; 32]);
        write_new(&dir.join(KEY_FILE), &key.to_bytes()).unwrap();
        assert_eq!(
            load_or_create(&dir, &Keyring::default()).unwrap().public(),
            key.public()
        );
    }

    /// An older server's key that happens to start with the wrapped
    /// files' magic is still a key in the clear: 32 bytes is shorter than
    /// any wrapped file. It is read, and wrapped at the next start.
    #[tokio::test]
    async fn an_older_server_s_plain_key_that_starts_like_a_wrapped_file_is_read() {
        let (_tmp, dir) = state_dir("plain-magic").await;
        fs::create_dir_all(&dir).unwrap();
        let mut bytes = [5u8; 32];
        bytes[..4].copy_from_slice(b"\0SFW");
        bytes[4] = 1;
        let key = SecretKey::from_bytes(&bytes);
        write_new(&dir.join(KEY_FILE), &key.to_bytes()).unwrap();
        assert!(!crate::sealing::is_wrapped(&key.to_bytes()));
        assert_eq!(
            load_or_create(&dir, &Keyring::default()).unwrap().public(),
            key.public()
        );
        let master = crate::sealing::prepare(&dir, &crate::sealing::Delivery::Absent).unwrap();
        assert!(crate::sealing::is_wrapped(
            &fs::read(dir.join(KEY_FILE)).unwrap()
        ));
        assert_eq!(
            load_with(&dir, KEY_FILE, &master)
                .unwrap()
                .unwrap()
                .public(),
            key.public()
        );
    }

    /// The review of 0.21.2: a new key file whose write fails part way,
    /// the disk full, leaves nothing under its name. A partial key there
    /// was taken for the key at the next start, which then refused to
    /// run.
    #[tokio::test]
    async fn a_new_file_whose_write_fails_leaves_nothing_under_its_name() {
        let (_tmp, dir) = state_dir("partial").await;
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(KEY_FILE);
        let failed = write_new_with(&path, |file| {
            file.write_all(b"half a k")?;
            Err(std::io::Error::other("no space left"))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// The second review of 0.21.2: a filesystem without hard links still
    /// takes a new key file, and a name taken is still never written over.
    #[tokio::test]
    async fn a_new_file_is_placed_without_hard_links_and_never_over_a_file() {
        let (_tmp, dir) = state_dir("no-links").await;
        fs::create_dir_all(&dir).unwrap();
        let nothing = Placing {
            rename_noreplace: false,
            link: false,
        };
        let (from, to) = (dir.join("from"), dir.join("to"));
        fs::write(&from, b"new").unwrap();
        place_new(&from, &to, nothing).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
        fs::write(&from, b"newer").unwrap();
        let taken = place_new(&from, &to, nothing).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"new");
        for placing in [
            Placing::ALL,
            Placing {
                rename_noreplace: false,
                link: true,
            },
        ] {
            let taken = place_new(&from, &to, placing).unwrap_err();
            assert_eq!(taken.kind(), ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&to).unwrap(), b"new");
        }
    }

    /// The second review of 0.21.2: what a cut left beside a key, the
    /// hidden file it was written under, is removed at start; a file that
    /// only looks like it is not.
    #[tokio::test]
    async fn the_files_a_cut_left_are_removed_at_start() {
        let (_tmp, dir) = state_dir("sweep").await;
        fs::create_dir_all(&dir).unwrap();
        let left = dir.join(".relay.key.0123456789abcdef.new");
        let other = dir.join(".notes.new");
        fs::write(&left, b"half").unwrap();
        fs::write(&other, b"mine").unwrap();
        load_or_create_at(&dir, RELAY_KEY_FILE, &Keyring::default()).unwrap();
        assert!(!left.exists());
        assert!(other.exists());
    }

    /// The old file kept under its new name, the new one in place, and
    /// nothing else left: a name taken already is never written over.
    #[tokio::test]
    async fn a_replaced_key_is_kept_beside_and_the_new_one_is_in_place() {
        let (_tmp, dir) = state_dir("replace").await;
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(KEY_FILE);
        write_new(&path, b"old").unwrap();
        let kept = dir.join("endpoint.key.replaced");
        fs::write(&kept, b"someone's").unwrap();
        let kept_as = replace_keeping(&path, b"new", kept.clone()).unwrap();
        assert_ne!(kept_as, kept);
        assert_eq!(fs::read(&kept).unwrap(), b"someone's");
        assert_eq!(fs::read(&kept_as).unwrap(), b"old");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            3,
            "no partial file left"
        );
    }

    /// A new file that cannot be written leaves the old one where it was,
    /// under its own name, and no second name for it.
    #[tokio::test]
    async fn a_replacement_that_fails_leaves_the_old_key_in_place() {
        let (_tmp, dir) = state_dir("replace-fails").await;
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(KEY_FILE);
        write_new(&path, b"old").unwrap();
        // The kept name's directory is missing: the link fails, after the
        // new file was written.
        let kept = dir.join("missing").join("endpoint.key.replaced");
        assert!(replace_keeping(&path, b"new", kept).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no partial file left"
        );
    }

    /// A state directory a server ran in, its key gone: no new key is
    /// made, and nothing else is written.
    #[tokio::test]
    async fn no_key_is_made_beside_a_database_with_users() {
        let (_tmp, dir) = state_dir("lost-users").await;
        fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir).await.unwrap();
        store
            .add_user("alice", None, "$argon2id$x", spoolframe_types::Role::Admin)
            .await
            .unwrap();
        store.close().await;
        let before: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let err = load_or_create(&dir, &Keyring::default()).unwrap_err();
        assert!(matches!(err, IdentityError::Lost { .. }), "{err:?}");
        let said = err.to_string();
        for way in [
            "spoolframe-server restore",
            "identity restore",
            "identity new --replace",
        ] {
            assert!(said.contains(way), "{said}");
        }
        assert!(!dir.join(KEY_FILE).exists());
        let after: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(after, before);
    }

    /// A server id with no key beside it is a server that ran.
    #[tokio::test]
    async fn no_key_is_made_beside_a_server_id() {
        let (_tmp, dir) = state_dir("lost-id").await;
        load_or_create_server_id(&dir).unwrap();
        assert!(matches!(
            load_or_create(&dir, &Keyring::default()),
            Err(IdentityError::Lost { .. })
        ));
        assert!(!dir.join(KEY_FILE).exists());
    }

    /// A database with no user yet (a first start cut off before setup)
    /// is a new server's: it is given a key.
    #[tokio::test]
    async fn a_key_is_made_beside_a_database_without_users() {
        let (_tmp, dir) = state_dir("lost-empty-db").await;
        fs::create_dir_all(&dir).unwrap();
        crate::store::Store::open(&dir).await.unwrap().close().await;
        load_or_create(&dir, &Keyring::default()).unwrap();
        assert!(dir.join(KEY_FILE).exists());
    }

    #[tokio::test]
    async fn a_new_server_id_is_created_private_and_kept() {
        let (_tmp, dir) = state_dir("server-id-create").await;
        let id = load_or_create_server_id(&dir).unwrap();
        let path = dir.join(SERVER_ID_FILE);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), id.as_str());
    }

    #[tokio::test]
    async fn the_same_server_id_is_loaded_again() {
        let (_tmp, dir) = state_dir("server-id-reload").await;
        let first = load_or_create_server_id(&dir).unwrap();
        assert_eq!(load_or_create_server_id(&dir).unwrap(), first);
    }

    /// Made at random: two servers do not share one.
    #[tokio::test]
    async fn another_server_has_another_id() {
        let (_one, one) = state_dir("server-id-one").await;
        let (_two, two) = state_dir("server-id-two").await;
        assert_ne!(
            load_or_create_server_id(&one).unwrap(),
            load_or_create_server_id(&two).unwrap()
        );
    }

    /// One written by hand with a newline is read as itself.
    #[tokio::test]
    async fn a_server_id_with_a_newline_is_read() {
        let (_tmp, dir) = state_dir("server-id-newline").await;
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SERVER_ID_FILE), "mzxw6ytbojtg633c\n").unwrap();
        assert_eq!(
            load_or_create_server_id(&dir).unwrap().as_str(),
            "mzxw6ytbojtg633c"
        );
    }

    /// A new id would leave every app passkey behind: one that cannot be
    /// read is fatal, and stays as it is.
    #[tokio::test]
    async fn a_server_id_that_is_not_one_is_fatal_and_left_alone() {
        let (_tmp, dir) = state_dir("server-id-malformed").await;
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SERVER_ID_FILE);
        fs::write(&path, "Not-An-Id").unwrap();
        let err = load_or_create_server_id(&dir).unwrap_err();
        assert!(
            matches!(err, IdentityError::MalformedServerId { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "Not-An-Id");
    }
}
