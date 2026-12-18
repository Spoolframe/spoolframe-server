//! The profile lock offline. The PIN is the server's to check, and a profile whose PIN is asked for on this device opens only
//! through it while the server is reached. Offline, the downloads of
//! such a profile open only with its PIN, checked here against what the
//! last online unlock left, or the device owner's own authentication
//! (Face ID, the passcode), the app saying it passed.
//!
//! What is kept, per server and user: whether the PIN is asked for here,
//! as the server last said, and an Argon2id hash of the PIN. It is in the
//! app's secret storage (the Keychain on Apple), never in the downloads
//! directory. Like the PIN itself it guards a shared device, not a stolen
//! one: a 4 to 8 digit PIN's hash can be tried through.

use spoolframe_protocol::EndpointKey;
use spoolframe_protocol::UserId;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::now;
use crate::SdkError;
use crate::storage::{Storage, keys};

/// Wrong PINs in a row after which a profile stays locked offline until
/// it is unlocked online: the server's limit.
const MAX_WRONG: u32 = 10;
/// Wrong PINs in a row before each next one waits: 2 s, then twice as
/// long each time, up to 5 minutes.
const FREE_TRIES: u32 = 3;
const MAX_WAIT: Duration = Duration::from_secs(300);

/// One profile's lock on this device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ProfileLock {
    /// The server last said the profile's PIN is asked for here.
    pin_required: bool,
    /// The PIN's Argon2id PHC string, made here from the PIN that last
    /// unlocked the profile online, or was set here.
    pin_check: Option<String>,
    /// Wrong PINs in a row offline, and the last one's time (Unix
    /// seconds).
    wrong: u32,
    wrong_at: i64,
}

/// The profile the app shows, and whether it was unlocked since it was
/// chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Active {
    server: EndpointKey,
    user_id: UserId,
    unlocked: bool,
}

/// The profiles' locks on this device, and the active profile.
#[derive(Default)]
pub(crate) struct Locks {
    profiles: Mutex<BTreeMap<String, ProfileLock>>,
    active: Mutex<Option<Active>>,
    /// Where they are kept: given once the client has its storage.
    storage: OnceLock<Arc<dyn Storage>>,
    /// Held across each save: the last one writes what is newest.
    saving: tokio::sync::Mutex<()>,
    /// The PIN that unlocked the active profile offline, kept in memory
    /// only, until that profile is opened online: it unlocks it there too,
    /// not asked for again ([`crate::Session::unlock_as_offline`]).
    held_pin: Mutex<Option<HeldPin>>,
    /// The locks kept could not be read (damaged, or written by a newer
    /// client), now or at some start before: any profile may ask for its
    /// PIN here. One its server has not spoken of since stays locked; the
    /// record written says so too ([`UNKNOWN_LOCKED`]), so it stays
    /// locked across restarts.
    unreadable: AtomicBool,
    /// The bytes that could not be read, until the first save keeps them
    /// aside ([`keys::OFFLINE_LOCKS_UNREADABLE`]) before writing over
    /// them.
    unread: Mutex<Option<Vec<u8>>>,
    /// Held across each offline PIN check: one at a time, each seeing the
    /// wrong ones counted before it.
    checking: tokio::sync::Mutex<()>,
    /// Counts what the server said that changed the locks
    /// ([`Locks::seen`]), and the count the last save kept: a save that
    /// failed leaves them apart, so the next word from the server saves
    /// again even when it changes nothing.
    said: AtomicU64,
    kept: AtomicU64,
    /// Counts the PINs required here ([`Locks::require`]), bumped under
    /// [`Locks::profiles`]' lock: a read of the server's sent before one
    /// is older than it ([`Locks::seen_as_of`]).
    required: AtomicU64,
    /// The count each profile's PIN was last required here at, by
    /// [`key`]; changed under [`Locks::profiles`]' lock. A read of the
    /// server's is older than that profile's requirement alone, not
    /// another's.
    required_at: Mutex<BTreeMap<String, u64>>,
    /// One more each time the active profile changes, or none is shown:
    /// an event made for the profile before is not given to the one
    /// after ([`super::ShownDownloadEvents`]).
    profile: AtomicU64,
}

