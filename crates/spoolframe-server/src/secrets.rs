//! Secrets set at run time (P3-10): one file each under the state
//! directory's `secrets/`, readable by the server's user only. Never in a
//! config layer, never shown, never logged: `config show` and the admin
//! API say only whether one is set.
//!
//! Each is wrapped under the server's master key (RFC-013,
//! [`crate::sealing`]). One an older server wrote in the clear is read as
//! it is, and wrapped at the next start.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The target of the lines `config::secrets` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const CONFIG_SECRETS_TARGET: &str = "spoolframe_server::config::secrets";

/// The secrets of the server whose state is in `state_dir`.
#[derive(Debug, Clone)]
pub struct Secrets {
    state_dir: PathBuf,
    /// Where the master key that wraps them comes from.
    keys: crate::sealing::Keyring,
}

impl Secrets {
    /// The secrets in `state_dir`, wrapped under its plain master key.
    pub fn new(state_dir: &Path) -> Self {
        Self::with_keys(state_dir, crate::sealing::Keyring::default())
    }

    /// The secrets in `state_dir`, wrapped under the master key `keys`
    /// gives: the running server's, known since its start.
    pub fn with_keys(state_dir: &Path, keys: crate::sealing::Keyring) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            keys,
        }
    }

    /// The secrets directory.
    fn dir(&self) -> PathBuf {
        self.state_dir.join(crate::sealing::SECRETS_DIR)
    }

    /// The file secret `name` is kept in.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }

    /// Secret `name`, without surrounding whitespace; `None` when it is not
    /// set. Read and opened on the blocking pool.
    pub async fn get(&self, name: &str) -> std::io::Result<Option<String>> {
        let (this, name) = (self.clone(), name.to_owned());
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let got = this.get_blocking(&name);
            got
        })
        .await
    }

    /// [`Secrets::get`] on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn get_blocking(&self, name: &str) -> std::io::Result<Option<String>> {
        Ok(self.get_kept_blocking(name)?.filter(|t| !t.is_empty()))
    }

    /// Secret `name` as its file keeps it, without surrounding whitespace:
    /// `Some("")` for one kept as nothing, which [`Secrets::get`] says is
    /// not set. `None` only when there is no file. On the blocking pool.
    pub async fn get_kept(&self, name: &str) -> std::io::Result<Option<String>> {
        let (this, name) = (self.clone(), name.to_owned());
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let got = this.get_kept_blocking(&name);
            got
        })
        .await
    }

    /// [`Secrets::get_kept`] on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn get_kept_blocking(&self, name: &str) -> std::io::Result<Option<String>> {
        let path = self.path(name);
        warn_if_open(&path);
        let Some(bytes) = self.read(name)? else {
            return Ok(None);
        };
        let plain = self
            .keys
            .open(&self.state_dir, &path, crate::sealing::SECRET_LABEL, bytes)
            .map_err(std::io::Error::other)?;
        let text = std::str::from_utf8(&plain)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(Some(text.trim().to_owned()))
    }

    /// Secret `name`'s file as it is on disk; `None` when it is not set.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only by get_kept_blocking and is_set_blocking, which block by design"
    )]
    fn read(&self, name: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        crate::files::read_private(&self.path(name), None)
    }

    /// Whether secret `name` is set: a wrapped one is, without opening
    /// it, so `config show` says so where the master key is sealed away
    /// from the shell. On the blocking pool.
    pub async fn is_set(&self, name: &str) -> bool {
        let (this, name) = (self.clone(), name.to_owned());
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let set = this.is_set_blocking(&name);
            set
        })
        .await
    }

    /// [`Secrets::is_set`] on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn is_set_blocking(&self, name: &str) -> bool {
        match self.read(name) {
            Ok(Some(bytes)) if crate::sealing::is_wrapped(&bytes) => true,
            Ok(Some(_)) => self.get_blocking(name).ok().flatten().is_some(),
            _ => false,
        }
    }

    /// Keep `value` as secret `name`: written to a new file (0600) that
    /// then replaces the old one, so a crash leaves one or the other. On
    /// the blocking pool.
    pub async fn set(&self, name: &str, value: &str) -> std::io::Result<()> {
        let (this, name) = (self.clone(), name.to_owned());
        let value = zeroize::Zeroizing::new(value.to_owned());
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let set = this.set_blocking(&name, &value);
            set
        })
        .await
    }

    /// [`Secrets::set`] on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn set_blocking(&self, name: &str, value: &str) -> std::io::Result<()> {
        let master = self
            .keys
            .key_or_create(&self.state_dir)
            .map_err(std::io::Error::other)?;
        let wrapped = master.wrap(crate::sealing::SECRET_LABEL, value.as_bytes());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.dir())?;
        let path = self.path(name);
        // Its own partial file: two writes of one secret at once must not
        // rename each other's (review 2026-10-11 L40).
        static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let partial = self
            .dir()
            .join(format!(".{name}.{}.{n}.new", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        file.write_all(&wrapped)?;
        file.sync_all()?;
        std::fs::rename(&partial, &path)
    }

    /// This installation's id at plex.tv, which a PIN is bound to: made
    /// once, and kept beside the secrets. Shared by the wizard's Sign in
    /// with Plex (P3-10) and each user's link (P3-12). On the blocking
    /// pool.
    pub async fn plex_client_id(&self) -> std::io::Result<String> {
        let this = self.clone();
        crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let id = this.plex_client_id_blocking();
            id
        })
        .await
    }

    /// [`Secrets::plex_client_id`] on this thread.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn plex_client_id_blocking(&self) -> std::io::Result<String> {
        const NAME: &str = "plex-client-id";
        if let Some(id) = self.get_blocking(NAME)? {
            return Ok(id);
        }
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the OS gives random bytes");
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.set_blocking(NAME, &id)?;
        Ok(id)
    }

    /// Forget secret `name`; whether it was set. On the blocking pool.
    pub async fn remove(&self, name: &str) -> std::io::Result<bool> {
        let path = self.path(name);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Whether users other than the server's may read or write `path`: a
/// token file made by hand with the default 0644. `false` for one that is
/// not there.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by warn_if_open, from Secrets::get_kept_blocking and the token files' read (config/mod.rs), both blocking by design"
)]
pub(crate) fn open_to_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

