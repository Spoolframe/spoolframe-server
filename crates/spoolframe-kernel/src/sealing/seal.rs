//! `spoolframe-server secrets seal` (RFC-013): the master key sealed to
//! this machine, or kept plain, as `secrets.sealing` says; run as root
//! before the server starts (the NixOS module's `spoolframe-seal`
//! one-shot unit), with the server stopped.
//!
//! Root and the state directory's owner take turns, and never overlap:
//!
//! - **As root**, outside the state directory only: the sealed credential
//!   is read and written in root's own store
//!   (`/etc/credstore.encrypted`), and `systemd-creds` is given and gives
//!   back the key through pipes, in memory.
//! - **As the owner** ([`AsOwner`], as every other command that touches
//!   the state directory since RFC-012): the plain master key, the
//!   wrapped files, the lock and the database are read and written there.
//!   Nothing in the state directory is ever followed as root, whatever
//!   links the service's user planted in it.
//!
//! So root never reads a path the server's user can change, and the
//! server's user never sees root's credential store.
//!
//! A change of `secrets.sealing` takes effect here, at the next start: the
//! master key is sealed again (or put back plain), and the secrets are not
//! wrapped again.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::sealer::Sealer;
use super::{MasterKey, SealedWith, Sealing, SealingError, at};
use crate::files::owner::AsOwner;
use crate::identity::KEY_FILE;

/// What [`seal`] did. `kept`, where there is one, is where the sealed
/// master key that was in use was kept, when that one is not the key in
/// use now: it may be the only key that opens a copy kept aside (a
/// restore's `.before-restore-*`), or one a cleared TPM may open again,
/// so it is never removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No state directory yet: the server's first start makes it, and a
    /// plain master key; the next start seals it, if it is to be sealed.
    NothingYet,
    /// The master key is plain, `master.key` in the state directory:
    /// `off`, or `auto` before the server's key is saved. `removed` when
    /// a sealed one was taken out of use.
    Plain {
        removed: bool,
        kept: Option<PathBuf>,
    },
    /// The master key is sealed to `with`; `now` when it was sealed this
    /// time, not already.
    Sealed {
        with: SealedWith,
        now: bool,
        kept: Option<PathBuf>,
    },
}

impl Outcome {
    /// Where the sealed key that was in use was kept, if it was.
    pub fn kept(&self) -> Option<&Path> {
        match self {
            Self::NothingYet => None,
            Self::Plain { kept, .. } | Self::Sealed { kept, .. } => kept.as_deref(),
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NothingYet => f.write_str(
                "no state directory yet: the server makes its master key at its first start",
            )?,
            Self::Plain { removed: true, .. } => {
                f.write_str("the master key is plain again; the sealed one is out of use")?;
            }
            Self::Plain { removed: false, .. } => f.write_str("the master key is plain")?,
            Self::Sealed { with, now, .. } => write!(
                f,
                "the master key is sealed to {}{}",
                match with {
                    SealedWith::Tpm2 => "the TPM2",
                    SealedWith::Host => "the host key",
                    SealedWith::Other => "this machine",
                },
                if *now { "" } else { " (already)" }
            )?,
        }
        if let Some(kept) = self.kept() {
            write!(
                f,
                "; the sealed master key that was there, another key, is kept as {}: it opens \
                 what was wrapped under it",
                kept.display()
            )?;
        }
        Ok(())
    }
}

/// What the master key is to be.
enum Target {
    /// Plain; with `unseal`, a sealed one is taken out of use (kept aside
    /// if it is another key).
    Plain { unseal: bool },
    /// Sealed to this, sealed again if it is not already.
    Sealed(SealedWith),
    /// Sealed already, to this, and left so.
    KeepSealed(SealedWith),
}

/// The sealed master key at the credential: `None` if there is none,
/// `Some(Err)` saying why it does not open.
type Credential = Option<Result<MasterKey, String>>;

/// Whether [`seal`] has nothing to do in the state directory: `mode` is
/// `off`, and there is no sealed key at `credential` to take out of use.
/// The server keeps its master key plain then, and wraps what is in the
/// clear at its start.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn nothing_to_do(mode: Sealing, credential: &Path) -> io::Result<bool> {
    if mode != Sealing::Off {
        return Ok(false);
    }
    match fs::symlink_metadata(credential) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// Seal or unseal `state_dir`'s master key as `mode` says, the sealed
/// one kept at `credential` (outside the state directory), with
/// `sealer`. Run as root; refused while a server runs there.
///
/// It never leaves the secrets without a key that opens them: a key that
/// does not open the identity is refused before anything changes, a
/// sealed key that is not the one in use is kept aside beside it
/// (`<credential>.<time>.old`), never removed or written over, and each
/// new copy is on disk before an old one goes.
///
/// Its work, from root's store and the state directory, is all blocking:
/// it runs on the blocking pool, waiting there for the database too.
pub async fn seal(
    state_dir: &Path,
    credential: &Path,
    mode: Sealing,
    sealer: std::sync::Arc<dyn Sealer + Send + Sync>,
) -> Result<Outcome, SealingError> {
    let (state_dir, credential) = (state_dir.to_owned(), credential.to_owned());
    let runtime = tokio::runtime::Handle::current();
    crate::files::run_blocking(move || {
        seal_blocking(&state_dir, &credential, mode, &*sealer, &runtime)
    })
    .await
}

