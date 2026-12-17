//! The server's secrets, wrapped at rest (RFC-013).
//!
//! One master key wraps every secret the server keeps in its state
//! directory with AES-256-GCM-SIV: the identity key (`endpoint.key`), the
//! own relay's key (`relay.key`) and each token under `secrets/`. Each
//! wrapped file is `\0SFW`, a version byte, a random nonce and the
//! ciphertext with its tag; what the file is (its label) is the
//! associated data, so a wrapped identity key does not open as a token.
//!
//! The master key is kept one of two ways:
//!
//! - **plain**, as `master.key` in the state directory, mode 0600: with
//!   `secrets.sealing = off`, without systemd, and under `auto` until the
//!   server's key has been saved (RFC-012). The same protection as the
//!   plain files before RFC-013.
//! - **sealed** by `systemd-creds` to the TPM2, or to the host key, as
//!   `/etc/credstore.encrypted/spoolframe-master-key`, outside the state
//!   directory, and given to the server by systemd's
//!   `LoadCredentialEncrypted=` in `/run/credentials`. Sealing is
//!   [`seal`]'s, run as root before the server starts.
//!
//! A plain `master.key` always wins over a sealed one: it is the newer of
//! the two, made by a restore or by turning sealing off, and the next
//! [`seal`] seals it in place of the old.
//!
//! The wrapped identity key keeps the name `endpoint.key`: a server older
//! than RFC-013 expects exactly 32 bytes there, so it refuses to start on
//! a wrapped one instead of finding no key and making a new identity.
//!
//! A server that finds wrapped secrets and no master key never makes a new
//! one, and so never a new identity: it stops, and says that a backup
//! brings everything back and the recovery phrase the identity alone.

pub mod seal;
pub mod sealer;

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use zeroize::Zeroizing;

use crate::identity::{KEY_FILE, RELAY_KEY_FILE};

/// The plain master key's file in the state directory.
pub const MASTER_KEY_FILE: &str = "master.key";

/// What marks a state directory as its master key's: nothing, wrapped
/// under it ([`mark_own`]). No secret: only the key opens it, and only
/// that says the key is this directory's.
pub const MASTER_CHECK_FILE: &str = "master.check";

/// What [`MASTER_CHECK_FILE`] is wrapped as.
const CHECK_LABEL: &str = "master-check";

/// The sealed master key's credential name: what `systemd-creds` embeds
/// in it, and the file name systemd gives the server in
/// `$CREDENTIALS_DIRECTORY`.
pub const CREDENTIAL_NAME: &str = "spoolframe-master-key";

/// Where the sealed master key is kept: systemd's own store of encrypted
/// credentials, which `LoadCredentialEncrypted=spoolframe-master-key`
/// searches without a path, and where a missing one is not fatal.
pub const CREDSTORE: &str = "/etc/credstore.encrypted";

/// The secrets directory, in the state directory.
pub const SECRETS_DIR: &str = "secrets";

/// What a token under `secrets/` is wrapped as. One label for all of
/// them: a secret is renamed when its user's id changes.
pub const SECRET_LABEL: &str = "secrets";

/// The sealed master key's usual place.
pub fn default_credential() -> PathBuf {
    Path::new(CREDSTORE).join(CREDENTIAL_NAME)
}

/// The start of a wrapped file. Text never starts with NUL, and a key
/// file in the clear is 32 bytes exactly.
const WRAP_MAGIC: &[u8; 4] = b"\0SFW";
const WRAP_VERSION: u8 = 1;
const WRAP_HEADER: usize = WRAP_MAGIC.len() + 1;
const TAG_LEN: usize = 16;

/// The start of a master key, plain or sealed.
const KEY_MAGIC: &[u8; 4] = b"SFMK";
const KEY_VERSION: u8 = 1;
const KEY_LEN: usize = 32;
const KEY_PAYLOAD_LEN: usize = KEY_MAGIC.len() + 2 + KEY_LEN;

/// `secrets.sealing` (RFC-013): how the master key is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sealing {
    /// Sealed to the TPM2 if there is one, else the host key, once the
    /// server's key has been saved; plain until then.
    #[default]
    Auto,
    /// Sealed to the host key, never the TPM.
    Host,
    /// A plain file, mode 0600.
    Off,
}

impl Sealing {
    pub const CHOICES: [&'static str; 3] = ["auto", "host", "off"];

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Self::Auto),
            "host" => Some(Self::Host),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Host => "host",
            Self::Off => "off",
        }
    }
}

/// What a master key was sealed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedWith {
    Tpm2,
    Host,
    /// Given by systemd, sealed by someone else's means.
    Other,
}

impl SealedWith {
    fn byte(self) -> u8 {
        match self {
            Self::Tpm2 => 1,
            Self::Host => 2,
            Self::Other => 3,
        }
    }

    fn from_byte(byte: u8) -> Option<Option<Self>> {
        match byte {
            0 => Some(None),
            1 => Some(Some(Self::Tpm2)),
            2 => Some(Some(Self::Host)),
            3 => Some(Some(Self::Other)),
            _ => None,
        }
    }
}

/// The master key: 32 bytes, zeroed when dropped, never logged.
#[derive(Clone)]
pub struct MasterKey {
    key: Zeroizing<[u8; KEY_LEN]>,
    /// What it was sealed to, when it came sealed.
    sealed: Option<SealedWith>,
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterKey")
            .field("sealed", &self.sealed)
            .finish_non_exhaustive()
    }
}

/// Why a wrapped file did not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnwrapError {
    /// Another key, another label, a changed byte, or no wrapped file.
    #[error("it does not open with this master key")]
    WrongKey,
    /// Wrapped by a newer server, in this format version.
    #[error("it is in a newer wrapped format ({0})")]
    NewerFormat(u8),
}

impl MasterKey {
    /// A new random master key.
    pub fn generate() -> Result<Self, crate::files::NoRandomness> {
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        crate::files::fill_random(key.as_mut())?;
        Ok(Self { key, sealed: None })
    }

    /// The same key, whatever it was sealed with.
    pub fn same_key(&self, other: &Self) -> bool {
        self.key[..] == other.key[..]
    }

