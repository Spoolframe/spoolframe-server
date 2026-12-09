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

use iroh::SecretKey;
use spoolframe_protocol::server_id::SERVER_ID_BYTES;
use spoolframe_protocol::{InvalidServerId, ServerId};

use crate::sealing::{Keyring, MasterKey};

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
/// is refused: [`crate::own_relay::refuse_server_state_dir`]).
pub const RELAY_KEY_FILE: &str = "relay.key";

/// The key in `state_dir`, made (with mode `0600`) if there is none yet,
/// and only in a state directory no server ran in ([`refuse_lost`]); the
/// master key that wraps it from `keys`.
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
pub fn load_or_create_at(
    state_dir: &Path,
    file: &str,
    keys: &Keyring,
) -> Result<SecretKey, IdentityError> {
    let path = state_dir.join(file);
    match read_key_file(&path)? {
        Some(bytes) => secret_key(&path, &keys.open(state_dir, &path, file, bytes)?),
        None => create(state_dir, &path, file, keys),
    }
}

/// The key file at `path` as it is on disk, `None` if there is none.
/// Like ssh: a key others can read may already be someone else's, and
/// serving with it would hide that.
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
pub(crate) fn secret_key(path: &Path, bytes: &[u8]) -> Result<SecretKey, IdentityError> {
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
pub fn load_or_create_server_id(state_dir: &Path) -> Result<ServerId, IdentityError> {
    let path = state_dir.join(SERVER_ID_FILE);
    match fs::read_to_string(&path) {
        // A newline is what an editor or `echo` leaves.
        Ok(text) => ServerId::parse(text.trim_end_matches('\n'))
            .map_err(|source| IdentityError::MalformedServerId { path, source }),
        Err(e) if e.kind() == ErrorKind::NotFound => create_server_id(state_dir, &path),
        Err(source) => Err(IdentityError::Read { path, source }),
    }
}

fn create_server_id(state_dir: &Path, path: &Path) -> Result<ServerId, IdentityError> {
    let failed = |source| IdentityError::Create {
        path: path.to_owned(),
        source,
    };
    crate::files::make_private_dir(state_dir).map_err(failed)?;
    let mut bytes = [0; SERVER_ID_BYTES];
    getrandom::fill(&mut bytes).expect("the OS gives random bytes");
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
pub fn write_key(
    state_dir: &Path,
    file: &str,
    key: &SecretKey,
    keys: &Keyring,
) -> Result<(), IdentityError> {
    let path = state_dir.join(file);
    let master = keys.key_or_create(state_dir)?;
    let plain = zeroize::Zeroizing::new(key.to_bytes());
    write_new(&path, &master.wrap(file, plain.as_ref()))
        .map_err(|source| IdentityError::Create { path, source })
}

/// `bytes` written to `path`, a new file (mode 0600, never over anything
/// there), and synced, its directory too: how every key file and server
/// id is written. A new name not yet on disk could be lost to a power cut
/// after the server has served with it.
pub fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_new_file(path, bytes)?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => crate::files::sync_dir(dir),
        _ => Ok(()),
    }
}

/// [`write_new`] but for its directory's sync: a partial file, renamed
/// or linked into place after, and the directory synced then.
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
pub fn replace_keeping(path: &Path, bytes: &[u8], kept: PathBuf) -> std::io::Result<PathBuf> {
    let partial =
        crate::files::sibling(path, |name| format!(".{name}.{}.new", crate::random_hex(8)));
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
fn link_beside(path: &Path, mut kept: PathBuf) -> std::io::Result<PathBuf> {
    loop {
        match fs::hard_link(path, &kept) {
            Ok(()) => return Ok(kept),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let mut name = kept.into_os_string();
                name.push(format!("-{}", crate::random_hex(4)));
                kept = name.into();
            }
            Err(e) => return Err(e),
        }
    }
}

/// The server id in `state_dir` as its file says it, trimmed, never
/// parsed or made: what a backup's manifest and `identity phrase` show.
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
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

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