/// [`seal`], on the blocking pool: `runtime` runs its one query.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (run_blocking, from seal)"
)]
fn seal_blocking(
    state_dir: &Path,
    credential: &Path,
    mode: Sealing,
    sealer: &dyn Sealer,
    runtime: &tokio::runtime::Handle,
) -> Result<Outcome, SealingError> {
    if credential.starts_with(state_dir) {
        return Err(SealingError::Seal(format!(
            "the sealed master key {} must be kept outside the state directory {}",
            credential.display(),
            state_dir.display()
        )));
    }
    if !fs::metadata(state_dir).is_ok_and(|meta| meta.is_dir()) {
        return Ok(Outcome::NothingYet);
    }
    // Root: the sealed key, from root's store, through a pipe.
    let sealed = super::read_credential(credential, sealer)?;
    // The owner: the plain key and the wrapped files.
    let (plain, current, saved, lock) = {
        let _owner = AsOwner::enter(state_dir).map_err(at(state_dir))?;
        let lock = crate::files::state_lock::lock_state(state_dir)
            .map_err(|e| SealingError::Seal(e.to_string()))?;
        // What the server refuses at start is refused here first: a secret
        // others may read would otherwise be wrapped into a private file,
        // and the exposure never said.
        super::check_permissions(state_dir)?;
        let plain = super::plain(state_dir)?;
        let current = match (&plain, &sealed) {
            // A plain key is the newer: a restore's, or one put back.
            (Some(plain), _) => plain.clone(),
            // Only this state directory's own: another's, at the same
            // credential, would be copied here and then retired there.
            (None, Some(Ok(sealed))) if !super::opens_here(state_dir, sealed)? => {
                return Err(SealingError::ForeignCredential {
                    credential: credential.to_owned(),
                    state_dir: state_dir.to_owned(),
                });
            }
            (None, Some(Ok(sealed))) => sealed.clone(),
            (None, sealed) => match super::any_wrapped(state_dir)? {
                Some(wrapped) => {
                    let why = match sealed {
                        Some(Err(why)) => format!(
                            "{} is wrapped, and the sealed master key {} does not open here \
                             ({why})",
                            wrapped.display(),
                            credential.display()
                        ),
                        _ => format!(
                            "{} is wrapped, and there is no master key: neither {} nor {}",
                            wrapped.display(),
                            state_dir.join(super::MASTER_KEY_FILE).display(),
                            credential.display()
                        ),
                    };
                    return Err(SealingError::CannotUnseal {
                        state_dir: state_dir.to_owned(),
                        why,
                    });
                }
                // Nothing wrapped yet: a server that never started, or
                // one older than RFC-013.
                None => MasterKey::generate()?,
            },
        };
        // Sealed or kept plain, it would be the key left: one that does
        // not open the identity is refused before anything changes.
        let identity = opens_identity(state_dir, credential, &current, &sealed)?;
        // The key left marks the state directory as its own before it is
        // sealed anywhere: a new one, sealed at once, is known here before
        // anything is wrapped under it.
        super::mark_own(state_dir, &current)?;
        // Whether the key is saved decides `auto` alone.
        let saved = match mode {
            // Waited for here, on the blocking pool (seal runs this whole
            // in run_blocking): a worker may not block_on.
            Sealing::Auto => Some(runtime.block_on(key_saved(state_dir, identity))),
            Sealing::Host | Sealing::Off => None,
        };
        (plain, current, saved, lock)
    };
    // Sealed already, with nothing plain beside it: to what.
    let sealed_now = match (&plain, &sealed) {
        (None, Some(Ok(key))) => key.sealed_with(),
        _ => None,
    };
    let auto = || {
        // A credential that opened with the TPM2 says there is one.
        let opened_with_tpm2 =
            matches!(&sealed, Some(Ok(key)) if key.sealed_with() == Some(SealedWith::Tpm2));
        if opened_with_tpm2 || sealer.has_tpm2() {
            SealedWith::Tpm2
        } else {
            SealedWith::Host
        }
    };
    let target = match (mode, saved) {
        (Sealing::Off, _) => Target::Plain { unseal: true },
        (Sealing::Host, _) => Target::Sealed(SealedWith::Host),
        (Sealing::Auto, None) => unreachable!("read under auto"),
        (Sealing::Auto, Some(saved)) => match (saved, sealed_now) {
            (Ok(true), _) => Target::Sealed(auto()),
            // Saved or not decides the first seal only: a key sealed
            // already stays sealed, whatever became of the mark (a
            // database restored from before it, or lost).
            (Ok(false), Some(_)) => Target::Sealed(auto()),
            // Nobody is sealed without a way back (RFC-013).
            (Ok(false), None) => Target::Plain { unseal: true },
            // Not known: nothing changes.
            (Err(e), now) => {
                tracing::warn!(
                    error = %e,
                    "cannot tell whether the server's key is saved: the master key is left as it is"
                );
                match now {
                    Some(with) => Target::KeepSealed(with),
                    None => Target::Plain { unseal: false },
                }
            }
        },
    };
    // Here the key is only kept where it is to be: plain in the state
    // directory, or sealed in root's store.
    let outcome = match target {
        Target::Plain { unseal } => {
            keep_plain(state_dir, credential, &plain, &current, &sealed, unseal)?
        }
        Target::KeepSealed(with) => Outcome::Sealed {
            with,
            now: false,
            kept: None,
        },
        Target::Sealed(want) => {
            let up_to_date = plain.is_none()
                && matches!(&sealed, Some(Ok(key))
                    if key.same_key(&current) && key.sealed_with() == Some(want));
            // Root: sealed through pipes and checked, unless it is already;
            // then, unless where it is kept is gone at the next boot,
            // written in root's store.
            let written = if up_to_date {
                Ok((want, None))
            } else {
                let fallback = mode == Sealing::Auto;
                seal_checked(sealer, &current, want, fallback)
                    .map(|(bytes, with)| (with, Some(bytes)))
            }
            .and_then(|(with, bytes)| match in_memory(sealer, credential, with)? {
                Some(dir) => Ok(Kept::InMemory(dir)),
                None => match bytes {
                    None => Ok(Kept::Sealed(with, None)),
                    Some(bytes) => write_credential(credential, &sealed, &current, &bytes)
                        .map(|kept| Kept::Sealed(with, kept)),
                },
            });
            match written {
                Ok(Kept::Sealed(with, kept)) => Outcome::Sealed {
                    with,
                    now: !up_to_date,
                    kept,
                },
                // An impermanent /etc or /var/lib/systemd: sealed, the key
                // would be gone at the next boot, and every secret with it.
                // `auto` keeps it plain, and says so; `host` stops.
                Ok(Kept::InMemory(dir)) if mode == Sealing::Auto => {
                    tracing::warn!(
                        path = %dir.display(),
                        "the sealed master key would be kept in memory there, gone at the next \
                         boot: the master key stays plain; keep that directory across boots to \
                         seal it, or set secrets.sealing = \"off\""
                    );
                    keep_plain(state_dir, credential, &plain, &current, &sealed, false)?
                }
                Ok(Kept::InMemory(dir)) => {
                    return Err(SealingError::Seal(format!(
                        "secrets.sealing = \"host\", but {} is on a file system kept in memory \
                         (tmpfs or ramfs): the sealed master key would be gone at the next boot, \
                         and every secret with it. Nothing was changed. Keep {} across boots \
                         (on an impermanent root, add it to what is kept), or set \
                         secrets.sealing = \"auto\" (which keeps the key plain then) or \"off\"",
                        dir.display(),
                        dir.display()
                    )));
                }
                // `auto` never stops the server over a store it cannot
                // write (a read-only or immutable /etc): the key stays
                // as it was.
                Err(SealingError::Io { path, source }) if mode == Sealing::Auto => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %source,
                        "cannot keep the sealed master key there: it stays as it was; make the \
                         store writable, or set secrets.sealing = \"off\""
                    );
                    match sealed_now {
                        Some(with) => Outcome::Sealed {
                            with,
                            now: false,
                            kept: None,
                        },
                        None => {
                            keep_plain(state_dir, credential, &plain, &current, &sealed, false)?
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
    };
    // The owner, last. The key in use is on disk where `outcome` says by
    // now; only then are the secrets still in the clear wrapped under it,
    // and only after that does a plain copy of a key now sealed go: a
    // crash at any point leaves a key that opens every wrapped file.
    {
        let _owner = AsOwner::enter(state_dir).map_err(at(state_dir))?;
        super::wrap_plain(state_dir, &current)?;
        if matches!(outcome, Outcome::Sealed { .. }) {
            super::retire_plain(state_dir, &current)?;
        }
    }
    drop(lock);
    Ok(outcome)
}

/// Where a key sealed `with` would be kept, in root's store.
enum Kept {
    /// Sealed to this, and kept; where the one that was there was kept.
    Sealed(SealedWith, Option<PathBuf>),
    /// Not kept: this directory, which it needs, is in memory.
    InMemory(PathBuf),
}

/// The directory a key sealed `with` and kept at `credential` needs
/// across boots that is in memory, if one is: the credential's, and for
/// the host key, the host secret's ([`super::sealer::HOST_SECRET`]).
fn in_memory(
    sealer: &dyn Sealer,
    credential: &Path,
    with: SealedWith,
) -> Result<Option<PathBuf>, SealingError> {
    let host = Path::new(super::sealer::HOST_SECRET);
    let needed = [
        credential.parent(),
        (with == SealedWith::Host).then(|| host.parent()).flatten(),
    ];
    for dir in needed.into_iter().flatten() {
        if sealer.in_memory(dir).map_err(at(dir))? {
            return Ok(Some(dir.to_owned()));
        }
    }
    Ok(None)
}

/// The master key kept plain: written if it is not there yet, and with
/// `unseal` a sealed one taken out of use once it is.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn keep_plain(
    state_dir: &Path,
    credential: &Path,
    plain: &Option<MasterKey>,
    current: &MasterKey,
    sealed: &Credential,
    unseal: bool,
) -> Result<Outcome, SealingError> {
    if plain.is_none() {
        let _owner = AsOwner::enter(state_dir).map_err(at(state_dir))?;
        super::write_plain(state_dir, current)?;
    }
    // Root, once the plain key is on disk.
    let (removed, kept) = if unseal {
        retire_credential(credential, sealed, current)?
    } else {
        (false, None)
    };
    Ok(Outcome::Plain { removed, kept })
}

/// The identity key, opened with `current` (`None` when there is none),
/// or why it is not a key, which is not this command's to refuse: the
/// server says so as it starts. Refused when `current` does not open it:
/// a plain key that does not, beside a sealed one that does, is said so;
/// anything else is said as the identity would say it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn opens_identity(
    state_dir: &Path,
    credential: &Path,
    current: &MasterKey,
    sealed: &Credential,
) -> Result<Result<Option<iroh::SecretKey>, String>, SealingError> {
    use crate::identity::IdentityError;
    match crate::identity::load_with(state_dir, KEY_FILE, current) {
        Ok(identity) => Ok(Ok(identity)),
        Err(e @ IdentityError::Malformed { .. }) => Ok(Err(e.to_string())),
        Err(IdentityError::Sealing(SealingError::WrongKey { path })) => match sealed {
            Some(Ok(old))
                if !old.same_key(current)
                    && crate::identity::load_with(state_dir, KEY_FILE, old).is_ok() =>
            {
                Err(SealingError::StalePlainKey {
                    plain: state_dir.join(super::MASTER_KEY_FILE),
                    identity: path,
                    credential: credential.to_owned(),
                })
            }
            _ => Err(SealingError::WrongKey { path }),
        },
        Err(IdentityError::Sealing(e)) => Err(e),
        Err(IdentityError::Read { path, source }) => Err(SealingError::Io { path, source }),
        Err(IdentityError::Exposed { path, mode }) => Err(SealingError::Exposed {
            path,
            mode,
            want: 0o600,
        }),
        Err(e) => Err(SealingError::Seal(e.to_string())),
    }
}

/// `key` sealed to `want` and opened again to check, before anything
/// relies on it. With `fallback`, a TPM2 that will not seal falls back to
/// the host key.
fn seal_checked(
    sealer: &dyn Sealer,
    key: &MasterKey,
    want: SealedWith,
    fallback: bool,
) -> Result<(Vec<u8>, SealedWith), SealingError> {
    let attempt = |with: SealedWith| -> io::Result<Vec<u8>> {
        let payload = key.payload(Some(with));
        let sealed = sealer.seal(with, &payload)?;
        let back = sealer.unseal(&sealed)?;
        if back[..] != payload[..] {
            return Err(io::Error::other("it does not open again as sealed"));
        }
        Ok(sealed)
    };
    match attempt(want) {
        Ok(sealed) => Ok((sealed, want)),
        Err(e) if fallback && want == SealedWith::Tpm2 => {
            tracing::warn!(error = %e, "the TPM2 cannot seal the master key: sealing it to the host key");
            attempt(SealedWith::Host)
                .map(|sealed| (sealed, SealedWith::Host))
                .map_err(|e| SealingError::Seal(e.to_string()))
        }
        Err(e) => Err(SealingError::Seal(e.to_string())),
    }
}

/// `bytes`, `current` sealed, in place as `credential`, mode 0600, in a
/// directory made 0700 if missing: root's store, as root. The `sealed`
/// key there, if it is not `current`, is kept aside first; says where.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn write_credential(
    credential: &Path,
    sealed: &Credential,
    current: &MasterKey,
    bytes: &[u8],
) -> Result<Option<PathBuf>, SealingError> {
    if let Some(dir) = credential.parent() {
        crate::files::make_private_dir(dir).map_err(at(dir))?;
    }
    let kept = displace_credential(credential, sealed, current)?;
    // Written beside it, then renamed over it, with the directory synced.
    crate::files::replace_private(credential, bytes).map_err(at(credential))?;
    tracing::info!(path = %credential.display(), "sealed the master key");
    Ok(kept)
}