    /// What it was sealed to, if it came sealed.
    pub fn sealed_with(&self) -> Option<SealedWith> {
        self.sealed
    }

    fn aead(&self) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM_SIV, &self.key[..]).expect("a 32-byte key"))
    }

    /// `plain` wrapped as the file `label` names. Refused without a
    /// fresh random nonce: AES-GCM-SIV under a repeated one shows which
    /// files hold the same bytes.
    pub fn wrap(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, crate::files::NoRandomness> {
        let mut nonce = [0u8; NONCE_LEN];
        crate::files::fill_random(&mut nonce)?;
        let mut out = Vec::with_capacity(WRAP_HEADER + NONCE_LEN + plain.len() + TAG_LEN);
        out.extend_from_slice(WRAP_MAGIC);
        out.push(WRAP_VERSION);
        out.extend_from_slice(&nonce);
        let mut sealed = Zeroizing::new(plain.to_vec());
        self.aead()
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad(label)),
                &mut *sealed,
            )
            .expect("AES-GCM-SIV seals any length a file has");
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// What [`Self::wrap`] wrapped as `label`: [`UnwrapError::WrongKey`]
    /// for another key, another label or a changed byte, and
    /// [`UnwrapError::NewerFormat`] for a format newer than this server's.
    pub fn unwrap(&self, label: &str, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, UnwrapError> {
        if !is_wrapped(wrapped) {
            return Err(UnwrapError::WrongKey);
        }
        match wrapped[WRAP_MAGIC.len()] {
            WRAP_VERSION => {}
            newer if newer > WRAP_VERSION => return Err(UnwrapError::NewerFormat(newer)),
            _ => return Err(UnwrapError::WrongKey),
        }
        if wrapped.len() < WRAP_HEADER + NONCE_LEN + TAG_LEN {
            return Err(UnwrapError::WrongKey);
        }
        let nonce: [u8; NONCE_LEN] = wrapped[WRAP_HEADER..WRAP_HEADER + NONCE_LEN]
            .try_into()
            .expect("NONCE_LEN bytes");
        let mut body = Zeroizing::new(wrapped[WRAP_HEADER + NONCE_LEN..].to_vec());
        let len = self
            .aead()
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad(label)),
                &mut body,
            )
            .map_err(|_| UnwrapError::WrongKey)?
            .len();
        body.truncate(len);
        Ok(body)
    }

    /// What the secret file `path` (wrapped as `label`) holds, `bytes`
    /// read from it: opened with this key if wrapped, as it is if not (an
    /// older server's, wrapped at the next start).
    pub fn open(
        &self,
        path: &Path,
        label: &str,
        bytes: Zeroizing<Vec<u8>>,
    ) -> Result<Zeroizing<Vec<u8>>, SealingError> {
        if !is_wrapped(&bytes) {
            return Ok(bytes);
        }
        self.unwrap(label, &bytes)
            .map_err(|e| SealingError::from_unwrap(path, e))
    }

    /// The key as its file or credential holds it, saying `sealed`.
    pub fn payload(&self, sealed: Option<SealedWith>) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(Vec::with_capacity(KEY_PAYLOAD_LEN));
        out.extend_from_slice(KEY_MAGIC);
        out.push(KEY_VERSION);
        out.push(sealed.map_or(0, SealedWith::byte));
        out.extend_from_slice(&self.key[..]);
        out
    }

    /// The key [`Self::payload`] wrote, or `None` for bytes that are not
    /// one.
    pub fn from_payload(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != KEY_PAYLOAD_LEN
            || &bytes[..KEY_MAGIC.len()] != KEY_MAGIC
            || bytes[KEY_MAGIC.len()] != KEY_VERSION
        {
            return None;
        }
        let sealed = SealedWith::from_byte(bytes[KEY_MAGIC.len() + 1])?;
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(&bytes[KEY_MAGIC.len() + 2..]);
        Some(Self { key, sealed })
    }
}

/// The associated data of a file wrapped as `label`: the header and the
/// label, so neither can be changed.
fn aad(label: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(WRAP_HEADER + label.len());
    aad.extend_from_slice(WRAP_MAGIC);
    aad.push(WRAP_VERSION);
    aad.extend_from_slice(label.as_bytes());
    aad
}

/// The shortest a wrapped file is: its header, nonce and tag, around
/// nothing. Longer than a key file in the clear (32 bytes), so a legacy
/// key that happens to start with the magic is never taken for one.
const MIN_WRAPPED: usize = WRAP_HEADER + NONCE_LEN + TAG_LEN;

/// Whether `bytes` are a wrapped file's.
pub fn is_wrapped(bytes: &[u8]) -> bool {
    bytes.len() >= MIN_WRAPPED && &bytes[..WRAP_MAGIC.len()] == WRAP_MAGIC
}

/// Why the server's secrets could not be opened, kept or sealed.
#[derive(Debug, thiserror::Error)]
pub enum SealingError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "cannot open the server's secrets in {state_dir}: {why}. A sealed master key opens \
         only on the machine (and TPM) it was sealed to. To get everything back, restore a \
         backup (`spoolframe-server restore`); the recovery phrase (`spoolframe-server \
         identity restore`) gives back the identity alone. No new identity was made"
    )]
    CannotUnseal { state_dir: PathBuf, why: String },
    #[error(
        "{path} does not open with this server's master key: it was wrapped under another \
         one. Restore a backup to get it back; no new identity was made"
    )]
    WrongKey { path: PathBuf },
    #[error(
        "{plain} does not open {identity}, and the sealed master key {credential} does: \
         nothing was changed. Move {plain} out of the state directory (keep it: it may open a \
         copy kept aside) and start again; the sealed one is then used"
    )]
    StalePlainKey {
        plain: PathBuf,
        identity: PathBuf,
        credential: PathBuf,
    },
    #[error(
        "{path} was written by a newer server (wrapped format {version}; this one reads up \
         to {ours}): start that version again, or a newer one; no new identity was made"
    )]
    NewerFormat {
        path: PathBuf,
        version: u8,
        ours: u8,
    },
    #[error("{path} is not a Spoolframe master key")]
    NotAKey { path: PathBuf },
    #[error(
        "the sealed master key {credential} opens nothing in {state_dir}: it is another state \
         directory's, or one whose state is gone. Nothing was changed. Give each server a \
         credential of its own (--credential), or, if its state is gone for good, move it away \
         (keep it) and run this again"
    )]
    ForeignCredential {
        credential: PathBuf,
        state_dir: PathBuf,
    },
    #[error(
        "{path} is readable by others (mode {mode:o}); run `chmod {want:o} {path}`: a secret \
         others can read may already be someone else's"
    )]
    Exposed { path: PathBuf, mode: u32, want: u32 },
    #[error("cannot seal the master key: {0}")]
    Seal(String),
    /// A key, a nonce or a file name could not be made.
    #[error(transparent)]
    NoRandomness(#[from] crate::files::NoRandomness),
}

