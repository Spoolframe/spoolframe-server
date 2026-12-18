//! The backup commands (RFC-012), run on the server's machine with the
//! state directory's files: `backup <file>` and `backup open`. A password
//! is prompted for or read from standard input, never taken from an
//! argument, and never logged.
//!
//! Run as root, each command that touches the state directory does so as
//! its owner ([`as_owner`], entered by the caller): nothing there is
//! followed as root. What root asked for outside it, the backup file to
//! read or write, is opened before and linked after, as root.

use std::fs::File;
use std::io::BufRead as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use spoolframe_admin_api::backup::{PASSWORD_WARNING, PHRASE_WARNING};
use sqlx::Connection as _;
use zeroize::Zeroizing;

use super::archive;
use super::owner::AsOwner;
use super::sealed::KdfParams;
use crate::store::audit::NewAuditEvent;
use crate::store::key_saved::SavedBy;

/// Where a password comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordFrom {
    /// Asked for at the terminal, without echo.
    Prompt,
    /// The first line of standard input.
    Stdin,
    /// Made by the server, and printed once (`backup` only).
    Generate,
}

/// One line of standard input, without its line end.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on a blocking thread: inside spawn_blocking (identity_restore), or by password and new_password, which block by design"
)]
fn stdin_line() -> Result<Zeroizing<String>> {
    let mut line = Zeroizing::new(String::new());
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("cannot read the password from standard input")?;
    let trimmed = Zeroizing::new(line.trim_end_matches(['\r', '\n']).to_owned());
    Ok(trimmed)
}

/// A new backup's password, from `from`, checked; and whether it was
/// generated, so it is shown.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn new_password(from: PasswordFrom) -> Result<(Zeroizing<String>, bool)> {
    let password = match from {
        PasswordFrom::Generate => return Ok((archive::generate_password()?, true)),
        PasswordFrom::Stdin => stdin_line()?,
        PasswordFrom::Prompt => {
            eprintln!("{PASSWORD_WARNING}\n");
            let first = Zeroizing::new(
                rpassword::prompt_password("Backup password: ")
                    .context("cannot read the password")?,
            );
            let again = Zeroizing::new(
                rpassword::prompt_password("Again: ").context("cannot read the password")?,
            );
            if *first != *again {
                bail!("the two passwords differ");
            }
            first
        }
    };
    if let Some(why) = archive::weak_password(&password) {
        bail!("{why}; or use --generate-password");
    }
    Ok((password, false))
}

/// An existing backup's password, from `from`.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn password(from: PasswordFrom) -> Result<Zeroizing<String>> {
    match from {
        PasswordFrom::Stdin => stdin_line(),
        _ => Ok(Zeroizing::new(
            rpassword::prompt_password("Backup password: ").context("cannot read the password")?,
        )),
    }
}

/// Acting as `state_dir`'s owner, run as root, until dropped
/// ([`AsOwner`]).
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn as_owner(state_dir: &Path) -> Result<AsOwner> {
    AsOwner::enter(state_dir)
        .with_context(|| format!("cannot act as the owner of {}", state_dir.display()))
}

/// The file `backup <file>` writes, under another name until
/// [`finish`]: made as whoever runs this, where they asked for it.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn partial(file: &Path) -> Result<(archive::Partial, File)> {
    archive::Partial::new(file).with_context(|| format!("cannot write {}", file.display()))
}

/// `backup <file>`: a backup of the server in `state_dir`, which may be
/// running, written to `out`, the [`partial`] file for `file`, its
/// secrets opened with the master key from `keys`. Nothing counts as
/// saved yet: only once [`finish`] has put it in place and said its
/// password does [`record`] say so.
pub async fn create(
    state_dir: &Path,
    keys: &crate::sealing::Keyring,
    out: File,
    file: &Path,
    password: Zeroizing<String>,
) -> Result<archive::Made> {
    eprintln!("Making the backup; its key takes a few seconds and 256 MiB of memory.");
    create_with(state_dir, keys, out, file, password, KdfParams::RECOMMENDED).await
}

/// [`create`], its key made with `params`.
async fn create_with(
    state_dir: &Path,
    keys: &crate::sealing::Keyring,
    out: File,
    file: &Path,
    password: Zeroizing<String>,
    params: KdfParams,
) -> Result<archive::Made> {
    let secrets = archive::Secrets {
        keys: keys.clone(),
        endpoint_id: None,
    };
    let made = archive::create_into(state_dir, secrets, out, file, password, params)
        .await
        .with_context(|| format!("cannot back up {}", state_dir.display()))?;
    Ok(made)
}