/// Warn, once per file, that a token file is open to other users: it is
/// used all the same (review 2026-10-11 L40).
pub(crate) fn warn_if_open(path: &Path) {
    static WARNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    if !open_to_others(path) {
        return;
    }
    let mut warned = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.iter().any(|p| p == path) {
        return;
    }
    warned.push(path.to_owned());
    tracing::warn!(
        target: CONFIG_SECRETS_TARGET,
        path = %path.display(),
        "a token file other users can read: chmod 600 it"
    );
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn a_secret_is_kept_for_the_server_s_user_only() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-secrets").await;
        let secrets = Secrets::new(dir.as_ref());
        assert_eq!(secrets.get("plex-token").await.unwrap(), None);
        secrets.set("plex-token", "abc123").await.unwrap();
        assert_eq!(
            secrets.get("plex-token").await.unwrap().as_deref(),
            Some("abc123")
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&secrets.path("plex-token")), 0o600);
        assert_eq!(mode(&dir.as_ref().join("secrets")), 0o700);
        // Wrapped on disk (RFC-013).
        let on_disk = std::fs::read(secrets.path("plex-token")).unwrap();
        assert!(crate::sealing::is_wrapped(&on_disk));
        assert!(!on_disk.windows(6).any(|w| w == b"abc123"));
        assert!(secrets.remove("plex-token").await.unwrap());
        assert!(!secrets.is_set("plex-token").await);
    }

    /// A token an older server wrote in the clear is read as it is.
    #[tokio::test]
    async fn an_older_server_s_plain_secret_is_read() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-secrets-plain").await;
        let secrets = Secrets::new(dir.as_ref());
        std::fs::create_dir(dir.as_ref().join("secrets")).unwrap();
        std::fs::write(secrets.path("plex-token"), "plain\n").unwrap();
        assert_eq!(
            secrets.get("plex-token").await.unwrap().as_deref(),
            Some("plain")
        );
        assert!(secrets.is_set("plex-token").await);
    }

    /// A token file made with the default 0644 is noticed.
    #[tokio::test]
    async fn a_file_other_users_can_read_is_noticed() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-secret-mode").await;
        let path = dir.as_ref().join("token");
        std::fs::write(&path, "abc").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_to_others(&path));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!open_to_others(&path));
    }

    /// Writes of one secret at once each finish: none renames another's
    /// partial file away from under it.
    #[tokio::test]
    async fn writes_of_one_secret_at_once_all_finish() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-secret-race").await;
        let secrets = Secrets::new(dir.as_ref());
        std::thread::scope(|scope| {
            for t in 0..8 {
                let secrets = &secrets;
                scope.spawn(move || {
                    for i in 0..50 {
                        secrets
                            .set_blocking("plex-token", &format!("{t}-{i}"))
                            .unwrap();
                    }
                });
            }
        });
        assert!(secrets.is_set("plex-token").await);
    }
}