impl SealingError {
    /// Why the wrapped file at `path` did not open: a format newer than
    /// this server's is said so, not taken for another key.
    pub fn from_unwrap(path: &Path, e: UnwrapError) -> Self {
        match e {
            UnwrapError::WrongKey => Self::WrongKey {
                path: path.to_owned(),
            },
            UnwrapError::NewerFormat(version) => Self::NewerFormat {
                path: path.to_owned(),
                version,
                ours: WRAP_VERSION,
            },
        }
    }
}

pub(super) fn at(path: &Path) -> impl FnOnce(io::Error) -> SealingError + '_ {
    move |source| SealingError::Io {
        path: path.to_owned(),
        source,
    }
}

/// What became of the sealed master key: what a command run from a shell
/// found as root ([`give_from`]) or as anyone else ([`look_for`]), or what
/// systemd gave the server ([`Delivery::from_credentials_directory`]).
#[derive(Debug, Clone)]
pub enum Delivery {
    /// There is none.
    Absent,
    /// Opened: the key.
    Opened(MasterKey),
    /// It is there, and does not open here (a cleared TPM, a lost host
    /// key), or cannot be read: why.
    DoesNotOpen { path: PathBuf, why: String },
    /// Not run as root: it is there, or whether it is cannot be known,
    /// and only root opens it.
    NotRoot { path: PathBuf },
}

impl Delivery {
    /// The key, when it opened.
    pub fn key(&self) -> Option<&MasterKey> {
        match self {
            Self::Opened(key) => Some(key),
            _ => None,
        }
    }

    /// What systemd gave this process in `$CREDENTIALS_DIRECTORY`
    /// (`LoadCredentialEncrypted=`, opened by systemd): the server's
    /// sealed master key, if it was given one.
    pub fn from_credentials_directory() -> Result<Self, SealingError> {
        let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") else {
            return Ok(Self::Absent);
        };
        let path = Path::new(&dir).join(CREDENTIAL_NAME);
        let Some(bytes) = read_private(&path, None)? else {
            return Ok(Self::Absent);
        };
        let mut key = MasterKey::from_payload(&bytes).ok_or(SealingError::NotAKey { path })?;
        key.sealed.get_or_insert(SealedWith::Other);
        Ok(Self::Opened(key))
    }
}

/// The sealed master key at `credential`, opened with `sealer`: `None` if
/// there is none, `Some(Err)` saying why it does not open (a cleared TPM,
/// a lost host key, not a master key). Root's, read as root: it is
/// outside the state directory, and passes through a pipe. One that says
/// nothing of how it was sealed was sealed by other means.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub(crate) fn read_credential(
    credential: &Path,
    sealer: &dyn sealer::Sealer,
) -> Result<Option<Result<MasterKey, String>>, SealingError> {
    let bytes = match fs::read(credential) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(at(credential)(e)),
    };
    Ok(Some(match sealer.unseal(&bytes) {
        Ok(payload) => match MasterKey::from_payload(&payload) {
            Some(mut key) => {
                key.sealed.get_or_insert(SealedWith::Other);
                Ok(key)
            }
            None => Err("it is not a Spoolframe master key".to_owned()),
        },
        Err(e) => Err(e.to_string()),
    }))
}

/// The sealed master key at `credential`, opened with `sealer` if it is
/// there: what the CLI does as root, before it acts as the state
/// directory's owner, so a command run from a shell can open what the
/// server is given by systemd. One that does not open is said, and is
/// fatal only to a command that would otherwise set aside what it opens:
/// a plain key may be there.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn give_from(credential: &Path, sealer: &dyn sealer::Sealer) -> Delivery {
    let failed = |why: String| {
        tracing::warn!(path = %credential.display(), "cannot open the sealed master key: {why}");
        Delivery::DoesNotOpen {
            path: credential.to_owned(),
            why,
        }
    };
    match read_credential(credential, sealer) {
        Ok(None) => Delivery::Absent,
        Ok(Some(Ok(key))) => Delivery::Opened(key),
        Ok(Some(Err(why))) => failed(why),
        Err(SealingError::Io { source, .. }) => failed(source.to_string()),
        Err(e) => failed(e.to_string()),
    }
}

/// Whether a sealed master key is at `credential`, for a command not run
/// as root, which cannot open it: [`Delivery::Absent`] only when it is
/// known not to be there.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn look_for(credential: &Path) -> Delivery {
    match fs::symlink_metadata(credential) {
        Err(e) if e.kind() == ErrorKind::NotFound => Delivery::Absent,
        _ => Delivery::NotRoot {
            path: credential.to_owned(),
        },
    }
}

/// Where a reader of the secrets gets the master key: the one it was
/// given (the running server's, found once at start), or looked for in
/// the state directory each time, with what became of the sealed one.
#[derive(Debug, Clone)]
pub enum Keyring {
    Known(Arc<MasterKey>),
    Find(Delivery),
}

impl Default for Keyring {
    /// The plain master key alone: no sealed one was given.
    fn default() -> Self {
        Self::Find(Delivery::Absent)
    }
}