/// `backup <file>` done: the [`partial`] file `made` was written to, in
/// place as `file`; and the password, if `shown`.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn finish(
    partial: archive::Partial,
    file: &Path,
    made: &archive::Made,
    shown: Option<Zeroizing<String>>,
) -> Result<()> {
    partial
        .finish()
        .with_context(|| format!("cannot write {}", file.display()))?;
    println!(
        "Backup written to {} ({} bytes).",
        file.display(),
        made.size
    );
    if let Some(password) = shown {
        println!("Its password, shown only now: {}", password.as_str());
    }
    println!("Keep the file and its password apart: together they open everything.");
    Ok(())
}

/// `backup <file>` recorded, once [`finish`] put `made` in place as
/// `file`: the key counts as saved (so `auto` may seal it), and the
/// backup is in the audit list. A failure is said, not fatal: the file
/// is there.
pub async fn record(state_dir: &Path, made: &archive::Made, file: &Path) {
    if let Err(e) = record_saved(state_dir, &made.endpoint_id, file).await {
        eprintln!("The backup is made, but the server could not record it: {e:#}");
    }
}

/// Record a backup made here in the database: the key saved, and the
/// audit list. A database an older server left, without the table, is
/// left as it is: that server shows no banner.
async fn record_saved(state_dir: &Path, endpoint_id: &str, file: &Path) -> Result<()> {
    let key: spoolframe_protocol::EndpointKey = endpoint_id
        .parse()
        .with_context(|| format!("{endpoint_id:?} is not the key's"))?;
    let mut conn = crate::store::connect_existing(state_dir).await?;
    let now = crate::store::now();
    crate::store::key_saved::mark_key_saved_if_table(&mut conn, &key, SavedBy::Backup, now).await?;
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The CLI signs in as no one: the actor is the CLI, as its invites'.
    let event = NewAuditEvent {
        actor: "cli",
        client: "cli",
        action: "backup.create",
        target: Some(&name),
        outcome: "ok",
    };
    crate::store::audit::record_audit(&mut conn, now, event).await?;
    conn.close().await?;
    Ok(())
}

/// `backup open <file> <directory>`: the backup's files, checked, in a
/// new `directory` (mode 0700), for taking one out by hand. Nothing is
/// left there if the backup does not open.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn open(file: &Path, directory: &Path, from: PasswordFrom) -> Result<()> {
    let password = password(from)?;
    archive::new_private_dir(directory).with_context(|| {
        format!(
            "cannot make {} (it must not exist yet)",
            directory.display()
        )
    })?;
    match archive::open(file, password.as_bytes(), directory) {
        Ok(manifest) => {
            println!(
                "Opened a backup of {} made by spoolframe-server {} into {}:",
                manifest.endpoint_id,
                manifest.server_version,
                directory.display()
            );
            for entry in manifest.files {
                println!("  {} ({} bytes)", entry.path, entry.size);
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(directory);
            Err(e).with_context(|| format!("cannot open {}", file.display()))
        }
    }
}

/// The backup `file`, open to read: as the caller, since root may name a
/// file the server's user cannot read.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn open_backup(file: &Path) -> Result<File> {
    File::open(file).with_context(|| format!("cannot restore {}", file.display()))
}

/// `restore <file>`: the backup, open as `backup` ([`open_backup`]), as
/// the state directory, with the server stopped; what was there moved
/// aside with `replace`. `credential` is where the sealed master key is
/// kept, which may be what opens the copy moved aside.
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
    credential: &Path,
) -> Result<()> {
    eprintln!("Checking the backup; its key takes a few seconds and 256 MiB of memory.");
    let restored = super::restore::restore(backup, file, password, state_dir, replace)
        .with_context(|| format!("cannot restore {}", file.display()))?;
    let manifest = &restored.manifest;
    println!(
        "Restored the server {} (backed up by spoolframe-server {}) into {}.",
        manifest.endpoint_id,
        manifest.server_version,
        state_dir.display()
    );
    if let Some(aside) = &restored.moved_aside {
        println!("What was there is kept in {}.", aside.display());
        if let Some(key) = kept_copy_key(aside, credential) {
            println!("{key}");
        }
    }
    println!(
        "Its secrets are wrapped under a new master key, a plain file until sealing (RFC-013) \
         seals it to this machine at the next start: `spoolframe-server secrets seal`, as root, \
         which the NixOS module runs before each start."
    );
    println!(
        "The config file is not in a backup: put yours in place. Never run this server and \
         the one backed up at the same time: two servers with one identity confuse every app."
    );
    Ok(())
}

