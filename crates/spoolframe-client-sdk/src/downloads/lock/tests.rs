use super::*;
use crate::storage::MemoryStorage;

fn s() -> spoolframe_protocol::EndpointKey {
    crate::test_fixtures::key_of("server-key")
}
const PARENT: &str = "local:parent";
const CHILD: &str = "local:child";

fn parent() -> spoolframe_protocol::UserId {
    PARENT.into()
}

fn child() -> spoolframe_protocol::UserId {
    CHILD.into()
}

/// Locks kept in `storage`, with the parent's PIN `1234` asked for here
/// and known from an online unlock, the parent's profile shown.
async fn parent_locked(storage: Arc<MemoryStorage>) -> Arc<Locks> {
    let locks = Arc::new(Locks::default());
    locks.load(storage).await.unwrap();
    locks.unlocked_online(&s(), &parent(), "1234").await;
    locks.set_active(&s(), &child());
    locks.set_active(&s(), &parent());
    locks
}

#[tokio::test]
async fn a_profile_with_no_pin_asked_here_is_open() {
    let locks = Arc::new(Locks::default());
    locks.seen(&s(), &parent(), false);
    locks.set_active(&s(), &parent());
    assert!(!locks.is_locked(&s(), &parent()));
}

#[tokio::test]
async fn a_profile_whose_pin_is_asked_here_starts_locked_and_its_pin_opens_it() {
    let locks = parent_locked(Arc::default()).await;
    assert!(locks.is_locked(&s(), &parent()));
    assert!(matches!(
        locks.unlock_offline("0000").await,
        Err(SdkError::InvalidCredentials)
    ));
    assert!(locks.is_locked(&s(), &parent()));
    locks.unlock_offline("1234").await.unwrap();
    assert!(!locks.is_locked(&s(), &parent()));
}

/// The child picks the parent's profile after it was unlocked and left:
/// locked again.
#[tokio::test]
async fn switching_away_and_back_locks_it_again() {
    let locks = parent_locked(Arc::default()).await;
    locks.unlock_offline("1234").await.unwrap();
    locks.set_active(&s(), &parent());
    assert!(
        !locks.is_locked(&s(), &parent()),
        "the same profile again stays open"
    );
    locks.set_active(&s(), &child());
    assert!(!locks.is_locked(&s(), &child()));
    locks.set_active(&s(), &parent());
    assert!(locks.is_locked(&s(), &parent()));
}

#[tokio::test]
async fn after_three_wrong_pins_the_next_waits() {
    let locks = parent_locked(Arc::default()).await;
    for _ in 0..FREE_TRIES {
        assert!(matches!(
            locks.unlock_offline("0000").await,
            Err(SdkError::InvalidCredentials)
        ));
    }
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::RateLimited { retry_after }) if retry_after > Duration::ZERO
    ));
    assert!(locks.is_locked(&s(), &parent()));
}

/// Ten wrong in a row: neither the PIN nor the owner opens it offline,
/// until an online unlock.
#[tokio::test]
async fn ten_wrong_pins_keep_it_locked_until_an_online_unlock() {
    let locks = parent_locked(Arc::default()).await;
    // Nine wrong, long enough ago that the tenth need not wait.
    locks
        .profiles
        .lock()
        .get_mut(&key(&s(), &parent()))
        .unwrap()
        .wrong = MAX_WRONG - 1;
    assert!(matches!(
        locks.unlock_offline("0000").await,
        Err(SdkError::SignInRequired)
    ));
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::SignInRequired)
    ));
    assert!(matches!(
        locks.unlock_by_owner(),
        Err(SdkError::SignInRequired)
    ));
    locks.unlocked_online(&s(), &parent(), "1234").await;
    assert!(!locks.is_locked(&s(), &parent()));
    locks.set_active(&s(), &child());
    locks.set_active(&s(), &parent());
    locks.unlock_offline("1234").await.unwrap();
}

/// A PIN never given here since the lock came: the owner's own unlock
/// opens it.
#[tokio::test]
async fn with_no_pin_known_here_the_owner_unlocks() {
    let locks = Arc::new(Locks::default());
    locks.session_locked(&s(), &parent(), true);
    locks.set_active(&s(), &parent());
    assert!(locks.is_locked(&s(), &parent()));
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::NoOfflinePin)
    ));
    locks.unlock_by_owner().unwrap();
    assert!(!locks.is_locked(&s(), &parent()));
}

/// Locked offline as the device last knew it: what is kept comes back
/// with the client.
#[tokio::test]
async fn the_lock_is_kept_across_restarts() {
    let storage = Arc::new(MemoryStorage::default());
    parent_locked(storage.clone()).await;
    let again = Arc::new(Locks::default());
    again.load(storage).await.unwrap();
    again.set_active(&s(), &parent());
    assert!(again.is_locked(&s(), &parent()));
    again.unlock_offline("1234").await.unwrap();
}