/// [`Locks::held_pin`].
struct HeldPin {
    server: EndpointKey,
    user_id: UserId,
    pin: String,
}

fn key(server: &EndpointKey, user_id: &UserId) -> String {
    format!("{server}/{user_id}")
}

/// The entry of a record written after one could not be read: every
/// profile not in it is locked. Never a profile's key, which has a `/`.
const UNKNOWN_LOCKED: &str = "*";

impl Locks {
    /// Read the locks kept in `storage`, and keep them there from now on.
    pub async fn load(&self, storage: Arc<dyn Storage>) -> Result<(), SdkError> {
        let kept = storage.secret(keys::OFFLINE_LOCKS).await?;
        if let Some(bytes) = kept {
            match serde_json::from_slice::<BTreeMap<String, ProfileLock>>(&bytes) {
                Ok(mut profiles) => {
                    if profiles.remove(UNKNOWN_LOCKED).is_some() {
                        self.unreadable.store(true, Ordering::Relaxed);
                    }
                    *self.profiles.lock() = profiles;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the offline profile locks cannot be read; every profile is held locked offline");
                    self.unreadable.store(true, Ordering::Relaxed);
                    *self.unread.lock() = Some(bytes);
                }
            }
        }
        let _ = self.storage.set(storage);
        Ok(())
    }

    fn unreadable(&self) -> bool {
        self.unreadable.load(Ordering::Relaxed)
    }

    /// `server`'s `user_id` asks for no PIN here: nothing is kept for it,
    /// or, while the record kept is unreadable, that it is open. Whether
    /// that changed anything.
    fn forget(&self, profiles: &mut BTreeMap<String, ProfileLock>, k: String) -> bool {
        if self.unreadable() {
            profiles.insert(k, ProfileLock::default()) != Some(ProfileLock::default())
        } else {
            profiles.remove(&k).is_some()
        }
    }

    /// Save, a failure logged: for what is saved again by the next
    /// change.
    async fn save(&self) {
        if let Err(e) = self.try_save().await {
            tracing::warn!(error = %e, "the offline profile locks were not saved");
        }
    }