/// What opens the secrets in `aside`, a copy a restore moved aside: the
/// plain master key kept with it, or else the sealed one at `credential`,
/// which the next `secrets seal` keeps beside the new one. `None` when
/// nothing there is wrapped.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn kept_copy_key(aside: &Path, credential: &Path) -> Option<String> {
    let plain = aside.join(crate::sealing::MASTER_KEY_FILE);
    if plain.exists() {
        return Some(format!(
            "Its secrets open with the master key kept with it, {}.",
            plain.display()
        ));
    }
    crate::sealing::any_wrapped(aside).ok().flatten()?;
    Some(format!(
        "Its secrets are wrapped under the sealed master key {0}, which only this machine \
     opens: the next `spoolframe-server secrets seal` keeps it beside the new one, as \
     {0}.<time>.old. Keep that file as long as you keep {1}.",
        credential.display(),
        aside.display()
    ))
}

/// `identity phrase`: the server's recovery phrase, with its server id
/// and fingerprint. Read from the key file, opened with the master key
/// from `keys`; nothing is made or logged.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn identity_phrase(state_dir: &Path, keys: &crate::sealing::Keyring) -> Result<()> {
    let key = crate::identity::load_existing(state_dir, keys)?
        .with_context(|| format!("there is no server key in {}", state_dir.display()))?;
    let server_id =
        crate::identity::read_server_id_text(state_dir).unwrap_or_else(|| "(none yet)".into());
    let words = super::phrase::words(&key);
    println!("{PHRASE_WARNING}\n");
    for (i, word) in words.iter().enumerate() {
        println!("{:>2}. {word}", i + 1);
    }
    println!();
    println!("Server id:   {server_id}");
    println!("Fingerprint: {}", crate::identity::fingerprint(&key));
    println!("Restore with: spoolframe-server identity restore");
    Ok(())
}

/// `identity restore`: the key the recovery phrase writes down, and the
/// server id, written to the state directory with the server stopped. A
/// different key or id there already is kept beside it, and only with
/// `replace`. The phrase and the id are typed at prompts, or are the
/// first two lines of standard input with `stdin`. `sealed` is what became
/// of the sealed master key, looked for before acting as the owner.
pub async fn identity_restore(
    state_dir: &Path,
    stdin: bool,
    replace: bool,
    sealed: &crate::sealing::Delivery,
) -> Result<()> {
    // Held until the identity is written: no server starts meanwhile.
    let lock = {
        let state_dir = state_dir.to_owned();
        crate::files::run_blocking(move || -> Result<_> {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = crate::files::make_private_dir(&state_dir);
            made.with_context(|| format!("cannot make {}", state_dir.display()))?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let lock = super::restore::lock_state(&state_dir);
            Ok(lock?)
        })
        .await?
    };
    let phrase = if stdin {
        crate::files::run_blocking(stdin_line).await?
    } else {
        tokio::task::spawn_blocking(|| {
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let typed = rpassword::prompt_password("Recovery phrase (24 words): ");
            typed.map(Zeroizing::new)
        })
        .await?
        .context("cannot read the phrase")?
    };
    let key = super::phrase::key(&phrase)?;
    drop(phrase);
    let server_id = if stdin {
        crate::files::run_blocking(stdin_line).await?.to_string()
    } else {
        eprint!("Server id (printed beside the words): ");
        tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let read = std::io::stdin().lock().read_line(&mut line);
            read.map(|_| line)
        })
        .await??
    };
    let server_id = spoolframe_protocol::ServerId::parse(server_id.trim())
        .context("that is not a server id")?;
    // The lock goes with the write: dropped while it runs, this future
    // does not let a server start, or another restore in, before the key
    // and the id are whole. It comes back for the phrase's mark.
    let _lock = {
        let (state_dir, key, server_id, sealed) = (
            state_dir.to_owned(),
            key.clone(),
            server_id.clone(),
            sealed.clone(),
        );
        crate::files::run_blocking(move || {
            write_identity(&state_dir, &key, Some(&server_id), replace, &sealed).map(|()| lock)
        })
        .await?
    };
    mark_phrase_saved(state_dir, &key).await?;
    println!(
        "Restored the server key {} with fingerprint {}, and server id {server_id}.",
        key.public(),
        crate::identity::fingerprint(&key)
    );
    println!(
        "Apps that pinned this server connect again without pairing. Accounts, watch state \
         and settings come back only from a backup."
    );
    Ok(())
}