/// A session that started unlocked does not turn the lock off: its
/// connection may have been unlocked. The server saying it is off does.
#[tokio::test]
async fn only_the_server_s_setting_turns_it_off() {
    let locks = parent_locked(Arc::default()).await;
    locks.session_locked(&s(), &parent(), false);
    assert!(locks.is_locked(&s(), &parent()));
    locks.seen(&s(), &parent(), false);
    assert!(!locks.is_locked(&s(), &parent()));
    // And the hash with it: turned on again, the PIN is unknown here.
    locks.seen(&s(), &parent(), true);
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::NoOfflinePin)
    ));
}

/// A PIN set here replaces the one kept.
#[tokio::test]
async fn a_pin_set_here_is_the_one_checked() {
    let locks = parent_locked(Arc::default()).await;
    locks.pin_set(&s(), &parent(), "987654").await;
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::InvalidCredentials)
    ));
    locks.unlock_offline("987654").await.unwrap();
}

/// Locks over a kept record that cannot be read (damaged, or written by
/// a newer client), the parent's profile shown.
async fn unreadable_record() -> (Arc<MemoryStorage>, Arc<Locks>) {
    let storage = Arc::new(MemoryStorage::default());
    storage
        .set_secret(keys::OFFLINE_LOCKS, Some(b"{not the locks".to_vec()))
        .await
        .unwrap();
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    locks.set_active(&s(), &parent());
    (storage, locks)
}

/// A kept record that cannot be read could have asked for any profile's
/// PIN: each stays locked until its server says otherwise.
#[tokio::test]
async fn an_unreadable_record_keeps_every_profile_locked() {
    let (_, locks) = unreadable_record().await;
    assert!(locks.is_locked(&s(), &parent()));
}

#[tokio::test]
async fn an_unreadable_record_opens_no_profile_by_a_pin() {
    let (_, locks) = unreadable_record().await;
    assert!(matches!(
        locks.unlock_offline("1234").await,
        Err(SdkError::NoOfflinePin)
    ));
}

/// The server saying a profile has no PIN opens it, and the owner's own
/// unlock opens one still unknown.
#[tokio::test]
async fn an_unreadable_record_gives_way_to_the_server_and_the_owner() {
    let (_, locks) = unreadable_record().await;
    locks.seen(&s(), &child(), false);
    locks.unlock_by_owner().unwrap();
    assert_eq!(
        (
            locks.is_locked(&s(), &child()),
            locks.is_locked(&s(), &parent())
        ),
        (false, false)
    );
}

/// What could not be read is not written over with less: the record
/// written again keeps every profile it does not name locked, so the
/// next start is as locked.
#[tokio::test]
async fn an_unreadable_record_is_written_again_no_less_locked() {
    let (storage, locks) = unreadable_record().await;
    locks.seen(&s(), &child(), false);
    locks.unlocked_online(&s(), &child(), "1234").await;
    let again = Arc::new(Locks::default());
    again.load(storage).await.unwrap();
    again.set_active(&s(), &parent());
    assert!(again.is_locked(&s(), &parent()));
}

/// An unreadable record does not keep offline unlocks from being kept
/// for good: the next save writes the record again, with what could not
/// be read kept aside once. The PIN of an online unlock then opens the
/// profile offline after a restart.
#[tokio::test]
async fn an_unreadable_record_is_kept_aside_and_a_new_pin_kept_across_restarts() {
    let (storage, locks) = unreadable_record().await;
    locks.unlocked_online(&s(), &parent(), "1234").await;
    let again = Arc::new(Locks::default());
    again.load(storage.clone()).await.unwrap();
    again.set_active(&s(), &parent());
    let opened = again.unlock_offline("1234").await;
    let kept_aside = storage
        .secret(keys::OFFLINE_LOCKS_UNREADABLE)
        .await
        .unwrap();
    again.set_active(&s(), &child());
    assert!(opened.is_ok(), "{opened:?}");
    assert_eq!(kept_aside.as_deref(), Some(&b"{not the locks"[..]));
    assert!(
        again.is_locked(&s(), &child()),
        "a profile it never named stays locked"
    );
}