    /// Save what is in memory now, or say why it could not be.
    async fn try_save(&self) -> Result<(), SdkError> {
        let Some(storage) = self.storage.get() else {
            return Ok(());
        };
        let _saving = self.saving.lock().await;
        // Taken under the save's lock, before what is written is read:
        // every change counted up to here is in it.
        let said = self.said.load(Ordering::SeqCst);
        // What could not be read is kept aside once, not lost: a newer
        // client's record, or one to look at. Until that is done, it is
        // not written over.
        let unread = self.unread.lock().clone();
        if let Some(unread) = unread {
            let kept_aside = match storage.secret(keys::OFFLINE_LOCKS_UNREADABLE).await {
                // Kept aside at an earlier start: the first is the one kept.
                Ok(Some(_)) => Ok(()),
                Ok(None) => {
                    storage
                        .set_secret(keys::OFFLINE_LOCKS_UNREADABLE, Some(unread))
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = kept_aside {
                tracing::warn!(error = %e, "the unreadable offline profile locks cannot be kept aside; not written over");
                return Err(e.into());
            }
            *self.unread.lock() = None;
        }
        let bytes = {
            let mut profiles = self.profiles.lock().clone();
            if self.unreadable() {
                profiles.insert(
                    UNKNOWN_LOCKED.to_owned(),
                    ProfileLock {
                        pin_required: true,
                        ..ProfileLock::default()
                    },
                );
            }
            serde_json::to_vec(&profiles).expect("locks serialize")
        };
        storage.set_secret(keys::OFFLINE_LOCKS, Some(bytes)).await?;
        self.kept.fetch_max(said, Ordering::SeqCst);
        Ok(())
    }

    /// What the server said last is not all saved yet.
    fn unsaved(&self) -> bool {
        self.kept.load(Ordering::SeqCst) < self.said.load(Ordering::SeqCst)
    }

    /// Save from where no one waits for it.
    fn save_later(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let locks = self.clone();
            runtime.spawn(async move { locks.save().await });
        }
    }

    /// The app shows `server`'s `user_id` now: another profile than
    /// before starts locked, if its PIN is asked for here.
    pub fn set_active(&self, server: &EndpointKey, user_id: &UserId) {
        let mut active = self.active.lock();
        if active
            .as_ref()
            .is_some_and(|a| a.server == *server && a.user_id == *user_id)
        {
            return;
        }
        *active = Some(Active {
            server: *server,
            user_id: user_id.to_owned(),
            unlocked: false,
        });
        self.profile.fetch_add(1, Ordering::SeqCst);
        // Another profile now: the PIN held was that one's.
        *self.held_pin.lock() = None;
    }

    /// The PIN that unlocked `server`'s `user_id` offline is held.
    pub fn holds_pin(&self, server: &EndpointKey, user_id: &UserId) -> bool {
        self.held_pin
            .lock()
            .as_ref()
            .is_some_and(|h| h.server == *server && h.user_id == *user_id)
    }

    /// The PIN that unlocked `server`'s `user_id` offline, once.
    pub fn take_pin(&self, server: &EndpointKey, user_id: &UserId) -> Option<String> {
        let mut held = self.held_pin.lock();
        match held.as_ref() {
            Some(h) if h.server == *server && h.user_id == *user_id => held.take().map(|h| h.pin),
            _ => None,
        }
    }

    pub fn clear_active(&self) {
        let mut active = self.active.lock();
        *active = None;
        // Under the active profile's lock, as in `set_active`: a reader of
        // both ([`Locks::shown`]) never sees the one with the other's.
        self.profile.fetch_add(1, Ordering::SeqCst);
        drop(active);
        *self.held_pin.lock() = None;
    }

    /// The active profile's generation ([`Locks::profile_generation`]),
    /// and the active profile with whether it is locked here, read
    /// together: the profile is the one of that generation, and its lock
    /// state is its own, never another's after a switch.
    pub fn shown(&self) -> (u64, Option<(EndpointKey, UserId, bool)>) {
        let (generation, active) = {
            let active = self.active.lock();
            (
                self.profile.load(Ordering::SeqCst),
                active
                    .as_ref()
                    .map(|a| (a.server, a.user_id.clone(), a.unlocked)),
            )
        };
        let active = active.map(|(server, user_id, unlocked)| {
            let required = self
                .profiles
                .lock()
                .get(&key(&server, &user_id))
                .map_or(self.unreadable(), |l| l.pin_required);
            (server, user_id, required && !unlocked)
        });
        (generation, active)
    }

    /// Counts the changes of the active profile ([`Locks::profile`]).
    pub fn profile_generation(&self) -> u64 {
        self.profile.load(Ordering::SeqCst)
    }

    /// The active profile, as `(server, user_id)`.
    pub fn active(&self) -> Option<(EndpointKey, UserId)> {
        self.active
            .lock()
            .as_ref()
            .map(|a| (a.server, a.user_id.clone()))
    }

    /// `server`'s `user_id` is locked here: its PIN is asked for, and it
    /// is not the active profile unlocked.
    pub fn is_locked(&self, server: &EndpointKey, user_id: &UserId) -> bool {
        let required = self
            .profiles
            .lock()
            .get(&key(server, user_id))
            .map_or(self.unreadable(), |l| l.pin_required);
        required
            && !self
                .active
                .lock()
                .as_ref()
                .is_some_and(|a| a.server == *server && a.user_id == *user_id && a.unlocked)
    }

    /// Unlock the active profile with `pin`, checked against the hash the
    /// last online unlock left.
    pub async fn unlock_offline(&self, pin: &str) -> Result<(), SdkError> {
        let _checking = self.checking.lock().await;
        let (server, user_id) = self.locked_active()?;
        let k = key(&server, &user_id);
        let lock = self.profiles.lock().get(&k).cloned();
        if lock.is_none() && self.unreadable() {
            return Err(SdkError::NoOfflinePin);
        }
        let Some(lock) = lock.filter(|l| l.pin_required) else {
            return self.open(&server, &user_id);
        };
        if lock.wrong >= MAX_WRONG {
            return Err(SdkError::SignInRequired);
        }
        let wait = wait_after(lock.wrong);
        let since = Duration::from_secs(now().saturating_sub(lock.wrong_at).max(0) as u64);
        if since < wait {
            return Err(SdkError::RateLimited {
                retry_after: wait - since,
            });
        }
        let Some(check) = lock.pin_check else {
            return Err(SdkError::NoOfflinePin);
        };
        if verify(pin, check.clone()).await? {
            {
                // Still the PIN asked for: one changed while it was
                // checked (the hash dropped or replaced) opens nothing.
                // Opened under the lock a PIN change takes to drop the
                // hash, before the save: a change after this locks it
                // again, and none waits on the save to be undone by it.
                let mut profiles = self.profiles.lock();
                match profiles.get_mut(&k) {
                    Some(lock) if lock.pin_required && lock.pin_check.as_ref() == Some(&check) => {
                        lock.wrong = 0;
                    }
                    _ => return Err(SdkError::NoOfflinePin),
                }
                *self.held_pin.lock() = Some(HeldPin {
                    server,
                    user_id: user_id.clone(),
                    pin: pin.to_owned(),
                });
                self.open(&server, &user_id)?;
            }
            self.save().await;
            return Ok(());
        }
        let wrong = {
            let mut profiles = self.profiles.lock();
            let lock = profiles.entry(k).or_default();
            lock.wrong += 1;
            lock.wrong_at = now();
            lock.wrong
        };
        self.save().await;
        if wrong >= MAX_WRONG {
            Err(SdkError::SignInRequired)
        } else {
            Err(SdkError::InvalidCredentials)
        }
    }

    /// Unlock the active profile: the device's owner proved it is them.
    /// Not once 10 wrong PINs in a row locked it until an online unlock.
    pub fn unlock_by_owner(&self) -> Result<(), SdkError> {
        let (server, user_id) = self.locked_active()?;
        let wrong = self
            .profiles
            .lock()
            .get(&key(&server, &user_id))
            .map_or(0, |l| l.wrong);
        if wrong >= MAX_WRONG {
            return Err(SdkError::SignInRequired);
        }
        self.open(&server, &user_id)
    }

    /// The active profile, which must be there.
    fn locked_active(&self) -> Result<(EndpointKey, UserId), SdkError> {
        self.active().ok_or_else(|| {
            SdkError::InvalidInput("no profile is active: Downloads::set_profile first".into())
        })
    }

    fn open(&self, server: &EndpointKey, user_id: &UserId) -> Result<(), SdkError> {
        if let Some(active) = self.active.lock().as_mut()
            && active.server == *server
            && active.user_id == *user_id
        {
            active.unlocked = true;
        }
        Ok(())
    }

    /// The server said whether `server`'s `user_id` asks for their PIN
    /// here, as this device just set it. Off drops the hash kept.
    pub fn seen(self: &Arc<Self>, server: &EndpointKey, user_id: &UserId, pin_required: bool) {
        if self.note(server, user_id, pin_required, None) || self.unsaved() {
            self.save_later();
        }
    }

    /// Taken before a read of the server's that says whether the PIN is
    /// asked for here, for [`Locks::seen_as_of`].
    pub fn asking(&self) -> u64 {
        self.required.load(Ordering::SeqCst)
    }

    /// [`Locks::seen`], from a read sent at `asked` ([`Locks::asking`]).
    /// Its off is older than the profile's PIN required here since, so
    /// it is not taken: the server answered before it heard of it. Its
    /// on is always taken, and so is what it says of other profiles.
    pub fn seen_as_of(
        self: &Arc<Self>,
        asked: u64,
        server: &EndpointKey,
        user_id: &UserId,
        pin_required: bool,
    ) {
        if self.note(server, user_id, pin_required, Some(asked)) || self.unsaved() {
            self.save_later();
        }
    }

    /// [`Locks::seen`] in memory: whether that changed anything, counted
    /// as said if it did.
    fn note(
        &self,
        server: &EndpointKey,
        user_id: &UserId,
        pin_required: bool,
        asked: Option<u64>,
    ) -> bool {
        let mut profiles = self.profiles.lock();
        let k = key(server, user_id);
        let required_since = |asked: u64| {
            self.required_at
                .lock()
                .get(&k)
                .is_some_and(|&at| at > asked)
        };
        if !pin_required && asked.is_some_and(required_since) {
            return false;
        }
        let changed = if pin_required {
            let lock = profiles.entry(k).or_default();
            let changed = !lock.pin_required;
            lock.pin_required = true;
            changed
        } else {
            self.forget(&mut profiles, k)
        };
        if changed {
            self.said.fetch_add(1, Ordering::SeqCst);
        }
        changed
    }

    /// `server`'s `user_id` asks for their PIN here from now on, as this
    /// device just told the server: kept before this returns, so a
    /// restart right after still asks. Locked in memory even when it
    /// cannot be kept; that is the error, and asking again saves again.
    ///
    /// The save is a task of its own, awaited: a caller that stops
    /// waiting (an app dropping the call once the server took it) does
    /// not drop the only save of it.
    pub async fn require(
        self: &Arc<Self>,
        server: &EndpointKey,
        user_id: &UserId,
    ) -> Result<(), SdkError> {
        {
            // Under the profiles' lock, as `note` reads it: a read of the
            // server's answered after this is either before it or after.
            let _profiles = self.profiles.lock();
            let at = self.required.fetch_add(1, Ordering::SeqCst) + 1;
            self.required_at.lock().insert(key(server, user_id), at);
        }
        self.note(server, user_id, true, None);
        let locks = self.clone();
        super::joined(tokio::spawn(async move { locks.try_save().await })).await
    }

    /// Whether `server`'s `user_id` is kept here as asking for their PIN:
    /// `None` with nothing kept for them. What [`Locks::undo_require`]
    /// puts back.
    pub fn required_here(&self, server: &EndpointKey, user_id: &UserId) -> Option<bool> {
        self.profiles
            .lock()
            .get(&key(server, user_id))
            .map(|l| l.pin_required)
    }

    /// The server refused the PIN [`Locks::require`]d here ahead of it:
    /// `server`'s `user_id` is kept as it was `before`
    /// ([`Locks::required_here`]), and saved. A PIN or wrong ones kept
    /// meanwhile stay.
    pub async fn undo_require(&self, server: &EndpointKey, user_id: &UserId, before: Option<bool>) {
        {
            let mut profiles = self.profiles.lock();
            let k = key(server, user_id);
            match before {
                None if profiles
                    .get(&k)
                    .is_some_and(|l| l.pin_check.is_none() && l.wrong == 0) =>
                {
                    profiles.remove(&k);
                }
                before => {
                    if let Some(lock) = profiles.get_mut(&k) {
                        lock.pin_required = before.unwrap_or(false);
                    }
                }
            }
            self.said.fetch_add(1, Ordering::SeqCst);
        }
        self.save().await;
    }

    /// A session of `server`'s `user_id` started locked: its PIN is asked
    /// for here. One that did not says nothing (its connection may have
    /// been unlocked).
    pub fn session_locked(self: &Arc<Self>, server: &EndpointKey, user_id: &UserId, locked: bool) {
        if locked {
            self.seen(server, user_id, true);
        }
    }

    /// `pin` unlocked `server`'s `user_id` online: kept to check offline,
    /// with the wrong ones counted here forgotten, and the profile open
    /// here if it is the active one.
    pub async fn unlocked_online(&self, server: &EndpointKey, user_id: &UserId, pin: &str) {
        let check = hash(pin).await;
        {
            let mut profiles = self.profiles.lock();
            let lock = profiles.entry(key(server, user_id)).or_default();
            lock.pin_required = true;
            lock.wrong = 0;
            if check.is_some() {
                lock.pin_check = check;
            }
        }
        let _ = self.open(server, user_id);
        self.save().await;
    }

    /// `server`'s `user_id` set their PIN to `pin` here.
    pub async fn pin_set(&self, server: &EndpointKey, user_id: &UserId, pin: &str) {
        let Some(check) = hash(pin).await else {
            return;
        };
        self.profiles
            .lock()
            .entry(key(server, user_id))
            .or_default()
            .pin_check = Some(check);
        self.save().await;
    }

    /// `server`'s `user_id`'s PIN changed elsewhere; `required`, whether
    /// they have one now. Without one, as [`Locks::pin_cleared`]. With a
    /// new one, the PIN kept to check offline is the old one: it goes, and
    /// the profile, if active, locks again where its PIN is asked for.
    pub async fn pin_changed(&self, server: &EndpointKey, user_id: &UserId, required: bool) {
        if !required {
            return self.pin_cleared(server, user_id).await;
        }
        {
            let mut profiles = self.profiles.lock();
            let Some(lock) = profiles.get_mut(&key(server, user_id)) else {
                return;
            };
            lock.pin_check = None;
            lock.wrong = 0;
        }
        if let Some(active) = self.active.lock().as_mut()
            && active.server == *server
            && active.user_id == *user_id
        {
            active.unlocked = false;
        }
        self.save().await;
    }

    /// `server`'s `user_id` has no PIN now: nothing is asked for here.
    pub async fn pin_cleared(&self, server: &EndpointKey, user_id: &UserId) {
        let removed = self.forget(&mut self.profiles.lock(), key(server, user_id));
        if removed {
            self.save().await;
        }
    }
}

/// How long the next PIN waits after `wrong` wrong ones in a row.
fn wait_after(wrong: u32) -> Duration {
    match wrong.checked_sub(FREE_TRIES) {
        None => Duration::ZERO,
        Some(over) => Duration::from_secs(2u64 << over.min(16)).min(MAX_WAIT),
    }
}

/// `pin` as an Argon2id PHC string; `None`, logged, if it cannot be made.
async fn hash(pin: &str) -> Option<String> {
    let pin = zeroize::Zeroizing::new(pin.to_owned());
    let made = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(pin.as_bytes())
            .map(|h: PasswordHash| h.to_string())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())
    .flatten();
    made.inspect_err(|e| tracing::warn!(error = %e, "the PIN cannot be kept for offline"))
        .ok()
}

/// `pin` is the one `check` was made from.
async fn verify(pin: &str, check: String) -> Result<bool, SdkError> {
    let pin = zeroize::Zeroizing::new(pin.to_owned());
    tokio::task::spawn_blocking(move || {
        let parsed = PasswordHash::new(&check)
            .map_err(|e| SdkError::Downloads(format!("the PIN kept here cannot be read: {e}")))?;
        Ok(Argon2::default()
            .verify_password(pin.as_bytes(), &parsed)
            .is_ok())
    })
    .await
    .map_err(|e| SdkError::Downloads(e.to_string()))?
}

#[cfg(test)]
mod tests;