impl Keyring {
    /// The master key of `state_dir`, if there is one.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn find(&self, state_dir: &Path) -> Result<Option<MasterKey>, SealingError> {
        match self {
            Self::Known(key) => Ok(Some(MasterKey::clone(key))),
            Self::Find(delivery) => find(state_dir, delivery),
        }
    }

    /// The master key of `state_dir`, or why there is none.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn key(&self, state_dir: &Path) -> Result<MasterKey, SealingError> {
        match self {
            Self::Known(key) => Ok(MasterKey::clone(key)),
            Self::Find(delivery) => key(state_dir, delivery),
        }
    }

    /// The master key of `state_dir`, made if there is none and nothing
    /// is wrapped yet ([`key_or_create`]).
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn key_or_create(&self, state_dir: &Path) -> Result<MasterKey, SealingError> {
        match self {
            Self::Known(key) => Ok(MasterKey::clone(key)),
            Self::Find(delivery) => key_or_create(state_dir, delivery),
        }
    }

    /// What the secret file `path` (wrapped as `label`) holds, `bytes`
    /// read from it: as it is if not wrapped, else opened with the master
    /// key, looked for only then.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn open(
        &self,
        state_dir: &Path,
        path: &Path,
        label: &str,
        bytes: Zeroizing<Vec<u8>>,
    ) -> Result<Zeroizing<Vec<u8>>, SealingError> {
        if !is_wrapped(&bytes) {
            return Ok(bytes);
        }
        self.key(state_dir)?.open(path, label, bytes)
    }
}

/// `path` read whole ([`crate::files::read_private`]), `None` if it is not
/// there; with `want_mode`, refused when others may read it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn read_private(
    path: &Path,
    want_mode: Option<u32>,
) -> Result<Option<Zeroizing<Vec<u8>>>, SealingError> {
    crate::files::read_private(path, want_mode).map_err(|e| match crate::files::Exposed::of(&e) {
        Some(crate::files::Exposed { mode, want }) => SealingError::Exposed {
            path: path.to_owned(),
            mode,
            want,
        },
        None => at(path)(e),
    })
}

/// Refuse `path`, a file or directory, if others have a mode bit on it:
/// nothing there is fine.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn refuse_exposed(path: &Path, want: u32) -> Result<(), SealingError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(SealingError::Exposed {
                    path: path.to_owned(),
                    mode,
                    want,
                });
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(at(path)(e)),
    }
}

/// The plain master key in `state_dir`, if there is one.
pub fn plain(state_dir: &Path) -> Result<Option<MasterKey>, SealingError> {
    let path = state_dir.join(MASTER_KEY_FILE);
    let Some(bytes) = read_private(&path, Some(0o600))? else {
        return Ok(None);
    };
    let mut key = MasterKey::from_payload(&bytes).ok_or(SealingError::NotAKey { path })?;
    // A plain file says nothing about sealing.
    key.sealed = None;
    Ok(Some(key))
}

/// The master key of `state_dir`, if there is one: the plain one there,
/// else the sealed one `delivery` opened.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn find(state_dir: &Path, delivery: &Delivery) -> Result<Option<MasterKey>, SealingError> {
    match plain(state_dir)? {
        Some(key) => Ok(Some(key)),
        None => Ok(delivery.key().cloned()),
    }
}

/// The master key of `state_dir`: [`find`]'s, or why there is none.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn key(state_dir: &Path, delivery: &Delivery) -> Result<MasterKey, SealingError> {
    find(state_dir, delivery)?.ok_or_else(|| no_key(state_dir, delivery))
}

/// Why `state_dir` has no master key, given what became of the sealed one.
fn no_key(state_dir: &Path, delivery: &Delivery) -> SealingError {
    let sealed = match delivery {
        Delivery::Absent | Delivery::Opened(_) => format!(
            "no sealed master key was given (run as root, the command opens {}; the server is \
             given it by systemd)",
            default_credential().display()
        ),
        Delivery::DoesNotOpen { path, why } => format!(
            "the sealed master key {} does not open here ({why})",
            path.display()
        ),
        Delivery::NotRoot { path } => format!(
            "only root opens the sealed master key {}: run this as root (sudo)",
            path.display()
        ),
    };
    SealingError::CannotUnseal {
        state_dir: state_dir.to_owned(),
        why: format!("there is no {MASTER_KEY_FILE} there, and {sealed}"),
    }
}

/// The master key of `state_dir`, made (plain, mode 0600) if there is
/// none and nothing there is wrapped yet. Wrapped files and no key is
/// [`SealingError::CannotUnseal`]: a new key would open none of them.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn key_or_create(state_dir: &Path, delivery: &Delivery) -> Result<MasterKey, SealingError> {
    if let Some(key) = find(state_dir, delivery)? {
        return Ok(key);
    }
    match new_key(state_dir) {
        // Made by another process meanwhile: that one is the key.
        Err(SealingError::Io { source, .. }) if source.kind() == ErrorKind::AlreadyExists => {
            key(state_dir, delivery)
        }
        made => made,
    }
}

/// A new master key for `state_dir`, which has none, written plain: never
/// when something there is wrapped already, which it would not open.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn new_key(state_dir: &Path) -> Result<MasterKey, SealingError> {
    if let Some(wrapped) = any_wrapped(state_dir)? {
        return Err(SealingError::CannotUnseal {
            state_dir: state_dir.to_owned(),
            why: format!(
                "{} is wrapped, and no master key is here to open it",
                wrapped.display()
            ),
        });
    }
    let made = MasterKey::generate()?;
    write_plain(state_dir, &made)?;
    Ok(made)
}

/// `key` written as `state_dir`'s plain master key: a new file, mode
/// 0600, never over one there. Written whole under another name and
/// linked into place, so whoever finds it there reads all of it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn write_plain(state_dir: &Path, key: &MasterKey) -> Result<(), SealingError> {
    crate::files::make_private_dir(state_dir).map_err(at(state_dir))?;
    let path = state_dir.join(MASTER_KEY_FILE);
    let partial = state_dir.join(format!(
        ".{MASTER_KEY_FILE}.{}.new",
        crate::files::random_hex(8)?
    ));
    let linked = crate::identity::write_new(&partial, &key.payload(None))
        .and_then(|()| fs::hard_link(&partial, &path));
    let _ = fs::remove_file(&partial);
    linked.map_err(at(&path))?;
    // The new name on disk before anything relies on it: `secrets seal`
    // removes a sealed key once this one is here.
    crate::files::sync_dir(state_dir).map_err(at(state_dir))?;
    tracing::info!(path = %path.display(), "made the master key that wraps the server's secrets");
    Ok(())
}

