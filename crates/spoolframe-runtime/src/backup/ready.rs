//! Backups made from the web UI (RFC-012), waiting for their one
//! download. One is made at a time; each is the admin's who made it, is
//! fetched once through a link with a random token, and is removed at
//! [`READY_FOR`] if never fetched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::archive::{self, BackupError};
use super::sealed::KdfParams;

/// How long a backup waits for its download.
pub const READY_FOR: Duration = Duration::from_secs(10 * 60);

/// The path a backup is downloaded from, before its token.
pub const DOWNLOAD_PATH: &str = "/backup/download/";

/// The backups of the server whose state is in a directory.
#[derive(Debug)]
pub struct Backups {
    state_dir: PathBuf,
    params: KdfParams,
    /// Where made backups wait, and backups do their work:
    /// `cache/backups`, emptied at start.
    dir: PathBuf,
    ready: Arc<parking_lot::Mutex<HashMap<String, Ready>>>,
    /// The backup last begun for an admin's call, until it is downloaded,
    /// its time is up, or it failed: what their call again gets
    /// ([`Self::make_or_join`]).
    latest: Arc<parking_lot::Mutex<Option<Latest>>>,
    /// Held for as long as a backup is being made, by the task making it:
    /// a caller that goes away does not free it while files are written.
    making: Arc<tokio::sync::Mutex<()>>,
    ready_for: Duration,
    /// The identity key's public half, once read: it never changes while
    /// the server runs, but may be made after the backups are.
    endpoint_id: OnceLock<spoolframe_protocol::EndpointKey>,
    /// The key the backup each admin last downloaded whole holds, by
    /// their user id: what their "I have the file" may count saved
    /// ([`Self::downloaded_current`]). Kept until it is, or the server
    /// stops.
    downloaded: parking_lot::Mutex<HashMap<String, spoolframe_protocol::EndpointKey>>,
    /// Where the master key that wraps the secrets comes from: the
    /// running server's, known since its start ([`Self::with_sealing`]),
    /// else the plain one in the state directory.
    keys: crate::sealing::Keyring,
    /// What the status and the banner say about sealing (RFC-013), known
    /// at start. `None` where nothing said.
    sealing: Option<SealingAtStart>,
}

#[derive(Debug)]
struct Ready {
    path: PathBuf,
    file_name: String,
    /// The identity key it holds; `None` for a server without one yet.
    endpoint_id: Option<spoolframe_protocol::EndpointKey>,
    user_id: String,
    made: Instant,
    /// The timer that removes it when its time is up, stopped when it is
    /// taken.
    expiry: tokio::task::AbortHandle,
}

/// `dir`, in `cache`, made private if missing and emptied of all but the
/// work directories a running backup holds ([`archive::WorkDir::held`]).
///
/// Not when `dir` is a symbolic link: only a directory of the server's
/// own is cleared, and a warning says this one is not. Nothing in it is
/// followed either.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn clear_abandoned(cache: &Path, dir: &Path) -> std::io::Result<()> {
    for d in [cache, dir] {
        match archive::new_private_dir(d) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
        tracing::warn!(
            path = %dir.display(),
            "the backups' directory is a symbolic link: nothing in it is removed at start, \
             so backups cut off part way are not cleared; make it a directory of its own"
        );
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_dir = entry.file_type()?.is_dir();
        let work = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(archive::WORK_PREFIX));
        if is_dir && work && archive::WorkDir::held(&path) {
            continue;
        }
        let removed = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// The backup last begun for an admin's call.
struct Latest {
    token: String,
    user_id: String,
    /// Its password, given or generated: a call again is joined only for
    /// the same one, and a generated one is shown again to its admin, who
    /// may not have seen it the first time. Kept in memory only, until
    /// the backup is downloaded or its time is up.
    password: Zeroizing<String>,
    generated: bool,
    /// The backup, once made.
    made: tokio::sync::watch::Sender<Option<Made>>,
}

impl std::fmt::Debug for Latest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Latest")
            .field("user_id", &self.user_id)
            .field("generated", &self.generated)
            .finish_non_exhaustive()
    }
}