/// `identity new --replace`: a new identity key for the server in
/// `state_dir`, with the server stopped, keeping its data and its server
/// id. The old key is kept aside, never removed; secrets wrapped under a
/// master key that is not here are kept aside too, and a new master key
/// made. The new key is not saved yet, so the backup banner asks for it.
/// Without `replace`, refused, and nothing changes.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn identity_new(
    state_dir: &Path,
    replace: bool,
    sealed: &crate::sealing::Delivery,
) -> Result<()> {
    if !replace {
        bail!(
            "`identity new` gives this server a new identity: every app that pinned it is asked \
             to approve the change, and paired servers must pair again. Nothing was changed. \
             Give --replace to do it (the old key is kept aside, never removed); or keep the \
             identity: restore a backup (`spoolframe-server restore <file>`), or the key from \
             its recovery phrase (`spoolframe-server identity restore`)"
        );
    }
    crate::files::make_private_dir(state_dir)
        .with_context(|| format!("cannot make {}", state_dir.display()))?;
    // Held until the key is written: no server starts meanwhile.
    let _lock = super::restore::lock_state(state_dir)?;
    let key = iroh::SecretKey::generate();
    // `None`: the server id stays, so app passkeys still name this server.
    write_identity(state_dir, &key, None, true, sealed)?;
    let server_id = crate::identity::read_server_id_text(state_dir)
        .unwrap_or_else(|| "(made at the next start)".into());
    println!(
        "Made a new server key {} with fingerprint {}; the server id {server_id} is kept.",
        key.public(),
        crate::identity::fingerprint(&key)
    );
    println!(
        "What changes: apps that pinned this server see its identity changed, and ask to \
         approve the new one; paired servers must pair again. Secrets kept aside above, if \
         any (the Plex sign-in, OIDC client secrets), must be set again. Save the new key: \
         make a backup, or write down `spoolframe-server identity phrase`."
    );
    Ok(())
}

/// Record that `key`, restored from its phrase, is saved: the operator
/// holds the phrase, so the banner does not ask for it again and `auto`
/// may seal. The database is made if there is none yet, as the server's
/// first start would make it.
async fn mark_phrase_saved(state_dir: &Path, key: &iroh::SecretKey) -> Result<()> {
    let store = crate::store::Store::open(state_dir)
        .await
        .with_context(|| format!("cannot open the database in {}", state_dir.display()))?;
    let marked = store
        .mark_key_saved(
            &spoolframe_protocol::EndpointKey::from_bytes(*key.public().as_bytes()),
            SavedBy::Phrase,
        )
        .await;
    store.close().await;
    marked.context("cannot record that the key is saved")
}

