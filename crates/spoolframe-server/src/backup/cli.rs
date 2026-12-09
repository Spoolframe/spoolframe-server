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
pub fn new_password(from: PasswordFrom) -> Result<(Zeroizing<String>, bool)> {
    let password = match from {
        PasswordFrom::Generate => return Ok((archive::generate_password(), true)),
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
pub fn as_owner(state_dir: &Path) -> Result<AsOwner> {
    AsOwner::enter(state_dir)
        .with_context(|| format!("cannot act as the owner of {}", state_dir.display()))
}

/// The file `backup <file>` writes, under another name until
/// [`finish`]: made as whoever runs this, where they asked for it.
pub fn partial(file: &Path) -> Result<(archive::Partial, File)> {
    archive::Partial::new(file).with_context(|| format!("cannot write {}", file.display()))
}

/// `backup <file>`: a backup of the server in `state_dir`, which may be
/// running, written to `out`, the [`partial`] file for `file`. The key
/// then counts as saved, and the backup is in the audit list.
/// secrets opened with the master key from `keys`. Nothing counts as
/// saved yet: only once [`finish`] has put it in place and said its
/// password does [`record`] say so.
pub async fn create(
    state_dir: &Path,
    out: File,
    file: &Path,
    password: Zeroizing<String>,
) -> Result<archive::Made> {
    eprintln!("Making the backup; its key takes a few seconds and 256 MiB of memory.");
    let made = archive::create_into(state_dir, out, file, password, KdfParams::RECOMMENDED)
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
    let made = archive::create_into(state_dir, secrets, out, file, password, params)
        .await
        .with_context(|| format!("cannot back up {}", state_dir.display()))?;
    Ok(made)
}

/// `backup <file>` done: the [`partial`] file `made` was written to, in
/// place as `file`; and the password, if `shown`.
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
    let mut conn = crate::store::connect_existing(state_dir).await?;
    let now = crate::store::now();
    let has_table: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master \
         WHERE type = 'table' AND name = 'identity_key_saved')",
    )
    .fetch_one(&mut conn)
    .await?;
    if has_table {
        crate::store::key_saved::mark_key_saved(&mut conn, endpoint_id, SavedBy::Backup, now)
            .await?;
    }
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
pub fn open_backup(file: &Path) -> Result<File> {
    File::open(file).with_context(|| format!("cannot restore {}", file.display()))
}

/// `restore <file>`: the backup, open as `backup` ([`open_backup`]), as
/// the state directory, with the server stopped; what was there moved
/// aside with `replace`.
pub fn restore(
    backup: File,
    file: &Path,
    password: &[u8],
    state_dir: &Path,
    replace: bool,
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
    }
    println!(
        "The config file is not in a backup: put yours in place. Never run this server and \
         the one backed up at the same time: two servers with one identity confuse every app."
    );
    Ok(())
}

/// `identity phrase`: the server's recovery phrase, with its server id
/// and fingerprint. Read from the key file; nothing is made or logged.
pub fn identity_phrase(state_dir: &Path) -> Result<()> {
    let key = crate::identity::load_existing(state_dir)?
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
/// first two lines of standard input with `stdin`.
pub fn identity_restore(state_dir: &Path, stdin: bool, replace: bool) -> Result<()> {
pub async fn identity_restore(
    crate::files::make_private_dir(state_dir)
        .with_context(|| format!("cannot make {}", state_dir.display()))?;
    // Held until the identity is written: no server starts meanwhile.
    let _lock = super::restore::lock_state(state_dir)?;
    let phrase = if stdin {
        stdin_line()?
    } else {
        Zeroizing::new(
            rpassword::prompt_password("Recovery phrase (24 words): ")
                .context("cannot read the phrase")?,
        )
    };
    let key = super::phrase::key(&phrase)?;
    drop(phrase);
    let server_id = if stdin {
        stdin_line()?.to_string()
    } else {
        eprint!("Server id (printed beside the words): ");
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    let server_id = spoolframe_protocol::ServerId::parse(server_id.trim())
        .context("that is not a server id")?;
    write_identity(state_dir, &key, &server_id, replace)?;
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

/// Write `key` and `server_id` into `state_dir`, which exists, as the
/// server writes them ([`crate::identity::write_new`]).
/// Record that `key`, restored from its phrase, is saved: the operator
/// holds the phrase, so the banner does not ask for it again and `auto`
/// may seal. The database is made if there is none yet, as the server's
/// first start would make it.
async fn mark_phrase_saved(state_dir: &Path, key: &iroh::SecretKey) -> Result<()> {
    let store = crate::store::Store::open(state_dir)
        .await
        .with_context(|| format!("cannot open the database in {}", state_dir.display()))?;
    let marked = store
        .mark_key_saved(&key.public().to_string(), SavedBy::Phrase)
        .await;
    store.close().await;
    marked.context("cannot record that the key is saved")
}

fn write_identity(
    state_dir: &Path,
    key: &iroh::SecretKey,
    server_id: &spoolframe_protocol::ServerId,
    replace: bool,
) -> Result<()> {
    let key_bytes = Zeroizing::new(key.to_bytes());
    let files: [(&str, &[u8]); 2] = [
        (crate::identity::KEY_FILE, key_bytes.as_ref()),
        (
            crate::identity::SERVER_ID_FILE,
            server_id.as_str().as_bytes(),
        ),
    ];
    // Checked first, so nothing is written if either is refused.
    let mut aside = Vec::new();
    for (name, bytes) in files {
        let path = state_dir.join(name);
        // The key file is 32 raw bytes, which may end in any byte; only
        // the server id is text, which an editor may have ended with a
        // line end.
        let same = |there: &[u8]| match name {
            crate::identity::SERVER_ID_FILE => there.trim_ascii_end() == bytes,
            _ => there == bytes,
        };
        match std::fs::read(&path) {
            Ok(there) if same(&there) => {}
            Ok(_) if !replace => bail!(
                "{} holds another server's identity; give --replace to keep it aside and \
                 write this one",
                path.display()
            ),
            Ok(_) => aside.push(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    let now = crate::store::now();
    for path in aside {
        let kept = path.with_extension(format!(
            "{}.replaced-{now}",
            path.extension().unwrap_or_default().to_string_lossy()
        ));
            .with_context(|| format!("cannot move {} aside", path.display()))?;
        println!("Kept the one that was there as {}.", kept.display());
    }
    for (name, bytes) in files {
        let path = state_dir.join(name);
        if path.exists() {
            continue;
        }
        crate::identity::write_new(&path, bytes)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        write_identity(tmp.as_ref(), &key, &server_id, false).unwrap();
        assert_eq!(
            std::fs::read(tmp.as_ref().join(crate::identity::KEY_FILE)).unwrap(),
            bytes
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
            let store = crate::store::Store::open(state).await.unwrap();
            let saved = store.key_saved(id).await.unwrap();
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
        let new = iroh::SecretKey::from_bytes(&[9u8; 32]);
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
        assert!(write_identity(tmp.as_ref(), &key, &server_id, false).is_err());
    }
}