impl Latest {
    /// Whether a call with `given` (`None`: generate one) is for it.
    fn is_for(&self, given: Option<&str>) -> bool {
        match given {
            None => self.generated,
            Some(given) => !self.generated && *self.password == given,
        }
    }
}

/// Forget the latest backup if it is `token`'s.
fn forget_latest(latest: &parking_lot::Mutex<Option<Latest>>, token: &str) {
    let mut latest = latest.lock();
    if latest.as_ref().is_some_and(|l| l.token == token) {
        *latest = None;
    }
}

/// How the master key was kept when the server started (RFC-013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealingAtStart {
    /// What the master key came sealed with (`None`: plain).
    pub source: Option<crate::sealing::SealedWith>,
    /// What `secrets.sealing` says.
    pub setting: crate::sealing::Sealing,
    /// Whether the machine runs systemd: without it nothing seals.
    pub systemd: bool,
}

/// A backup made, for its admin.
#[derive(Debug, Clone)]
pub struct Made {
    /// The path it is downloaded from, token included.
    pub download: String,
    pub file_name: String,
    pub size: u64,
}

/// A backup for an admin's call ([`Backups::make_or_join`]).
pub struct ForCall {
    pub made: Made,
    /// The password the server generated for it, to show its admin.
    pub generated: Option<Zeroizing<String>>,
    /// Whether it was begun for an earlier call: not made, nor to be
    /// recorded, again.
    pub again: bool,
}

impl std::fmt::Debug for ForCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForCall")
            .field("made", &self.made)
            .field("generated", &self.generated.is_some())
            .field("again", &self.again)
            .finish()
    }
}

/// A backup taken for its download.
#[derive(Debug)]
pub struct Taken {
    pub path: PathBuf,
    pub file_name: String,
    /// The identity key it holds; `None` for a server without one yet.
    pub endpoint_id: Option<spoolframe_protocol::EndpointKey>,
}

impl Backups {
    /// The backups of the server in `state_dir`, their keys made with
    /// `params` ([`KdfParams::RECOMMENDED`] but in tests). What a stopped
    /// server left is removed: backups waiting, and the work directories
    /// of backups cut off part way, which hold the database in the clear.
    /// A work directory whose maker still holds it, a CLI backup made
    /// while the server starts, is left to it.
    pub fn new(state_dir: &Path, params: KdfParams) -> std::io::Result<Self> {
        let cache = state_dir.join("cache");
        let dir = cache.join(archive::BACKUPS_DIR);
        clear_abandoned(&cache, &dir)?;
        Ok(Self {
            state_dir: state_dir.to_owned(),
            params,
            dir,
            ready: Arc::default(),
            latest: Arc::default(),
            making: Arc::new(tokio::sync::Mutex::new(())),
            ready_for: READY_FOR,
            endpoint_id: OnceLock::new(),
            downloaded: parking_lot::Mutex::default(),
            keys: crate::sealing::Keyring::default(),
            sealing: None,
        })
    }

    /// The server's master key, found at start, and `secrets.sealing` is
    /// `setting` (RFC-013).
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn with_sealing(
        mut self,
        master: Arc<crate::sealing::MasterKey>,
        setting: crate::sealing::Sealing,
    ) -> Self {
        self.sealing = Some(SealingAtStart {
            source: master.sealed_with(),
            setting,
            systemd: crate::sealing::systemd_booted(),
        });
        self.keys = crate::sealing::Keyring::Known(master);
        self
    }

    /// What [`Self::with_sealing`] said.
    pub fn sealing(&self) -> Option<SealingAtStart> {
        self.sealing
    }

    /// Where the master key that wraps the secrets comes from.
    pub fn keys(&self) -> &crate::sealing::Keyring {
        &self.keys
    }