/// Write `key` and `server_id` (when given; `None` leaves the one there)
/// into `state_dir`, which exists, as the server writes them: the key
/// wrapped under the master key there (RFC-013), or a new one when there
/// is none. One that differs is replaced in place, never removed first
/// ([`crate::identity::replace_keeping`]). Secrets wrapped under a sealed master key that
/// `sealed` says is there but was not opened are never moved: they would
/// be kept aside from the only key that opens them.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on a blocking thread: inside spawn_blocking (identity_restore), or by identity_new, which blocks by design"
)]
fn write_identity(
    state_dir: &Path,
    key: &iroh::SecretKey,
    server_id: Option<&spoolframe_protocol::ServerId>,
    replace: bool,
    sealed: &crate::sealing::Delivery,
) -> Result<()> {
    use crate::identity::{KEY_FILE, SERVER_ID_FILE};
    use crate::sealing::Delivery;
    let master = crate::sealing::find(state_dir, sealed)?;
    // Without a master key, what is wrapped here: looked for once.
    let wrapped_here = match master {
        Some(_) => Vec::new(),
        None => crate::sealing::wrapped_files(state_dir)?,
    };
    // A sealed key that opened is the master key: only one that did not,
    // or that only root opens, stops a restore over what it may open.
    if !matches!(sealed, Delivery::Absent)
        && let Some(wrapped) = wrapped_here.first()
    {
        match sealed {
            Delivery::Absent | Delivery::Opened(_) => {
                unreachable!("no master key, and not absent")
            }
            Delivery::DoesNotOpen { path, why } => bail!(
                "{} is wrapped, and the sealed master key {} does not open here ({why}). \
             Nothing was changed: what it may open is not set aside. If the TPM was cleared \
             or the host key lost for good, move {} out of {} (keep it) and run this again",
                wrapped.display(),
                path.display(),
                path.display(),
                path.parent().unwrap_or(path).display()
            ),
            Delivery::NotRoot { path } => bail!(
                "{} is wrapped, and only root opens the sealed master key {}: run this as root \
             (sudo). Nothing was changed",
                wrapped.display(),
                path.display()
            ),
        }
    }
    // Checked first, so nothing is written if either is refused.
    let mut aside = Vec::new();
    let names = [KEY_FILE, SERVER_ID_FILE];
    for name in names
        .into_iter()
        .take(if server_id.is_some() { 2 } else { 1 })
    {
        let path = state_dir.join(name);
        let there = match std::fs::read(&path) {
            Ok(there) => Zeroizing::new(there),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let same = match name {
            // The key, unwrapped: 32 raw bytes, which may end in any byte.
            // One that cannot be opened here is not known to be the same;
            // one a newer server wrapped is said so.
            KEY_FILE => match (&master, crate::sealing::is_wrapped(&there)) {
                (_, false) => there[..] == key.to_bytes(),
                (Some(master), true) => match master.unwrap(KEY_FILE, &there) {
                    Ok(plain) => plain[..] == key.to_bytes(),
                    Err(e @ crate::sealing::UnwrapError::NewerFormat(_)) => {
                        return Err(crate::sealing::SealingError::from_unwrap(&path, e).into());
                    }
                    Err(crate::sealing::UnwrapError::WrongKey) => false,
                },
                (None, true) => false,
            },
            // Text, which an editor may have ended with a line end.
            _ => server_id.is_some_and(|id| there.trim_ascii_end() == id.as_str().as_bytes()),
        };
        match (same, replace) {
            (true, _) => {}
            (false, false) => bail!(
                "{} holds another server's identity, or one sealed away from this command; \
             give --replace to keep it aside and write this one",
                path.display()
            ),
            (false, true) => aside.push(path),
        }
    }
    let now = crate::store::now();
    // Secrets wrapped under a master key this command cannot open (a
    // cleared TPM): kept aside, so the new key starts clean.
    let unsealable: Vec<_> = wrapped_here
        .into_iter()
        .filter(|path| !aside.contains(path))
        .collect();
    if !unsealable.is_empty() && !replace {
        bail!(
            "the secrets in {} are wrapped under a master key that is not here (no master.key, \
         and no sealed one): give --replace to keep them aside (the Plex sign-in and other \
         secrets are then set again)",
            state_dir.display()
        );
    }
    if !unsealable.is_empty() {
        let kept = state_dir.join(format!("unsealable-{now}"));
        super::archive::new_private_dir(&kept)
            .with_context(|| format!("cannot make {}", kept.display()))?;
        for path in &unsealable {
            let to = kept.join(path.strip_prefix(state_dir).unwrap_or(path));
            if let Some(parent) = to.parent() {
                crate::files::make_private_dir(parent)?;
            }
            std::fs::rename(path, &to)
                .with_context(|| format!("cannot move {} aside", path.display()))?;
        }
        crate::files::sync_dir(state_dir)
            .with_context(|| format!("cannot sync {}", state_dir.display()))?;
        println!(
            "Kept {} secret(s) that cannot be opened here in {}; set them again.",
            unsealable.len(),
            kept.display()
        );
    }
    // The master key there, or a new one: nothing it cannot open is left
    // but the key about to be replaced, which `key_or_create` would count.
    let master = match master {
        Some(master) => master,
        None => {
            let made = crate::sealing::MasterKey::generate()?;
            crate::sealing::write_plain(state_dir, &made)?;
            made
        }
    };
    let plain = Zeroizing::new(key.to_bytes());
    let key_bytes = master.wrap(KEY_FILE, plain.as_ref())?;
    let mut writes = vec![(KEY_FILE, key_bytes)];
    if let Some(server_id) = server_id {
        writes.push((SERVER_ID_FILE, server_id.as_str().as_bytes().to_vec()));
    }
    // Each in place at once: the old one linked aside and the new one
    // renamed over it, so the state directory never lacks an identity a
    // start would make anew.
    for (name, bytes) in writes {
        let path = state_dir.join(name);
        if aside.contains(&path) {
            let kept = path.with_extension(format!(
                "{}.replaced-{now}",
                path.extension().unwrap_or_default().to_string_lossy()
            ));
            let kept = crate::identity::replace_keeping(&path, &bytes, kept)
                .with_context(|| format!("cannot replace {}", path.display()))?;
            println!("Kept the one that was there as {}.", kept.display());
        } else if !path.exists() {
            crate::identity::write_new(&path, &bytes)
                .with_context(|| format!("cannot write {}", path.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;
    use crate::sealing::Delivery;

    /// A key whose last byte reads as white space, on disk already, is
    /// the same key: it is not taken for another server's.
    #[tokio::test]
    async fn the_same_key_ending_in_a_space_byte_is_the_same_identity() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-raw").await;
        let mut bytes = [7u8; 32];
        bytes[31] = b' ';
        let key = iroh::SecretKey::from_bytes(&bytes);
        std::fs::write(tmp.as_ref().join(crate::identity::KEY_FILE), key.to_bytes()).unwrap();
        let server_id = spoolframe_protocol::ServerId::from_bytes(
            [1; spoolframe_protocol::server_id::SERVER_ID_BYTES],
        );
        write_identity(
            tmp.as_ref(),
            &key,
            Some(&server_id),
            false,
            &Delivery::Absent,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(tmp.as_ref().join(crate::identity::KEY_FILE)).unwrap(),
            bytes
        );
    }

    /// What `identity new` must leave alone: the database's files and
    /// the server id, by name.
    fn data_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with(crate::store::DB_FILE) || n == crate::identity::SERVER_ID_FILE
            })
            .map(|n| (n.clone(), std::fs::read(dir.join(&n)).unwrap()))
            .collect();
        found.sort();
        found
    }

    /// A server that ran, its key lost: users in its database, its
    /// server id beside it.
    async fn lost_key(test: &str) -> spoolframe_test_dir::TestDir {
        let tmp =
            spoolframe_test_dir::TestDir::new(&format!("spoolframe-identity-new-{test}")).await;
        let store = crate::store::Store::open(tmp.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        store
            .add_user("alice", None, "$argon2id$x", spoolframe_types::Role::Admin)
            .await
            .unwrap();
        store.close().await;
        crate::identity::load_or_create_server_id(tmp.as_ref()).unwrap();
        tmp
    }

    /// The way on for a key lost with no backup or phrase: a new key, the
    /// data and the server id as they were, the server able to start, and
    /// the new key not yet saved, so the banner asks for it.
    #[tokio::test]
    async fn identity_new_gives_a_server_that_lost_its_key_a_new_one_and_keeps_its_data() {
        let tmp = lost_key("lost").await;
        let dir = tmp.as_ref();
        let before = data_of(dir);
        assert!(crate::identity::refuse_lost(dir).is_err());
        identity_new(dir, true, &Delivery::Absent).unwrap();
        assert_eq!(data_of(dir), before);
        crate::identity::refuse_lost(dir).unwrap();
        let keys = crate::sealing::Keyring::Find(Delivery::Absent);
        let key = crate::identity::load_or_create(dir, &keys).unwrap();
        let store = crate::store::Store::open(dir)
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let saved = store
            .key_saved(&spoolframe_protocol::EndpointKey::from_bytes(
                *key.public().as_bytes(),
            ))
            .await
            .unwrap();
        store.close().await;
        assert_eq!(saved, None);
    }

    /// A key there is kept aside, never removed, and the new one differs.
    #[tokio::test]
    async fn identity_new_keeps_the_old_key_aside() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-new-aside").await;
        let dir = tmp.as_ref();
        let keys = crate::sealing::Keyring::Find(Delivery::Absent);
        let old = crate::identity::load_or_create(dir, &keys).unwrap();
        let id = crate::identity::load_or_create_server_id(dir).unwrap();
        let old_file = std::fs::read(dir.join(crate::identity::KEY_FILE)).unwrap();
        identity_new(dir, true, &Delivery::Absent).unwrap();
        let kept: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains("endpoint.key.replaced-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).unwrap(), old_file);
        let new = crate::identity::load_or_create(dir, &keys).unwrap();
        assert_ne!(new.public(), old.public());
        assert_eq!(crate::identity::load_or_create_server_id(dir).unwrap(), id);
    }

    /// Without --replace: refused, and nothing is written.
    #[tokio::test]
    async fn identity_new_without_replace_changes_nothing() {
        let tmp = lost_key("refused").await;
        let dir = tmp.as_ref();
        let listing = |dir: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let (before, names) = (data_of(dir), listing(dir));
        let err = identity_new(dir, false, &Delivery::Absent).unwrap_err();
        assert!(err.to_string().contains("--replace"), "{err}");
        assert_eq!(data_of(dir), before);
        assert_eq!(listing(dir), names);
    }

    fn server_id() -> spoolframe_protocol::ServerId {
        spoolframe_protocol::ServerId::from_bytes(
            [1; spoolframe_protocol::server_id::SERVER_ID_BYTES],
        )
    }

    /// RFC-013: on an empty state directory the key is written wrapped,
    /// under a new master key, and reads back as the same key.
    #[tokio::test]
    async fn identity_restore_wraps_the_key_under_a_new_master_key() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-wrap").await;
        let key = iroh::SecretKey::from_bytes(&[4u8; 32]);
        write_identity(
            tmp.as_ref(),
            &key,
            Some(&server_id()),
            false,
            &Delivery::Absent,
        )
        .unwrap();
        let on_disk = std::fs::read(tmp.as_ref().join(crate::identity::KEY_FILE)).unwrap();
        assert!(crate::sealing::is_wrapped(&on_disk));
        assert!(crate::sealing::plain(tmp.as_ref()).unwrap().is_some());
        assert_eq!(
            crate::identity::load_or_create(tmp.as_ref(), &Default::default())
                .unwrap()
                .public(),
            key.public()
        );
        // The same key again is the same identity, wrapped or not.
        write_identity(
            tmp.as_ref(),
            &key,
            Some(&server_id()),
            false,
            &Delivery::Absent,
        )
        .unwrap();
    }

    /// An identity key a newer server wrapped is said so, not taken for
    /// another server's, and is left as it is, even with --replace.
    #[tokio::test]
    async fn identity_restore_over_a_newer_format_says_a_newer_server_wrote_it() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-newer").await;
        let dir = tmp.as_ref();
        let key = crate::identity::load_or_create(dir, &Default::default()).unwrap();
        let path = dir.join(crate::identity::KEY_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[4] += 1;
        crate::files::replace_private(&path, &bytes).unwrap();
        for replace in [false, true] {
            let err = write_identity(dir, &key, Some(&server_id()), replace, &Delivery::Absent)
                .unwrap_err()
                .to_string();
            assert!(err.contains("newer server"), "{err}");
            assert!(!err.contains("another server"), "{err}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    /// Secrets wrapped under a master key that is not here (a cleared
    /// TPM) are kept aside only with --replace, and the key is written
    /// under a new master key.
    #[tokio::test]
    async fn identity_restore_keeps_aside_what_it_cannot_open_only_when_told() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-unsealable").await;
        let dir = tmp.as_ref();
        crate::identity::load_or_create(dir, &Default::default()).unwrap();
        crate::config::secrets::Secrets::new(dir)
            .set("plex-token", "abc")
            .await
            .unwrap();
        std::fs::remove_file(dir.join(crate::sealing::MASTER_KEY_FILE)).unwrap();
        let key = iroh::SecretKey::from_bytes(&[6u8; 32]);
        assert!(write_identity(dir, &key, Some(&server_id()), false, &Delivery::Absent).is_err());
        assert!(dir.join("secrets/plex-token").exists());
        write_identity(dir, &key, Some(&server_id()), true, &Delivery::Absent).unwrap();
        assert!(!dir.join("secrets/plex-token").exists());
        assert_eq!(
            crate::sealing::prepare(dir, &Delivery::Absent)
                .unwrap()
                .sealed_with(),
            None
        );
        assert_eq!(
            crate::identity::load_or_create(dir, &Default::default())
                .unwrap()
                .public(),
            key.public()
        );
    }

    /// A state directory whose master key is sealed, as identity restore
    /// sees it when it cannot open that key.
    async fn sealed_away(test: &str) -> (spoolframe_test_dir::TestDir, Vec<Vec<u8>>) {
        let tmp = spoolframe_test_dir::TestDir::new(test).await;
        let dir = tmp.as_ref();
        crate::identity::load_or_create(dir, &Default::default()).unwrap();
        crate::config::secrets::Secrets::new(dir)
            .set("plex-token", "abc")
            .await
            .unwrap();
        std::fs::remove_file(dir.join(crate::sealing::MASTER_KEY_FILE)).unwrap();
        let files = [crate::identity::KEY_FILE, "secrets/plex-token"]
            .map(|f| std::fs::read(dir.join(f)).unwrap())
            .to_vec();
        (tmp, files)
    }

    fn unchanged(dir: &Path, files: &[Vec<u8>]) {
        for (name, before) in [crate::identity::KEY_FILE, "secrets/plex-token"]
            .iter()
            .zip(files)
        {
            assert_eq!(&std::fs::read(dir.join(name)).unwrap(), before, "{name}");
        }
    }

    /// Run as root, with a sealed key that does not open: nothing is set
    /// aside, even with --replace, and the error says what to move.
    #[tokio::test]
    async fn identity_restore_never_sets_aside_what_a_sealed_key_may_open() {
        let (tmp, files) = sealed_away("spoolframe-identity-sealed-fails").await;
        let dir = tmp.as_ref();
        let sealed = Delivery::DoesNotOpen {
            path: dir.join("credstore/spoolframe-master-key"),
            why: "the TPM2 does not know this key".into(),
        };
        let key = iroh::SecretKey::from_bytes(&[6u8; 32]);
        let err = write_identity(dir, &key, Some(&server_id()), true, &sealed).unwrap_err();
        assert!(err.to_string().contains("move "), "{err}");
        unchanged(dir, &files);
        assert!(!dir.join(crate::sealing::MASTER_KEY_FILE).exists());
    }

    /// Not run as root, with a sealed key there: nothing is set aside,
    /// and the error says to run it as root.
    #[tokio::test]
    async fn identity_restore_not_as_root_with_a_sealed_key_says_to_run_as_root() {
        let (tmp, files) = sealed_away("spoolframe-identity-sealed-user").await;
        let dir = tmp.as_ref();
        let sealed = Delivery::NotRoot {
            path: dir.join("credstore/spoolframe-master-key"),
        };
        let key = iroh::SecretKey::from_bytes(&[6u8; 32]);
        let err = write_identity(dir, &key, Some(&server_id()), true, &sealed).unwrap_err();
        assert!(err.to_string().contains("as root"), "{err}");
        unchanged(dir, &files);
    }

    /// The note on a copy a restore kept aside names the key that opens
    /// it: its own plain one, or the sealed one and its `.old` name.
    #[tokio::test]
    async fn a_kept_copy_names_the_key_that_opens_it() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-kept-copy").await;
        let aside = tmp.as_ref();
        let credential = Path::new("/etc/credstore.encrypted/spoolframe-master-key");
        assert_eq!(kept_copy_key(aside, credential), None);
        crate::identity::load_or_create(aside, &Default::default()).unwrap();
        let note = kept_copy_key(aside, credential).unwrap();
        assert!(note.contains("master.key"), "{note}");
        std::fs::remove_file(aside.join(crate::sealing::MASTER_KEY_FILE)).unwrap();
        let note = kept_copy_key(aside, credential).unwrap();
        assert!(
            note.contains("/etc/credstore.encrypted/spoolframe-master-key.<time>.old"),
            "{note}"
        );
    }

    /// `backup <file>` counts the key as saved only once the file is in
    /// place: a backup that is made but never linked where it was asked
    /// for is no copy of the key, and `auto` must not seal on it.
    #[tokio::test]
    async fn a_backup_counts_the_key_saved_only_once_it_is_in_place() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-cli-backup-saved").await;
        let state = tmp.as_ref().join("state");
        crate::files::make_private_dir(&state).unwrap();
        crate::store::Store::open(&state)
            .await
            .unwrap()
            .close()
            .await;
        let key = crate::identity::load_or_create(&state, &Default::default()).unwrap();
        async fn is_saved(state: &Path, id: &str) -> bool {
            let store = crate::store::Store::open(state)
                .await
                .unwrap()
                .with_clock(crate::clock::Clock::frozen());
            let saved = store.key_saved(&id.parse().unwrap()).await.unwrap();
            store.close().await;
            saved.is_some()
        }
        let id = key.public().to_string();
        let file = tmp.as_ref().join("backup.zip");
        let (partial, out) = partial(&file).unwrap();
        let password = Zeroizing::new("a long backup password".to_owned());
        let made = create_with(
            &state,
            &Default::default(),
            out,
            &file,
            password,
            KdfParams::TEST,
        )
        .await
        .unwrap();
        assert!(!is_saved(&state, &id).await);
        finish(partial, &file, &made, None).unwrap();
        record(&state, &made, &file).await;
        assert!(file.exists());
        assert!(is_saved(&state, &id).await);
    }

    /// Two `identity restore --replace` in one second each keep the
    /// identity that was there: the second never writes over the first's.
    #[tokio::test]
    async fn identity_restore_never_writes_over_an_identity_kept_before() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-kept-twice").await;
        let dir = tmp.as_ref();
        let now = crate::store::now();
        for t in now - 1..now + 30 {
            std::fs::write(
                dir.join(format!("endpoint.key.replaced-{t}")),
                b"kept before",
            )
            .unwrap();
        }
        let old = iroh::SecretKey::from_bytes(&[8u8; 32]);
        write_identity(dir, &old, Some(&server_id()), false, &Delivery::Absent).unwrap();
        let new = iroh::SecretKey::from_bytes(&[9u8; 32]);
        write_identity(dir, &new, Some(&server_id()), true, &Delivery::Absent).unwrap();
        let mut kept_old = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.starts_with("endpoint.key.replaced-") {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            if bytes != b"kept before" {
                kept_old += 1;
                let master = crate::sealing::plain(dir).unwrap().unwrap();
                let plain = master.unwrap(crate::identity::KEY_FILE, &bytes).unwrap();
                assert_eq!(plain[..], old.to_bytes());
            }
        }
        assert_eq!(kept_old, 1);
    }

    /// The key with a line end after it is not the key file the server
    /// writes, so it is another identity's.
    #[tokio::test]
    async fn the_key_with_a_line_end_after_it_is_not_the_same_identity() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-identity-raw-nl").await;
        let key = iroh::SecretKey::from_bytes(&[9u8; 32]);
        let mut there = key.to_bytes().to_vec();
        there.push(b'\n');
        std::fs::write(tmp.as_ref().join(crate::identity::KEY_FILE), there).unwrap();
        let server_id = spoolframe_protocol::ServerId::from_bytes(
            [1; spoolframe_protocol::server_id::SERVER_ID_BYTES],
        );
        assert!(
            write_identity(
                tmp.as_ref(),
                &key,
                Some(&server_id),
                false,
                &Delivery::Absent
            )
            .is_err()
        );
    }
}