/// The files of `state_dir` that hold a secret, wrapped or not, with what
/// each is wrapped as: the two keys, and each token under `secrets/`.
/// Only regular files with plain names: a secret's partial write is
/// `.<name>…`.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn secret_files(state_dir: &Path) -> Result<Vec<(PathBuf, &'static str)>, SealingError> {
    let mut files = Vec::new();
    for name in [KEY_FILE, RELAY_KEY_FILE] {
        let path = state_dir.join(name);
        if crate::files::regular_file(&path).map_err(at(&path))? {
            files.push((path, name));
        }
    }
    let dir = state_dir.join(SECRETS_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(at(&dir)(e)),
    };
    let mut secrets = Vec::new();
    for entry in entries {
        let entry = entry.map_err(at(&dir))?;
        let plain_name = entry
            .file_name()
            .to_str()
            .is_some_and(|n| !n.is_empty() && !n.starts_with('.'));
        if plain_name && crate::files::regular_file(&entry.path()).map_err(at(&dir))? {
            secrets.push((entry.path(), SECRET_LABEL));
        }
    }
    secrets.sort();
    files.extend(secrets);
    Ok(files)
}

/// What the file at `path` in a state directory is wrapped as, if it is a
/// secret ([`secret_files`]): known from where it is alone, so one listed
/// once is never read without its label.
pub fn label_of(path: &str) -> Option<&'static str> {
    match path {
        KEY_FILE => Some(KEY_FILE),
        RELAY_KEY_FILE => Some(RELAY_KEY_FILE),
        _ => path
            .strip_prefix(SECRETS_DIR)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|name| !name.is_empty() && !name.starts_with('.') && !name.contains('/'))
            .map(|_| SECRET_LABEL),
    }
}

/// Whether the secret file `path` is wrapped: no more of it is read than
/// [`is_wrapped`] needs.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn wrapped(path: &Path) -> Result<bool, SealingError> {
    use std::io::Read as _;
    // The read blocks as the open does.
    let file = crate::files::open_private(path, None)
        .map_err(at(path))?
        .ok_or_else(|| at(path)(io::Error::from(ErrorKind::NotFound)))?;
    let mut header = Vec::with_capacity(MIN_WRAPPED);
    file.take(MIN_WRAPPED as u64)
        .read_to_end(&mut header)
        .map_err(at(path))?;
    Ok(is_wrapped(&header))
}

/// The wrapped files in `state_dir`, as [`secret_files`] lists them.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn wrapped_files(state_dir: &Path) -> Result<Vec<PathBuf>, SealingError> {
    let mut found = Vec::new();
    for (path, _) in secret_files(state_dir)? {
        if wrapped(&path)? {
            found.push(path);
        }
    }
    Ok(found)
}

/// The first wrapped file in `state_dir`, if any is: [`wrapped_files`]'
/// first, without reading the rest.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn any_wrapped(state_dir: &Path) -> Result<Option<PathBuf>, SealingError> {
    for (path, _) in secret_files(state_dir)? {
        if wrapped(&path)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Whether `key` is `state_dir`'s master key: it opens the mark
/// [`mark_own`] left, or the first wrapped secret there. A key that opens
/// nothing there is some other state directory's.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn opens_here(state_dir: &Path, key: &MasterKey) -> Result<bool, SealingError> {
    let check = state_dir.join(MASTER_CHECK_FILE);
    if let Some(bytes) = read_private(&check, None)?
        && key.unwrap(CHECK_LABEL, &bytes).is_ok()
    {
        return Ok(true);
    }
    for (path, label) in secret_files(state_dir)? {
        let bytes = read_secret(&path)?;
        if is_wrapped(&bytes) {
            return Ok(key.unwrap(label, &bytes).is_ok());
        }
    }
    Ok(false)
}

/// Mark `state_dir` as `key`'s ([`MASTER_CHECK_FILE`]), unless it is
/// already: on disk before the key is sealed, so a key sealed before
/// anything is wrapped under it is still known as this directory's.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn mark_own(state_dir: &Path, key: &MasterKey) -> Result<(), SealingError> {
    let check = state_dir.join(MASTER_CHECK_FILE);
    if let Some(bytes) = read_private(&check, None)?
        && key.unwrap(CHECK_LABEL, &bytes).is_ok()
    {
        return Ok(());
    }
    let wrapped = key.wrap(CHECK_LABEL, b"")?;
    crate::files::replace_private(&check, &wrapped).map_err(at(&check))
}

/// The secret file `path` as it is on disk: one listed by
/// [`secret_files`], so not being there is an error.
pub(super) fn read_secret(path: &Path) -> Result<Zeroizing<Vec<u8>>, SealingError> {
    read_private(path, None)?.ok_or_else(|| at(path)(io::Error::from(ErrorKind::NotFound)))
}

/// Remove `state_dir`'s plain master key, now `replacement` holds it
/// sealed: only when it is the same key, so the one key that opens the
/// secrets is never what goes. One that is not is kept, and said.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn retire_plain(state_dir: &Path, replacement: &MasterKey) -> Result<(), SealingError> {
    let path = state_dir.join(MASTER_KEY_FILE);
    match plain(state_dir)? {
        None => return Ok(()),
        Some(plain) if plain.same_key(replacement) => {}
        Some(_) => {
            return Err(SealingError::Seal(format!(
                "{} is not the master key that replaces it: it is kept",
                path.display()
            )));
        }
    }
    fs::remove_file(&path).map_err(at(&path))?;
    crate::files::sync_dir(state_dir).map_err(at(state_dir))
}