    /// How long a backup waits for its download, [`READY_FOR`] but in
    /// tests.
    #[must_use]
    pub fn ready_for(mut self, ready_for: Duration) -> Self {
        self.ready_for = ready_for;
        self
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The identity key's public half, as the apps pin it; `None` before
    /// the server has one. Read once there is one, on the blocking pool,
    /// then kept.
    pub async fn endpoint_id(
        &self,
    ) -> Result<Option<spoolframe_protocol::EndpointKey>, crate::identity::IdentityError> {
        if let Some(id) = self.endpoint_id.get() {
            return Ok(Some(*id));
        }
        let (state_dir, keys) = (self.state_dir.clone(), self.keys.clone());
        let loaded = crate::files::run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let key = crate::identity::load_existing(&state_dir, &keys);
            key
        })
        .await;
        let Some(key) = loaded? else {
            return Ok(None);
        };
        Ok(Some(*self.endpoint_id.get_or_init(|| {
            spoolframe_protocol::EndpointKey::from_bytes(*key.public().as_bytes())
        })))
    }

    /// Make a backup for `user_id` of the server called `server`, under
    /// `password`. [`BackupError::Busy`] while another is being made.
    /// It is made in a task of its own, which holds the one-at-a-time
    /// lock to its end: a caller that goes away leaves it to finish, and
    /// to be removed when its time is up like any other.
    pub async fn make(
        &self,
        user_id: &str,
        server: &str,
        password: Zeroizing<String>,
    ) -> Result<Made, BackupError> {
        crate::files::joined(self.begin(user_id, server, password, None).await?).await
    }

    /// [`Self::make`] for an admin's call, under the password `given`, or
    /// one generated when `None`: the web's call may give up before a
    /// large backup is made, so the same admin calling again for the same
    /// password (given again, or generated again) gets the backup being
    /// made, or made and not yet downloaded, rather than
    /// [`BackupError::Busy`] or a second one. A backup that failed is
    /// made again.
    pub async fn make_or_join(
        &self,
        user_id: &str,
        server: &str,
        given: Option<Zeroizing<String>>,
    ) -> Result<ForCall, BackupError> {
        if let Some(joined) = self
            .join(user_id, given.as_deref().map(String::as_str))
            .await
        {
            return Ok(joined);
        }
        let (password, generated) = match given {
            Some(given) => (given, false),
            None => (archive::generate_password()?, true),
        };
        let shown = generated.then(|| password.clone());
        let made = crate::files::joined(
            self.begin(user_id, server, password, Some(generated))
                .await?,
        )
        .await?;
        Ok(ForCall {
            made,
            generated: shown,
            again: false,
        })
    }

    /// The latest backup made for `user_id`'s call under `given`, once it
    /// is made; `None` if there is none, or it failed.
    async fn join(&self, user_id: &str, given: Option<&str>) -> Option<ForCall> {
        let (mut made, generated) = {
            let latest = self.latest.lock();
            let latest = latest
                .as_ref()
                .filter(|l| l.user_id == user_id && l.is_for(given))?;
            (
                latest.made.subscribe(),
                latest.generated.then(|| latest.password.clone()),
            )
        };
        let made = made.wait_for(Option::is_some).await.ok()?.clone()?;
        Some(ForCall {
            made,
            generated,
            again: true,
        })
    }

    /// Begin making a backup, in a task of its own; with `remembered`
    /// (whether its password was generated), it is the latest for a
    /// call again to join ([`Self::make_or_join`]).
    async fn begin(
        &self,
        user_id: &str,
        server: &str,
        password: Zeroizing<String>,
        remembered: Option<bool>,
    ) -> Result<tokio::task::JoinHandle<Result<Made, BackupError>>, BackupError> {
        let making = self
            .making
            .clone()
            .try_lock_owned()
            .map_err(|_| BackupError::Busy)?;
        // The key's public half, read from the key file on the blocking
        // pool the first time and kept: what each backup after names.
        let endpoint_id = self.endpoint_id().await?;
        let secrets = archive::Secrets {
            keys: self.keys.clone(),
            endpoint_id: endpoint_id.map(|key| key.to_string()),
        };
        let token = crate::files::random_hex(32)?;
        if let Some(generated) = remembered {
            *self.latest.lock() = Some(Latest {
                token: token.clone(),
                user_id: user_id.to_owned(),
                password: password.clone(),
                generated,
                made: tokio::sync::watch::channel(None).0,
            });
        }
        let path = self.dir.join(format!("{token}.zip"));
        let state_dir = self.state_dir.clone();
        let params = self.params;
        let ready = self.ready.clone();
        let latest = self.latest.clone();
        let ready_for = self.ready_for;
        let user_id = user_id.to_owned();
        let server = server.to_owned();
        Ok(tokio::spawn(async move {
            let _making = making;
            let made = match archive::create(&state_dir, secrets, &path, password, params).await {
                Ok(made) => made,
                Err(e) => {
                    forget_latest(&latest, &token);
                    return Err(e);
                }
            };
            let file_name = archive::file_name(&server, crate::store::now());
            // Gone when its time is up, if not fetched by then.
            let expire = token.clone();
            let waiting = ready.clone();
            let expiring = latest.clone();
            let mut ready = ready.lock();
            let expiry = tokio::spawn(async move {
                tokio::time::sleep(ready_for).await;
                let gone = waiting.lock().remove(&expire);
                forget_latest(&expiring, &expire);
                if let Some(gone) = gone {
                    let _ = tokio::fs::remove_file(gone.path).await;
                }
            })
            .abort_handle();
            ready.insert(
                token.clone(),
                Ready {
                    path,
                    file_name: file_name.clone(),
                    endpoint_id,
                    user_id,
                    made: Instant::now(),
                    expiry,
                },
            );
            drop(ready);
            let made = Made {
                download: format!("{DOWNLOAD_PATH}{token}"),
                file_name,
                size: made.size,
            };
            if let Some(latest) = latest.lock().as_ref().filter(|l| l.token == token) {
                latest.made.send_replace(Some(made.clone()));
            }
            Ok(made)
        }))
    }

    /// The backup `token` names, for `user_id`, taken: it is not there
    /// for a second download. `None` for another admin's, one never made,
    /// or one past its time.
    pub fn take(&self, token: &str, user_id: &str) -> Option<Taken> {
        let mut ready = self.ready.lock();
        let r = ready.get(token)?;
        // Past its time, its timer is due: it is not taken from under it.
        if r.user_id != user_id || r.made.elapsed() >= self.ready_for {
            return None;
        }
        let r = ready.remove(token)?;
        r.expiry.abort();
        drop(ready);
        forget_latest(&self.latest, token);
        Some(Taken {
            path: r.path,
            file_name: r.file_name,
            endpoint_id: r.endpoint_id,
        })
    }

    /// `user_id` downloaded the whole of a backup holding `key`.
    pub fn downloaded(&self, user_id: &str, key: spoolframe_protocol::EndpointKey) {
        self.downloaded.lock().insert(user_id.to_owned(), key);
    }

    /// The key the backup `user_id` last downloaded whole holds, if it is
    /// still the server's: never another key, nor a key no download of
    /// theirs held.
    pub async fn downloaded_current(
        &self,
        user_id: &str,
    ) -> Result<Option<spoolframe_protocol::EndpointKey>, crate::identity::IdentityError> {
        let Some(held) = self.downloaded.lock().get(user_id).copied() else {
            return Ok(None);
        };
        Ok(self.endpoint_id().await?.filter(|current| *current == held))
    }

    /// `user_id`'s download counted: [`Self::downloaded_current`] has
    /// nothing for them until they download another.
    pub fn forget_downloaded(&self, user_id: &str) {
        self.downloaded.lock().remove(user_id);
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: the backups are made with blocking calls"
)]
mod tests {
    use super::*;

    fn key(n: u8) -> spoolframe_protocol::EndpointKey {
        spoolframe_protocol::EndpointKey::from_bytes([n; 32])
    }

    /// A download counts only for the key the server has: one of a key
    /// since replaced, or none at all, counts nothing saved.
    #[tokio::test]
    async fn a_download_counts_only_for_the_server_s_own_key() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-backup-downloaded").await;
        let backups = Backups::new(tmp.as_ref(), KdfParams::TEST).unwrap();
        backups.endpoint_id.set(key(2)).unwrap();
        assert_eq!(backups.downloaded_current("alice").await.unwrap(), None);
        backups.downloaded("alice", key(1));
        assert_eq!(backups.downloaded_current("alice").await.unwrap(), None);
        backups.downloaded("alice", key(2));
        assert_eq!(backups.downloaded_current("bob").await.unwrap(), None);
        assert_eq!(
            backups.downloaded_current("alice").await.unwrap(),
            Some(key(2))
        );
        backups.forget_downloaded("alice");
        assert_eq!(backups.downloaded_current("alice").await.unwrap(), None);
    }
}