/// A storage whose secret writes wait while [`Gated::gate`] is held, and
/// say when one begins.
#[derive(Default)]
struct Gated {
    inner: MemoryStorage,
    gate: tokio::sync::Mutex<()>,
    writing: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Storage for Gated {
    async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, crate::storage::StorageError> {
        self.inner.secret(key).await
    }
    async fn set_secret(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), crate::storage::StorageError> {
        self.writing.notify_one();
        let _open = self.gate.lock().await;
        self.inner.set_secret(key, value).await
    }
    async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, crate::storage::StorageError> {
        self.inner.data(key).await
    }
    async fn set_data(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), crate::storage::StorageError> {
        self.inner.set_data(key, value).await
    }
}

/// The PIN changes elsewhere while a right PIN's unlock is being saved:
/// the profile stays locked, not opened by the unlock once it is saved.
#[tokio::test]
async fn a_pin_changed_while_an_unlock_is_saved_keeps_it_locked() {
    use futures_util::FutureExt;
    let storage = Arc::new(Gated::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    locks.unlocked_online(&s(), &parent(), "1234").await;
    locks.set_active(&s(), &child());
    locks.set_active(&s(), &parent());
    // The setup's own writes said so already: that is not the unlock's.
    let _ = storage.writing.notified().now_or_never();
    let gate = storage.gate.lock().await;
    let unlocking = tokio::spawn({
        let locks = locks.clone();
        async move { locks.unlock_offline("1234").await }
    });
    storage.writing.notified().await;
    let parent_id = parent();
    let server = s();
    let mut changing = std::pin::pin!(locks.pin_changed(&server, &parent_id, true));
    assert!((&mut changing).now_or_never().is_none());
    drop(gate);
    changing.await;
    let _ = unlocking.await.unwrap();
    assert!(locks.is_locked(&s(), &parent()));
}

/// Two PINs given at once with one wrong one left before the limit: the
/// first, wrong, reaches the limit, and the second is not checked.
#[tokio::test]
async fn pins_given_at_once_are_checked_one_after_another() {
    let locks = parent_locked(Arc::default()).await;
    {
        let mut profiles = locks.profiles.lock();
        let lock = profiles.get_mut(&key(&s(), &parent())).unwrap();
        lock.wrong = MAX_WRONG - 1;
        lock.wrong_at = 0;
    }
    let (wrong, right) = tokio::join!(locks.unlock_offline("0000"), locks.unlock_offline("1234"));
    assert!(matches!(wrong, Err(SdkError::SignInRequired)), "{wrong:?}");
    assert!(matches!(right, Err(SdkError::SignInRequired)), "{right:?}");
}

/// The PIN changes elsewhere while the old one is being checked: the
/// check, right for the old PIN, opens nothing.
#[tokio::test]
async fn a_pin_changed_while_it_is_checked_opens_nothing() {
    use futures_util::FutureExt;
    let locks = parent_locked(Arc::default()).await;
    let mut checking = std::pin::pin!(locks.unlock_offline("1234"));
    assert!((&mut checking).now_or_never().is_none());
    locks.pin_changed(&s(), &parent(), true).await;
    assert!(checking.await.is_err());
    assert!(locks.is_locked(&s(), &parent()));
}

/// A PIN kept before argon2 0.6 (by 0.5.3) still checks offline.
#[tokio::test]
async fn a_pin_kept_by_argon2_0_5_still_checks() {
    const MADE_BY_0_5: &str = "$argon2id$v=19$m=19456,t=2,p=1$OUvtUnxqHJOhhNri7jMXXg$\
                               rsEGau+8AwlcZf7MqbxbuoF/5tZ6dvMeByUyEM3IX8s";
    assert!(verify("4321", MADE_BY_0_5.into()).await.unwrap());
    assert!(!verify("1234", MADE_BY_0_5.into()).await.unwrap());
    let made_now = hash("4321").await.unwrap();
    assert!(verify("4321", made_now).await.unwrap());
}

/// A storage whose secret writes fail while [`Refusing::refuse`] is set
/// (the Keychain locked, the disk full), and say when one was tried.
#[derive(Default)]
struct Refusing {
    inner: MemoryStorage,
    refuse: AtomicBool,
    tried: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Storage for Refusing {
    async fn secret(&self, key: &str) -> Result<Option<Vec<u8>>, crate::storage::StorageError> {
        self.inner.secret(key).await
    }
    async fn set_secret(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), crate::storage::StorageError> {
        let refused = self.refuse.load(Ordering::SeqCst);
        let set = if refused {
            Err(crate::storage::StorageError("refused".into()))
        } else {
            self.inner.set_secret(key, value).await
        };
        self.tried.notify_one();
        set
    }
    async fn data(&self, key: &str) -> Result<Option<Vec<u8>>, crate::storage::StorageError> {
        self.inner.data(key).await
    }
    async fn set_data(
        &self,
        key: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), crate::storage::StorageError> {
        self.inner.set_data(key, value).await
    }
}

/// The parent's profile is locked by locks read again from `storage`:
/// what a restart finds.
async fn locked_after_restart(storage: Arc<Refusing>) -> bool {
    let again = Arc::new(Locks::default());
    again.load(storage).await.unwrap();
    again.set_active(&s(), &parent());
    again.is_locked(&s(), &parent())
}

/// The server says the PIN is asked for here while the storage refuses
/// to keep it: said again once the storage takes it, it is kept, not
/// taken as known already.
#[tokio::test]
async fn a_pin_asked_for_that_was_not_kept_is_kept_when_said_again() {
    let storage = Arc::new(Refusing::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    storage.refuse.store(true, Ordering::SeqCst);
    locks.seen(&s(), &parent(), true);
    storage.tried.notified().await;
    storage.refuse.store(false, Ordering::SeqCst);
    locks.seen(&s(), &parent(), true);
    let kept = tokio::time::timeout(Duration::from_secs(5), async {
        while !locked_after_restart(storage.clone()).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(kept.is_ok(), "the PIN asked for was never kept");
}

/// Turning the PIN on here is kept before it is answered: a restart
/// right after finds the profile locked.
#[tokio::test]
async fn a_pin_required_here_is_kept_before_it_is_answered() {
    let storage = Arc::new(Refusing::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    locks.require(&s(), &parent()).await.unwrap();
    assert!(locked_after_restart(storage).await);
}

/// Turning the PIN on here while the storage refuses to keep it is the
/// call's error; asked again once the storage takes it, it is kept.
#[tokio::test]
async fn a_pin_required_here_that_cannot_be_kept_is_an_error_and_kept_when_asked_again() {
    let storage = Arc::new(Refusing::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    storage.refuse.store(true, Ordering::SeqCst);
    assert!(matches!(
        locks.require(&s(), &parent()).await,
        Err(SdkError::Storage(_))
    ));
    assert!(!locked_after_restart(storage.clone()).await);
    storage.refuse.store(false, Ordering::SeqCst);
    locks.require(&s(), &parent()).await.unwrap();
    assert!(locked_after_restart(storage).await);
}

/// Codex review of 0.21.3: the caller stops waiting (an app dropping the
/// call) once the server took the PIN on, while the save waits its turn:
/// the save still happens.
#[tokio::test]
async fn a_pin_required_here_is_kept_when_its_caller_stops_waiting() {
    use futures_util::FutureExt;
    let storage = Arc::new(Refusing::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    let saving = locks.saving.lock().await;
    {
        let parent_id = parent();
        let server = s();
        let mut requiring = std::pin::pin!(locks.require(&server, &parent_id));
        assert!((&mut requiring).now_or_never().is_none());
    }
    drop(saving);
    let kept = tokio::time::timeout(Duration::from_secs(5), async {
        while !locked_after_restart(storage.clone()).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(kept.is_ok(), "the PIN asked for was never kept");
}

/// Codex review of 0.21.3: the server's answer to a read sent before the
/// PIN was required here says no PIN is asked for; it arrives after. The
/// requirement stands, and is kept.
#[tokio::test]
async fn an_answer_older_than_a_pin_required_here_does_not_undo_it() {
    let storage = Arc::new(Refusing::default());
    let locks = Arc::new(Locks::default());
    locks.load(storage.clone()).await.unwrap();
    let asked = locks.asking();
    locks.require(&s(), &parent()).await.unwrap();
    locks.seen_as_of(asked, &s(), &parent(), false);
    locks.set_active(&s(), &parent());
    assert!(locks.is_locked(&s(), &parent()));
    assert!(locked_after_restart(storage).await);
}

/// What the server says of a read sent after the PIN was required here
/// is its word: off is off.
#[tokio::test]
async fn an_answer_newer_than_a_pin_required_here_turns_it_off() {
    let locks = Arc::new(Locks::default());
    locks.require(&s(), &parent()).await.unwrap();
    let asked = locks.asking();
    locks.seen_as_of(asked, &s(), &parent(), false);
    locks.set_active(&s(), &parent());
    assert!(!locks.is_locked(&s(), &parent()));
}

/// Codex review of 0.21.3: the child's PIN required here while a read
/// that says the parent's is off is on its way: that answer is the
/// parent's, and taken.
#[tokio::test]
async fn a_pin_required_for_one_profile_does_not_hold_back_another_s_answer() {
    let locks = Arc::new(Locks::default());
    locks.require(&s(), &parent()).await.unwrap();
    let asked = locks.asking();
    locks.require(&s(), &child()).await.unwrap();
    locks.seen_as_of(asked, &s(), &parent(), false);
    locks.set_active(&s(), &parent());
    assert!(!locks.is_locked(&s(), &parent()));
}