/// The sealed key at `credential` out of use, once the plain one is on
/// disk: removed, and kept aside first if it is not `current`. Whether
/// one was there, and where it was kept.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn retire_credential(
    credential: &Path,
    sealed: &Credential,
    current: &MasterKey,
) -> Result<(bool, Option<PathBuf>), SealingError> {
    if sealed.is_none() {
        return Ok((false, None));
    }
    let kept = displace_credential(credential, sealed, current)?;
    fs::remove_file(credential).map_err(at(credential))?;
    if let Some(dir) = credential.parent() {
        crate::files::sync_dir(dir).map_err(at(dir))?;
    }
    Ok((true, kept))
}

/// Ready the sealed key at `credential` to be written over or removed:
/// one that is not `current` (or did not open) is kept aside first, as
/// it may be the only key that opens something. Where it was kept.
fn displace_credential(
    credential: &Path,
    sealed: &Credential,
    current: &MasterKey,
) -> Result<Option<PathBuf>, SealingError> {
    match sealed {
        None => Ok(None),
        Some(Ok(key)) if key.same_key(current) => Ok(None),
        Some(_) => keep_aside(credential).map(Some),
    }
}

/// A second name for the sealed key at `credential`,
/// `<credential>.<time>.old` beside it, on disk before the first name is
/// written over or removed. Never over another file.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn keep_aside(credential: &Path) -> Result<PathBuf, SealingError> {
    let now = crate::store::now();
    let mut kept = crate::files::sibling(credential, |name| format!("{name}.{now}.old"));
    if let Err(e) = fs::hard_link(credential, &kept) {
        if e.kind() != ErrorKind::AlreadyExists {
            return Err(at(&kept)(e));
        }
        let suffix = crate::files::random_hex(4)?;
        kept = crate::files::sibling(credential, |name| format!("{name}.{now}-{suffix}.old"));
        fs::hard_link(credential, &kept).map_err(at(&kept))?;
    }
    if let Some(dir) = credential.parent() {
        crate::files::sync_dir(dir).map_err(at(dir))?;
    }
    tracing::warn!(
        path = %kept.display(),
        "kept the sealed master key that was in use aside: it is another key, and opens what was wrapped under it"
    );
    Ok(kept)
}