/// Wrap with `key` every secret file in `state_dir` still in the clear:
/// what a server older than RFC-013 wrote, or a restore put back. Says
/// which.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn wrap_plain(state_dir: &Path, key: &MasterKey) -> Result<Vec<PathBuf>, SealingError> {
    let mut wrapped = Vec::new();
    for (path, label) in secret_files(state_dir)? {
        let bytes = read_secret(&path)?;
        if is_wrapped(&bytes) {
            continue;
        }
        // A key file is 32 bytes: one that is not is left for the
        // identity's own error.
        if label != SECRET_LABEL && bytes.len() != KEY_LEN {
            continue;
        }
        let wrapped_bytes = key.wrap(label, &bytes)?;
        crate::files::replace_private_unsynced(&path, &wrapped_bytes).map_err(at(&path))?;
        wrapped.push(path);
    }
    // Each directory a file was renamed in, synced once.
    let mut dirs: Vec<&Path> = wrapped.iter().filter_map(|path| path.parent()).collect();
    dirs.dedup();
    for dir in dirs {
        crate::files::sync_dir(dir).map_err(at(dir))?;
    }
    Ok(wrapped)
}

/// The secrets a restore opened in the clear into `dir`, wrapped under a
/// new master key kept beside them as its plain `master.key`: a backup
/// never holds the old one, which opens nothing on another machine.
/// Where sealing is on, the next start seals the new one ([`seal`]).
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn wrap_under_new_key(dir: &Path) -> Result<MasterKey, SealingError> {
    let key = MasterKey::generate()?;
    write_plain(dir, &key)?;
    wrap_plain(dir, &key)?;
    Ok(key)
}

/// Refuse a secret others may read: the two keys, the plain master key
/// and each token file (mode 0600), and the secrets directory (0700).
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn check_permissions(state_dir: &Path) -> Result<(), SealingError> {
    refuse_exposed(&state_dir.join(SECRETS_DIR), 0o700)?;
    refuse_exposed(&state_dir.join(MASTER_KEY_FILE), 0o600)?;
    for (path, _) in secret_files(state_dir)? {
        refuse_exposed(&path, 0o600)?;
    }
    Ok(())
}

/// Ready `state_dir`'s secrets for a server or relay about to start
/// there, with its state lock held: refuse any others may read, find the
/// master key (made plain on a first start, never when something is
/// wrapped already), check that it opens the identity key, and wrap
/// whatever is still in the clear. The key, which says whether it came
/// sealed.
pub fn prepare(state_dir: &Path, delivery: &Delivery) -> Result<MasterKey, SealingError> {
    prepare_given(state_dir, delivery.key().cloned())
}

/// [`prepare`], given `delivered`: the sealed master key systemd gave
/// this process, if it did.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn prepare_given(
    state_dir: &Path,
    delivered: Option<MasterKey>,
) -> Result<MasterKey, SealingError> {
    check_permissions(state_dir)?;
    let plain = plain(state_dir)?;
    let key = match (plain, delivered) {
        (Some(plain), Some(sealed)) if plain.same_key(&sealed) => {
            // Sealed, and the plain one left behind: it goes now.
            retire_plain(state_dir, &sealed)?;
            tracing::info!(
                path = %state_dir.join(MASTER_KEY_FILE).display(),
                "removed the plain master key: the sealed one is the same"
            );
            sealed
        }
        (Some(plain), Some(_)) => {
            tracing::warn!(
                "the sealed master key is not the one in {}: that one, newer, is used, and \
                 the next `spoolframe-server secrets seal` seals it in place of the old",
                state_dir.join(MASTER_KEY_FILE).display()
            );
            plain
        }
        (Some(key), None) | (None, Some(key)) => key,
        // The state lock is held: nobody makes one meanwhile.
        (None, None) => new_key(state_dir)?,
    };
    // A key that does not open the identity is refused now, not at the
    // first connection: a new identity is never made in its place.
    // Anything else wrong with the identity is said as it loads.
    if let Err(crate::identity::IdentityError::Sealing(e)) =
        crate::identity::load_with(state_dir, KEY_FILE, &key)
    {
        return Err(e);
    }
    let wrapped = wrap_plain(state_dir, &key)?;
    if !wrapped.is_empty() {
        tracing::info!(
            files = wrapped.len(),
            "wrapped the server's secrets under its master key"
        );
    }
    Ok(key)
}

/// What the admin API says of how the secrets are kept: the master key
/// came sealed with `source` at start (`None`: plain), `secrets.sealing` is `setting`, the
/// machine runs systemd or not, and the server's key is `saved` or not.
pub fn status(
    source: Option<SealedWith>,
    setting: Sealing,
    systemd: bool,
    saved: bool,
) -> spoolframe_admin_api::SecretSealing {
    use spoolframe_admin_api::SecretSealing;
    match (source, setting) {
        (Some(SealedWith::Tpm2), _) => SecretSealing::Tpm2,
        (Some(SealedWith::Host), _) => SecretSealing::Host,
        (Some(SealedWith::Other), _) => SecretSealing::Systemd,
        (None, Sealing::Off) => SecretSealing::Off,
        (None, _) if !systemd => SecretSealing::NoSystemd,
        (None, Sealing::Auto) if !saved => SecretSealing::WaitingForKeySaved,
        (None, Sealing::Auto | Sealing::Host) => SecretSealing::NextStart,
    }
}