/// Whether `identity`, the server's key, has been saved (RFC-012): a
/// backup made or downloaded, or its recovery phrase confirmed. No
/// identity key, or a database without the table, is "not saved";
/// anything that cannot be read is an error, which changes nothing.
async fn key_saved(
    state_dir: &Path,
    identity: Result<Option<iroh::SecretKey>, String>,
) -> Result<bool, String> {
    use sqlx::Connection as _;
    let Some(identity) = identity? else {
        return Ok(false);
    };
    let endpoint_id =
        spoolframe_protocol_types::EndpointKey::from_bytes(*identity.public().as_bytes());
    drop(identity);
    let db = state_dir.join(crate::store::DB_FILE);
    let in_db = |e: sqlx::Error| format!("{}: {e}", db.display());
    let mut conn = crate::store::connect_existing(state_dir)
        .await
        .map_err(in_db)?;
    let saved = crate::store::key_saved::key_saved_conn(&mut conn, &endpoint_id).await;
    let _ = conn.close().await;
    saved.map_err(in_db)
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::path::PathBuf;

    use super::super::MASTER_KEY_FILE;
    use super::super::sealer::FakeSealer;
    use std::sync::Arc;

    use super::*;
    use crate::store::Store;
    use crate::store::key_saved::SavedBy;

    struct Machine {
        _tmp: spoolframe_test_dir::TestDir,
        state: PathBuf,
        credential: PathBuf,
    }

    /// A server that ran once, its key never saved, and root's store
    /// beside it.
    async fn machine(test: &str) -> Machine {
        let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-seal-{test}")).await;
        let state = tmp.as_ref().join("state");
        let credential = tmp
            .as_ref()
            .join("credstore")
            .join(super::super::CREDENTIAL_NAME);
        crate::files::make_private_dir(&state).unwrap();
        Store::open(&state).await.unwrap().close().await;
        super::super::prepare(&state, &super::super::Delivery::Absent).unwrap();
        crate::identity::load_or_create(&state, &Default::default()).unwrap();
        crate::secrets::Secrets::new(&state)
            .set("plex-token", "abc")
            .await
            .unwrap();
        Machine {
            _tmp: tmp,
            state,
            credential,
        }
    }

    impl Machine {
        async fn save_key(&self) {
            let key = crate::identity::load_or_create(&self.state, &Default::default()).unwrap();
            let store = Store::open(&self.state).await.unwrap();
            store
                .mark_key_saved(
                    &spoolframe_protocol_types::EndpointKey::from_bytes(*key.public().as_bytes()),
                    SavedBy::Backup,
                )
                .await
                .unwrap();
            store.close().await;
        }

        async fn seal(
            &self,
            mode: Sealing,
            sealer: &Arc<FakeSealer>,
        ) -> Result<Outcome, SealingError> {
            seal(&self.state, &self.credential, mode, sealer.clone()).await
        }

        /// What a restore leaves: every secret wrapped under `to`, the
        /// plain master key, where they were under `from`.
        fn restore_under(&self, from: &MasterKey, to: &MasterKey) {
            for (path, label) in super::super::secret_files(&self.state).unwrap() {
                let plain = from.unwrap(label, &fs::read(&path).unwrap()).unwrap();
                crate::files::replace_private(&path, &to.wrap(label, &plain).unwrap()).unwrap();
            }
            let _ = fs::remove_file(self.state.join(MASTER_KEY_FILE));
            super::super::write_plain(&self.state, to).unwrap();
        }

        /// The files in root's store but the credential itself.
        fn kept_aside(&self) -> Vec<PathBuf> {
            let Ok(entries) = fs::read_dir(self.credential.parent().unwrap()) else {
                return Vec::new();
            };
            let mut kept: Vec<PathBuf> = entries
                .map(|e| e.unwrap().path())
                .filter(|p| *p != self.credential)
                .collect();
            kept.sort();
            kept
        }

        /// The key the sealed file at `path` holds.
        fn opened(path: &Path) -> MasterKey {
            let payload = FakeSealer::default()
                .unseal(&fs::read(path).unwrap())
                .unwrap();
            MasterKey::from_payload(&payload).unwrap()
        }

        /// What the server finds at its next start, given what systemd
        /// would give it.
        fn start(&self, sealer: &FakeSealer) -> Result<MasterKey, SealingError> {
            let plain = super::super::plain(&self.state)?;
            match (plain, fs::read(&self.credential).ok()) {
                (Some(plain), _) => Ok(plain),
                (None, Some(sealed)) => {
                    let payload = sealer
                        .unseal(&sealed)
                        .map_err(|e| SealingError::Seal(e.to_string()))?;
                    Ok(MasterKey::from_payload(&payload).unwrap())
                }
                (None, None) => super::super::key(&self.state, &super::super::Delivery::Absent),
            }
        }

        fn has_plain(&self) -> bool {
            self.state.join(MASTER_KEY_FILE).exists()
        }

        fn token_opens_with(&self, key: &MasterKey) -> bool {
            let bytes = fs::read(self.state.join("secrets/plex-token")).unwrap();
            key.unwrap(super::super::SECRET_LABEL, &bytes).is_ok()
        }
    }

    /// `auto` keeps the key plain until the server's key is saved, then
    /// seals it at the next start, to the TPM2 when there is one; the
    /// secrets stay as they were wrapped.
    #[tokio::test]
    async fn auto_is_off_until_the_key_is_saved_then_sealed_at_the_next_start() {
        let m = machine("auto").await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        let token = fs::read(m.state.join("secrets/plex-token")).unwrap();
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Plain {
                removed: false,
                kept: None
            }
        );
        assert!(m.has_plain());
        assert!(!m.credential.exists());

        m.save_key().await;
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Sealed {
                with: SealedWith::Tpm2,
                now: true,
                kept: None,
            }
        );
        assert!(!m.has_plain());
        let key = m.start(&sealer).unwrap();
        assert_eq!(key.sealed_with(), Some(SealedWith::Tpm2));
        assert!(m.token_opens_with(&key));
        // Not wrapped again.
        assert_eq!(fs::read(m.state.join("secrets/plex-token")).unwrap(), token);
        // The next start finds it sealed already.
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Sealed {
                with: SealedWith::Tpm2,
                now: false,
                kept: None,
            }
        );
        assert_eq!(sealer.seals(), 1);
    }

    #[tokio::test]
    async fn auto_without_a_tpm_seals_to_the_host_key() {
        let m = machine("auto-host").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::default());
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Sealed {
                with: SealedWith::Host,
                now: true,
                kept: None,
            }
        );
    }

    /// Each value changes to each other one, at the next start; the
    /// secrets open under every one, and are never wrapped again.
    #[tokio::test]
    async fn each_value_changes_to_another() {
        let m = machine("change").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        let token = fs::read(m.state.join("secrets/plex-token")).unwrap();
        for (mode, want) in [
            (
                Sealing::Host,
                Outcome::Sealed {
                    with: SealedWith::Host,
                    now: true,
                    kept: None,
                },
            ),
            (
                Sealing::Auto,
                Outcome::Sealed {
                    with: SealedWith::Tpm2,
                    now: true,
                    kept: None,
                },
            ),
            (
                Sealing::Off,
                Outcome::Plain {
                    removed: true,
                    kept: None,
                },
            ),
            (
                Sealing::Auto,
                Outcome::Sealed {
                    with: SealedWith::Tpm2,
                    now: true,
                    kept: None,
                },
            ),
            (
                Sealing::Host,
                Outcome::Sealed {
                    with: SealedWith::Host,
                    now: true,
                    kept: None,
                },
            ),
            (
                Sealing::Off,
                Outcome::Plain {
                    removed: true,
                    kept: None,
                },
            ),
            (
                Sealing::Host,
                Outcome::Sealed {
                    with: SealedWith::Host,
                    now: true,
                    kept: None,
                },
            ),
        ] {
            assert_eq!(m.seal(mode, &sealer).await.unwrap(), want, "{mode:?}");
            assert_eq!(m.has_plain(), mode == Sealing::Off, "{mode:?}");
            assert_eq!(m.credential.exists(), mode != Sealing::Off, "{mode:?}");
            assert!(m.token_opens_with(&m.start(&sealer).unwrap()), "{mode:?}");
            // The same key sealed again, or put back plain: nothing kept.
            assert_eq!(m.kept_aside(), Vec::<PathBuf>::new(), "{mode:?}");
        }
        assert_eq!(fs::read(m.state.join("secrets/plex-token")).unwrap(), token);
    }

    /// A cleared TPM: the sealed key does not open, nothing is made in
    /// its place, and the error says what brings the secrets back.
    #[tokio::test]
    async fn a_key_that_cannot_be_unsealed_is_said_and_never_replaced() {
        let m = machine("cleared").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        m.seal(Sealing::Auto, &sealer).await.unwrap();
        let identity = fs::read(m.state.join(KEY_FILE)).unwrap();
        let sealed = fs::read(&m.credential).unwrap();
        sealer.clear();
        let err = m.seal(Sealing::Auto, &sealer).await.unwrap_err();
        assert!(matches!(err, SealingError::CannotUnseal { .. }), "{err:?}");
        let said = err.to_string();
        assert!(said.contains("does not open here"), "{said}");
        assert!(said.contains("restore a backup"), "{said}");
        assert!(said.contains("No new identity was made"), "{said}");
        assert!(!m.has_plain());
        assert_eq!(fs::read(&m.credential).unwrap(), sealed);
        assert_eq!(fs::read(m.state.join(KEY_FILE)).unwrap(), identity);
        // The server, given no key, refuses too.
        assert!(matches!(
            super::super::prepare(&m.state, &super::super::Delivery::Absent),
            Err(SealingError::CannotUnseal { .. })
        ));
        assert!(!m.has_plain());
    }

    /// A restore leaves a new plain key beside the old sealed one: the
    /// plain one wins, and is sealed in its place, even when the old one
    /// no longer opens; the old one is kept aside, never written over.
    #[tokio::test]
    async fn a_restored_plain_key_is_sealed_in_place_of_the_old_one() {
        let m = machine("restored").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        m.seal(Sealing::Host, &sealer).await.unwrap();
        let old_sealed = fs::read(&m.credential).unwrap();
        let old = m.start(&sealer).unwrap();
        sealer.clear();
        let fresh = MasterKey::generate().unwrap();
        m.restore_under(&old, &fresh);
        let sealer = Arc::new(FakeSealer::with_tpm2());
        let done = m.seal(Sealing::Host, &sealer).await.unwrap();
        let kept = done.kept().expect("the old sealed key is kept").to_owned();
        assert_eq!(
            done,
            Outcome::Sealed {
                with: SealedWith::Host,
                now: true,
                kept: Some(kept.clone()),
            }
        );
        assert!(!m.has_plain());
        assert!(m.start(&sealer).unwrap().same_key(&fresh));
        assert_eq!(m.kept_aside(), vec![kept.clone()]);
        assert_eq!(fs::read(&kept).unwrap(), old_sealed);
        assert!(Machine::opened(&kept).same_key(&old));
        assert!(done.to_string().contains(&kept.display().to_string()));
    }

    /// Put back plain after a restore: the old sealed key, another key,
    /// is kept aside, not removed.
    #[tokio::test]
    async fn off_keeps_aside_a_sealed_key_that_is_not_the_plain_one() {
        let m = machine("off-restored").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::default());
        m.seal(Sealing::Host, &sealer).await.unwrap();
        let old = m.start(&sealer).unwrap();
        let fresh = MasterKey::generate().unwrap();
        m.restore_under(&old, &fresh);
        let done = m.seal(Sealing::Off, &sealer).await.unwrap();
        let kept = done.kept().expect("the old sealed key is kept").to_owned();
        assert_eq!(
            done,
            Outcome::Plain {
                removed: true,
                kept: Some(kept.clone())
            }
        );
        assert!(!m.credential.exists());
        assert!(Machine::opened(&kept).same_key(&old));
        assert!(m.token_opens_with(&m.start(&sealer).unwrap()));
    }

    /// A plain key that does not open the identity, beside a sealed one
    /// that does: nothing changes, under any value, and the error says
    /// which file to move.
    #[tokio::test]
    async fn a_plain_key_that_does_not_open_the_identity_is_never_sealed_over_one_that_does() {
        let m = machine("stale-plain").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        m.seal(Sealing::Auto, &sealer).await.unwrap();
        let sealed = fs::read(&m.credential).unwrap();
        super::super::write_plain(&m.state, &MasterKey::generate().unwrap()).unwrap();
        let stale = fs::read(m.state.join(MASTER_KEY_FILE)).unwrap();
        for mode in [Sealing::Auto, Sealing::Host, Sealing::Off] {
            let err = m.seal(mode, &sealer).await.unwrap_err();
            assert!(
                matches!(err, SealingError::StalePlainKey { .. }),
                "{mode:?}: {err:?}"
            );
            assert!(err.to_string().contains(MASTER_KEY_FILE), "{err}");
            assert_eq!(fs::read(&m.credential).unwrap(), sealed, "{mode:?}");
            assert_eq!(
                fs::read(m.state.join(MASTER_KEY_FILE)).unwrap(),
                stale,
                "{mode:?}"
            );
            assert!(m.kept_aside().is_empty(), "{mode:?}");
        }
    }

    /// Under `auto`, saved or not decides the first seal only: a key
    /// sealed already stays sealed when the mark is gone (a database
    /// from before it), and nothing changes when the database cannot be
    /// read.
    #[tokio::test]
    async fn auto_never_unseals_a_sealed_key_over_the_saved_mark() {
        let m = machine("auto-unsaved").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        m.seal(Sealing::Auto, &sealer).await.unwrap();
        let sealed = fs::read(&m.credential).unwrap();
        let already = Outcome::Sealed {
            with: SealedWith::Tpm2,
            now: false,
            kept: None,
        };

        {
            use sqlx::Connection as _;
            let mut conn = crate::store::connect_existing(&m.state).await.unwrap();
            sqlx::query("DELETE FROM identity_key_saved")
                .execute(&mut conn)
                .await
                .unwrap();
            conn.close().await.unwrap();
        }
        assert_eq!(m.seal(Sealing::Auto, &sealer).await.unwrap(), already);
        assert!(!m.has_plain());
        assert_eq!(fs::read(&m.credential).unwrap(), sealed);

        let db = m.state.join(crate::store::DB_FILE);
        for wal in ["-wal", "-shm"] {
            let _ = fs::remove_file(m.state.join(format!("{}{wal}", crate::store::DB_FILE)));
        }
        fs::write(&db, b"not a database").unwrap();
        assert_eq!(m.seal(Sealing::Auto, &sealer).await.unwrap(), already);
        assert!(!m.has_plain());
        assert_eq!(fs::read(&m.credential).unwrap(), sealed);
    }

    /// A plain key under `auto`, and a database that cannot be read:
    /// nothing changes, and the start goes on.
    #[tokio::test]
    async fn auto_keeps_a_plain_key_plain_when_saved_cannot_be_told() {
        let m = machine("auto-no-db").await;
        m.save_key().await;
        fs::write(m.state.join(crate::store::DB_FILE), b"not a database").unwrap();
        for wal in ["-wal", "-shm"] {
            let _ = fs::remove_file(m.state.join(format!("{}{wal}", crate::store::DB_FILE)));
        }
        assert_eq!(
            m.seal(Sealing::Auto, &Arc::new(FakeSealer::with_tpm2()))
                .await
                .unwrap(),
            Outcome::Plain {
                removed: false,
                kept: None
            }
        );
        assert!(m.has_plain());
        assert!(!m.credential.exists());
    }

    /// `off` with no sealed key has nothing to do; a sealed key to take
    /// out of use, or any other mode, has.
    #[tokio::test]
    async fn off_without_a_sealed_key_has_nothing_to_do() {
        let m = machine("nothing-to-do").await;
        assert!(nothing_to_do(Sealing::Off, &m.credential).unwrap());
        assert!(!nothing_to_do(Sealing::Auto, &m.credential).unwrap());
        assert!(!nothing_to_do(Sealing::Host, &m.credential).unwrap());
        fs::create_dir_all(m.credential.parent().unwrap()).unwrap();
        fs::write(&m.credential, b"sealed").unwrap();
        assert!(!nothing_to_do(Sealing::Off, &m.credential).unwrap());
    }

    /// An impermanent /etc, its store in memory: `auto` keeps the key
    /// plain and writes no sealed key there, and the start goes on.
    #[tokio::test]
    async fn auto_keeps_the_key_plain_when_the_store_is_in_memory() {
        let m = machine("in-memory-auto").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer {
            in_memory: vec![m.credential.parent().unwrap().to_owned()],
            ..FakeSealer::with_tpm2()
        });
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Plain {
                removed: false,
                kept: None
            }
        );
        assert!(m.has_plain());
        assert!(!m.credential.exists());
        assert!(m.token_opens_with(&m.start(&sealer).unwrap()));
    }

    /// A key sealed already into a store in memory, before this was
    /// checked: `auto` writes it plain again, so the next boot finds it.
    #[tokio::test]
    async fn auto_puts_a_key_sealed_in_memory_back_plain() {
        let m = machine("in-memory-sealed").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer::with_tpm2());
        m.seal(Sealing::Auto, &sealer).await.unwrap();
        assert!(!m.has_plain());
        let sealer = Arc::new(FakeSealer {
            in_memory: vec![m.credential.parent().unwrap().to_owned()],
            ..FakeSealer::with_tpm2()
        });
        assert!(matches!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Plain { .. }
        ));
        assert!(m.has_plain());
        // Gone at the boot: the plain key still opens the secrets.
        fs::remove_file(&m.credential).unwrap();
        assert!(m.token_opens_with(&m.start(&sealer).unwrap()));
    }

    /// The host secret in memory (an impermanent /var/lib/systemd):
    /// `host` stops and changes nothing; `auto` without a TPM keeps the
    /// key plain.
    #[tokio::test]
    async fn host_stops_when_the_host_secret_is_in_memory() {
        let m = machine("in-memory-host").await;
        m.save_key().await;
        let sealer = Arc::new(FakeSealer {
            in_memory: vec![PathBuf::from("/var/lib/systemd")],
            ..FakeSealer::default()
        });
        let err = m.seal(Sealing::Host, &sealer).await.unwrap_err();
        assert!(err.to_string().contains("/var/lib/systemd"), "{err}");
        assert!(m.has_plain());
        assert!(!m.credential.exists());
        assert!(matches!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Plain { .. }
        ));
        assert!(m.has_plain());
        assert!(!m.credential.exists());
    }

    /// A store that cannot be written (a read-only or immutable /etc):
    /// `auto` keeps the key plain and the start goes on; `host`, asked
    /// for outright, fails.
    #[tokio::test]
    async fn auto_stays_plain_when_the_sealed_key_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt as _;
        if crate::files::is_root() {
            // Root writes in a read-only directory.
            return;
        }
        let m = machine("read-only").await;
        m.save_key().await;
        let store = m.credential.parent().unwrap();
        fs::create_dir(store).unwrap();
        fs::set_permissions(store, fs::Permissions::from_mode(0o500)).unwrap();
        let sealer = Arc::new(FakeSealer::with_tpm2());
        assert_eq!(
            m.seal(Sealing::Auto, &sealer).await.unwrap(),
            Outcome::Plain {
                removed: false,
                kept: None
            }
        );
        assert!(m.has_plain());
        assert!(m.token_opens_with(&m.start(&sealer).unwrap()));
        assert!(m.seal(Sealing::Host, &sealer).await.is_err());
        assert!(m.has_plain());
        fs::set_permissions(store, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Another state directory's sealed key, at the credential this one
    /// is told of: never copied here, never retired there, under any
    /// value; the error says what to do.
    #[tokio::test]
    async fn a_sealed_key_of_another_state_directory_is_never_adopted() {
        let a = machine("foreign-a").await;
        a.save_key().await;
        let sealer = Arc::new(FakeSealer::default());
        a.seal(Sealing::Host, &sealer).await.unwrap();
        let sealed = fs::read(&a.credential).unwrap();
        let b = a._tmp.as_ref().join("other-state");
        fs::create_dir(&b).unwrap();
        for mode in [Sealing::Off, Sealing::Auto, Sealing::Host] {
            let err = seal(&b, &a.credential, mode, sealer.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(err, SealingError::ForeignCredential { .. }),
                "{mode:?}: {err:?}"
            );
            assert!(err.to_string().contains("--credential"), "{err}");
            assert_eq!(fs::read(&a.credential).unwrap(), sealed, "{mode:?}");
            assert!(!b.join(MASTER_KEY_FILE).exists(), "{mode:?}");
            assert!(a.kept_aside().is_empty(), "{mode:?}");
        }
        assert!(a.token_opens_with(&a.start(&sealer).unwrap()));
    }

    /// A secret others may read, as an older server may have left it, is
    /// refused before anything changes: it is never wrapped into a
    /// private file that hides the exposure from the server's own check.
    #[tokio::test]
    async fn a_secret_others_can_read_is_refused_before_anything_is_wrapped() {
        use std::os::unix::fs::PermissionsExt as _;
        let m = machine("exposed").await;
        let legacy = m.state.join("secrets/legacy-token");
        fs::write(&legacy, b"in the clear").unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o640)).unwrap();
        let err = m
            .seal(Sealing::Off, &Arc::new(FakeSealer::default()))
            .await
            .unwrap_err();
        assert!(matches!(err, SealingError::Exposed { .. }), "{err:?}");
        assert_eq!(fs::read(&legacy).unwrap(), b"in the clear");
        let mode = fs::metadata(&legacy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[tokio::test]
    async fn a_running_server_is_never_sealed_under() {
        let m = machine("running").await;
        let _lock = crate::files::state_lock::lock_state(&m.state).unwrap();
        assert!(
            m.seal(Sealing::Off, &Arc::new(FakeSealer::default()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_sealed_key_is_never_kept_in_the_state_directory() {
        let m = machine("inside").await;
        let inside = m.state.join("sealed.cred");
        assert!(
            seal(
                &m.state,
                &inside,
                Sealing::Host,
                Arc::new(FakeSealer::default())
            )
            .await
            .is_err()
        );
        assert!(!inside.exists());
    }

    /// A first start under `host`: the key is sealed straight away and
    /// never written in the clear.
    #[tokio::test]
    async fn a_new_key_sealed_at_once_is_never_plain_on_disk() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-seal-new").await;
        let state = tmp.as_ref().join("state");
        fs::create_dir(&state).unwrap();
        let credential = tmp.as_ref().join("cred");
        let sealer = Arc::new(FakeSealer::default());
        assert_eq!(
            seal(&state, &credential, Sealing::Host, sealer.clone())
                .await
                .unwrap(),
            Outcome::Sealed {
                with: SealedWith::Host,
                now: true,
                kept: None,
            }
        );
        assert!(!state.join(MASTER_KEY_FILE).exists());
        assert!(credential.exists());
        // Started again before the server wrapped anything under it, the
        // key is still known as this directory's.
        assert_eq!(
            seal(&state, &credential, Sealing::Host, sealer.clone())
                .await
                .unwrap(),
            Outcome::Sealed {
                with: SealedWith::Host,
                now: false,
                kept: None,
            }
        );
        assert_eq!(
            seal(
                &tmp.as_ref().join("none"),
                &credential,
                Sealing::Host,
                sealer.clone()
            )
            .await
            .unwrap(),
            Outcome::NothingYet
        );
    }
}