/// Whether this machine runs systemd (`sd_booted`): without it nothing
/// seals the master key.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn systemd_booted() -> bool {
    Path::new("/run/systemd/system").is_dir()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::DirBuilderExt as _;

    use super::*;

    async fn state_dir(test: &str) -> (spoolframe_test_dir::TestDir, PathBuf) {
        let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-sealing-{test}")).await;
        let dir = tmp.as_ref().join("state");
        fs::create_dir(&dir).unwrap();
        (tmp, dir)
    }

    #[test]
    fn a_wrapped_secret_opens_with_its_key_and_label_only() {
        let key = MasterKey::generate().unwrap();
        let wrapped = key
            .wrap("endpoint.key", b"thirty-two bytes of a secret key")
            .unwrap();
        assert!(is_wrapped(&wrapped));
        assert_eq!(
            &key.unwrap("endpoint.key", &wrapped).unwrap()[..],
            b"thirty-two bytes of a secret key"
        );
        assert_eq!(
            key.unwrap("relay.key", &wrapped),
            Err(UnwrapError::WrongKey)
        );
        assert_eq!(
            MasterKey::generate()
                .unwrap()
                .unwrap("endpoint.key", &wrapped),
            Err(UnwrapError::WrongKey)
        );
        let mut flipped = wrapped.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert_eq!(
            key.unwrap("endpoint.key", &flipped),
            Err(UnwrapError::WrongKey)
        );
    }

    /// Each wrap has its own nonce: the same secret twice is two files.
    #[test]
    fn the_same_secret_wraps_differently_each_time() {
        let key = MasterKey::generate().unwrap();
        assert_ne!(
            key.wrap("secrets", b"token").unwrap(),
            key.wrap("secrets", b"token").unwrap()
        );
    }

    #[test]
    fn a_master_key_reads_back_as_written() {
        let key = MasterKey::generate().unwrap();
        let back = MasterKey::from_payload(&key.payload(Some(SealedWith::Tpm2))).unwrap();
        assert!(back.same_key(&key));
        assert_eq!(back.sealed_with(), Some(SealedWith::Tpm2));
        assert!(MasterKey::from_payload(b"not a key").is_none());
    }

    /// A wrapped identity key is not the 32 bytes a server older than
    /// RFC-013 reads as its key.
    #[test]
    fn a_wrapped_identity_key_is_not_a_key_an_older_server_reads() {
        let wrapped = MasterKey::generate()
            .unwrap()
            .wrap(KEY_FILE, &[7u8; 32])
            .unwrap();
        // What an older server's `identity::load` does.
        let older: Result<[u8; 32], _> = wrapped.as_slice().try_into();
        assert!(older.is_err(), "{} bytes", wrapped.len());
    }

    #[tokio::test]
    async fn a_first_start_makes_a_plain_master_key_and_wraps_what_is_there() {
        let (_tmp, dir) = state_dir("first").await;
        fs::write(dir.join(KEY_FILE), [5u8; 32]).unwrap();
        fs::set_permissions(dir.join(KEY_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join(SECRETS_DIR))
            .unwrap();
        crate::files::create_private(&dir.join("secrets/plex-token"))
            .unwrap()
            .write_all(b"token")
            .unwrap();
        assert_eq!(
            prepare(&dir, &Delivery::Absent).unwrap().sealed_with(),
            None
        );
        let key = plain(&dir).unwrap().unwrap();
        let mode = fs::metadata(dir.join(MASTER_KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let on_disk = fs::read(dir.join(KEY_FILE)).unwrap();
        assert_eq!(&key.unwrap(KEY_FILE, &on_disk).unwrap()[..], [5u8; 32]);
        let token = fs::read(dir.join("secrets/plex-token")).unwrap();
        assert_eq!(&key.unwrap(SECRET_LABEL, &token).unwrap()[..], b"token");
        // Again: nothing changes.
        prepare(&dir, &Delivery::Absent).unwrap();
        assert_eq!(fs::read(dir.join(KEY_FILE)).unwrap(), on_disk);
    }

    /// Wrapped files and no master key: nothing is made, and the error
    /// says what brings the secrets back.
    #[tokio::test]
    async fn wrapped_secrets_without_their_key_never_make_a_new_one() {
        let (_tmp, dir) = state_dir("lost").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        let before = fs::read(dir.join(KEY_FILE)).unwrap();
        fs::remove_file(dir.join(MASTER_KEY_FILE)).unwrap();
        let err = prepare(&dir, &Delivery::Absent).unwrap_err();
        assert!(matches!(err, SealingError::CannotUnseal { .. }), "{err:?}");
        let said = err.to_string();
        assert!(said.contains("restore a backup"), "{said}");
        assert!(said.contains("identity alone"), "{said}");
        assert!(!dir.join(MASTER_KEY_FILE).exists());
        assert_eq!(fs::read(dir.join(KEY_FILE)).unwrap(), before);
        assert!(matches!(
            crate::identity::load_or_create(&dir, &Keyring::default()),
            Err(crate::identity::IdentityError::Sealing(
                SealingError::CannotUnseal { .. }
            ))
        ));
        assert_eq!(fs::read(dir.join(KEY_FILE)).unwrap(), before);
    }

    /// A file a newer server wrapped in a newer format says so, and is
    /// not taken for one wrapped under another key.
    #[tokio::test]
    async fn a_newer_format_is_said_not_taken_for_another_key() {
        let (_tmp, dir) = state_dir("newer").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        let path = dir.join(KEY_FILE);
        let mut bytes = fs::read(&path).unwrap();
        bytes[WRAP_MAGIC.len()] = WRAP_VERSION + 1;
        crate::files::replace_private(&path, &bytes).unwrap();
        for err in [
            prepare(&dir, &Delivery::Absent).unwrap_err(),
            Keyring::default()
                .open(&dir, &path, KEY_FILE, Zeroizing::new(bytes.clone()))
                .unwrap_err(),
        ] {
            assert!(
                matches!(err, SealingError::NewerFormat { version: 2, .. }),
                "{err:?}"
            );
            let said = err.to_string();
            assert!(said.contains("newer server"), "{said}");
            assert!(!said.contains("another one"), "{said}");
        }
        assert!(matches!(
            crate::identity::load_or_create(&dir, &Keyring::default()),
            Err(crate::identity::IdentityError::Sealing(
                SealingError::NewerFormat { .. }
            ))
        ));
    }

    /// Another master key than the one the identity was wrapped under is
    /// refused at start.
    #[tokio::test]
    async fn a_master_key_that_does_not_open_the_identity_is_refused() {
        let (_tmp, dir) = state_dir("wrong").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        fs::remove_file(dir.join(MASTER_KEY_FILE)).unwrap();
        write_plain(&dir, &MasterKey::generate().unwrap()).unwrap();
        assert!(matches!(
            prepare(&dir, &Delivery::Absent),
            Err(SealingError::WrongKey { .. })
        ));
    }

    #[tokio::test]
    async fn a_secret_others_can_read_is_refused_at_start() {
        for (what, mode) in [
            ("endpoint.key", 0o640),
            ("relay.key", 0o604),
            ("master.key", 0o644),
            ("secrets/plex-token", 0o644),
            ("secrets", 0o755),
        ] {
            let (_tmp, dir) = state_dir(&format!("exposed-{}", what.replace('/', "-"))).await;
            crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
            crate::identity::load_or_create_at(&dir, RELAY_KEY_FILE, &Keyring::default()).unwrap();
            crate::secrets::Secrets::new(&dir)
                .set("plex-token", "abc")
                .await
                .unwrap();
            prepare(&dir, &Delivery::Absent).unwrap();
            fs::set_permissions(dir.join(what), fs::Permissions::from_mode(mode)).unwrap();
            let err = prepare(&dir, &Delivery::Absent).unwrap_err();
            assert!(
                matches!(&err, SealingError::Exposed { path, .. } if path.ends_with(what)),
                "{what}: {err:?}"
            );
            assert!(err.to_string().contains("chmod"), "{err}");
        }
    }

    /// Sealed at this start, with the plain key left behind: the same
    /// one goes, and the sealed one is used.
    #[tokio::test]
    async fn a_plain_key_the_sealed_one_matches_is_removed() {
        let (_tmp, dir) = state_dir("sealed-left").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        let plain = plain(&dir).unwrap().unwrap();
        let sealed = MasterKey::from_payload(&plain.payload(Some(SealedWith::Tpm2))).unwrap();
        assert_eq!(
            prepare_given(&dir, Some(sealed)).unwrap().sealed_with(),
            Some(SealedWith::Tpm2)
        );
        assert!(!dir.join(MASTER_KEY_FILE).exists());
    }

    /// A restore's new plain key beside an old sealed one: the plain one
    /// is used, and kept for the next seal.
    #[tokio::test]
    async fn a_plain_key_other_than_the_sealed_one_wins() {
        let (_tmp, dir) = state_dir("sealed-stale").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        let stale = MasterKey::from_payload(
            &MasterKey::generate()
                .unwrap()
                .payload(Some(SealedWith::Host)),
        );
        assert_eq!(prepare_given(&dir, stale).unwrap().sealed_with(), None);
        assert!(dir.join(MASTER_KEY_FILE).exists());
    }

    /// Only the sealed key, as a sealed server starts.
    #[tokio::test]
    async fn a_sealed_key_alone_opens_the_secrets() {
        let (_tmp, dir) = state_dir("sealed-only").await;
        crate::identity::load_or_create(&dir, &Keyring::default()).unwrap();
        let plain = plain(&dir).unwrap().unwrap();
        fs::remove_file(dir.join(MASTER_KEY_FILE)).unwrap();
        let sealed = MasterKey::from_payload(&plain.payload(Some(SealedWith::Host))).unwrap();
        assert_eq!(
            prepare_given(&dir, Some(sealed)).unwrap().sealed_with(),
            Some(SealedWith::Host)
        );
        assert!(!dir.join(MASTER_KEY_FILE).exists());
    }

    /// Each way the key is kept is said; `auto` says it waits for the
    /// key to be saved, then for the next start; without systemd it
    /// never seals.
    #[test]
    fn the_status_says_how_the_master_key_is_kept() {
        use spoolframe_admin_api::SecretSealing as S;
        let plain = None;
        assert_eq!(
            status(plain, Sealing::Auto, true, false),
            S::WaitingForKeySaved
        );
        assert_eq!(status(plain, Sealing::Auto, true, true), S::NextStart);
        assert_eq!(status(plain, Sealing::Host, true, false), S::NextStart);
        assert_eq!(status(plain, Sealing::Off, true, true), S::Off);
        assert_eq!(status(plain, Sealing::Auto, false, true), S::NoSystemd);
        assert_eq!(status(plain, Sealing::Off, false, true), S::Off);
        let tpm = Some(SealedWith::Tpm2);
        assert_eq!(status(tpm, Sealing::Auto, true, true), S::Tpm2);
        // Turned off, it is sealed until the next start.
        assert_eq!(status(tpm, Sealing::Off, true, true), S::Tpm2);
        assert_eq!(
            status(Some(SealedWith::Host), Sealing::Host, true, true),
            S::Host
        );
    }

    /// A sealed key that does not open here (a cleared TPM): no key says
    /// why, and does not tell root to run as root.
    #[tokio::test]
    async fn no_key_after_a_sealed_one_that_does_not_open_says_why() {
        let (_tmp, dir) = state_dir("no-key-why").await;
        let delivery = Delivery::DoesNotOpen {
            path: dir.join("spoolframe-master-key"),
            why: "the TPM2 does not know this key".into(),
        };
        let said = key(&dir, &delivery).unwrap_err().to_string();
        assert!(said.contains("the TPM2 does not know this key"), "{said}");
        assert!(!said.contains("run as root"), "{said}");
    }

    #[test]
    fn a_newer_format_does_not_unwrap_as_another_key() {
        let key = MasterKey::generate().unwrap();
        let mut wrapped = key.wrap(KEY_FILE, &[1u8; 32]).unwrap();
        wrapped[WRAP_MAGIC.len()] = WRAP_VERSION + 1;
        assert_eq!(
            key.unwrap(KEY_FILE, &wrapped),
            Err(UnwrapError::NewerFormat(WRAP_VERSION + 1))
        );
    }

    /// A FIFO in `master.key`'s place is refused at once: reading it would
    /// wait for a writer for ever, and hold the start.
    #[tokio::test]
    async fn a_master_key_that_is_a_fifo_is_refused_without_waiting() {
        let (_tmp, dir) = state_dir("fifo").await;
        let fifo = std::ffi::CString::new(
            dir.join(MASTER_KEY_FILE)
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        // SAFETY: mkfifo(3) reads the NUL-ended path, which outlives it.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(plain(&dir).map(|_| ()));
        });
        let read = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("reading master.key waited on the FIFO");
        let err = read.unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    /// A plain key file of another length is not wrapped: the identity
    /// says what is wrong with it.
    #[tokio::test]
    async fn a_key_file_of_the_wrong_size_is_left_as_it_is() {
        let (_tmp, dir) = state_dir("short").await;
        crate::files::create_private(&dir.join(KEY_FILE))
            .unwrap()
            .write_all(b"short")
            .unwrap();
        prepare(&dir, &Delivery::Absent).unwrap();
        assert_eq!(fs::read(dir.join(KEY_FILE)).unwrap(), b"short");
    }
}
