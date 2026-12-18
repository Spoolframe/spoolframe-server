//! The session service, without a handler: a PIN set and checked as the
//! lock screen and the web UI's pinSet check it, and a Plex link as a
//! device is shown it.

use std::time::Duration;

use spoolframe_admin_api::PlexSyncRun;
use spoolframe_protocol::{PinProof, PlexLink, PlexSyncSummary, SessionId};
use spoolframe_types::{Platform, Role};

use super::SessionError;
use super::account::{check_pin, plex_link, set_pin, set_pin_required};
use crate::auth::{
    self, Auth, ProfileListener, ProfileNews, ProfileTicket, RECENT_SIGN_IN, UnlockError,
};
use crate::context::{Caller, ClientInfo, Negotiated};
use crate::plex_accounts::{AccountLink, Link};
use crate::principal::Who;
use crate::store::Store;
use crate::store::sessions::{SessionBinding, SessionUser};

/// Auth over a store of its own with one user, `alice`, and a caller
/// signed in as her `signed_in_ago` before now. The last part holds the
/// directory.
async fn harness(test: &str, signed_in_ago: Duration) -> (Auth, Caller, impl Sized) {
    let dir = crate::store::test_helpers::state_dir(&format!("services-session-{test}")).await;
    let store = Store::open(dir.as_ref())
        .await
        .unwrap()
        .with_clock(spoolframe_kernel::clock::Clock::frozen());
    let user = store
        .add_user("alice", None, "phc", Role::Consumer)
        .await
        .unwrap();
    let authenticated_at = store.now() - signed_in_ago.as_secs() as i64;
    let caller = Caller {
        who: Who::Local(SessionUser {
            user,
            username: "alice".into(),
            display_name: "alice".into(),
            role: Role::Consumer,
            pin_required: false,
            authenticated_at,
            signed_in_with: None,
            password_change_only: false,
        }),
        session: SessionId::from("session"),
        device: iroh::SecretKey::from_bytes(&[7; 32]).public(),
        origin: spoolframe_session::connection_id::ConnectionId::next(),
        unlocked: true,
        client: ClientInfo {
            platform: Platform::Ios,
            device_name: None,
            client_name: "test".into(),
            language: None,
        },
        negotiated: Negotiated::default(),
        hidden: Default::default(),
    };
    (Auth::new(store), caller, dir)
}

/// `caller`'s user, whose PIN is `pin` from now.
async fn with_pin(auth: &Auth, caller: &Caller, pin: &str) {
    let user = caller.who.local().unwrap().user;
    let phc = auth::hash_pin(pin).await.unwrap();
    let digits = auth::pin_digits(pin).unwrap();
    auth.store().set_pin(user, &phc, digits).await.unwrap();
}

/// Whether `caller`'s user has a PIN now, and of how many digits.
async fn pin_digits(auth: &Auth, caller: &Caller) -> Option<u8> {
    let user = caller.who.local().unwrap().user;
    auth.store()
        .pin_info(user)
        .await
        .unwrap()
        .and_then(|pin| pin.digits)
}

/// A PIN already set is changed only with a proof: a session alone, however
/// fresh its sign-in, is refused and the PIN kept (A-14).
#[tokio::test]
async fn a_pin_is_not_changed_without_a_proof() {
    let (auth, caller, _dir) = harness("change-no-proof", Duration::ZERO).await;
    with_pin(&auth, &caller, "1234").await;
    let set = set_pin(&auth, &caller, "567890", None).await;
    assert!(
        matches!(&set, Err(SessionError::Invalid(why)) if why.contains("current PIN")),
        "{set:?}"
    );
    assert_eq!(pin_digits(&auth, &caller).await, Some(4));
}

/// The first PIN needs a recent sign-in: a session left signed in on a
/// device puts none on the account.
#[tokio::test]
async fn a_first_pin_needs_a_recent_sign_in() {
    let stale = RECENT_SIGN_IN + Duration::from_secs(60);
    let (auth, caller, _dir) = harness("first-stale", stale).await;
    let set = set_pin(&auth, &caller, "1234", None).await;
    assert!(
        matches!(set, Err(SessionError::RecentSignInRequired)),
        "{set:?}"
    );
    assert_eq!(pin_digits(&auth, &caller).await, None);
}

/// A wrong PIN offered as the proof is refused as at the lock screen, and
/// the PIN kept.
#[tokio::test]
async fn a_wrong_pin_is_no_proof() {
    let (auth, caller, _dir) = harness("wrong-proof", Duration::ZERO).await;
    with_pin(&auth, &caller, "1234").await;
    let proof = PinProof::Pin { pin: "4321".into() };
    let set = set_pin(&auth, &caller, "567890", Some(proof)).await;
    assert!(
        matches!(set, Err(SessionError::Pin(UnlockError::Wrong))),
        "{set:?}"
    );
    assert_eq!(pin_digits(&auth, &caller).await, Some(4));
}

/// The right PIN as the proof changes it, whenever the session signed in.
#[tokio::test]
async fn the_current_pin_is_a_proof() {
    let stale = RECENT_SIGN_IN + Duration::from_secs(60);
    let (auth, caller, _dir) = harness("right-proof", stale).await;
    with_pin(&auth, &caller, "1234").await;
    let proof = PinProof::Pin { pin: "1234".into() };
    set_pin(&auth, &caller, "567890", Some(proof))
        .await
        .unwrap();
    assert_eq!(pin_digits(&auth, &caller).await, Some(6));
}

/// UnlockProfile's check: the user's PIN passes, another is wrong. What it
/// unlocks is the handler's; the service only checks.
#[tokio::test]
async fn an_unlock_passes_only_with_the_user_s_pin() {
    let (auth, caller, _dir) = harness("unlock", Duration::ZERO).await;
    with_pin(&auth, &caller, "1234").await;
    let wrong = check_pin(&auth, &caller, "4321").await;
    assert!(
        matches!(wrong, Err(SessionError::Pin(UnlockError::Wrong))),
        "{wrong:?}"
    );
    check_pin(&auth, &caller, "1234").await.unwrap();
}

/// What a connection would be told of a profile's changes, kept.
#[derive(Debug, Default, Clone)]
struct Told(std::sync::Arc<parking_lot::Mutex<Vec<ProfileNews>>>);

impl Told {
    fn news(&self) -> Vec<ProfileNews> {
        self.0.lock().clone()
    }
}

impl ProfileListener for Told {
    fn ticket(&self, _: crate::store::users::LocalUserId) -> Box<dyn ProfileTicket> {
        Box::new(self.clone())
    }
}

impl ProfileTicket for Told {
    fn tell(self: Box<Self>, news: &ProfileNews) {
        self.0.lock().push(news.clone());
    }
}

/// Turning the PIN on for the caller's own device keeps its connection's
/// lock first, then tells the others: a connection told before would ask
/// the device for a PIN while the one that turned it on is still being
/// let off. Fails if the news is told before the hook runs.
#[tokio::test]
async fn the_pin_required_news_follows_the_local_lock_update() {
    let (auth, caller, _dir) = harness("required-order", Duration::ZERO).await;
    with_pin(&auth, &caller, "1234").await;
    let user = caller.who.local().unwrap().user;
    let device = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
    auth.store()
        .create_session(
            "token",
            user,
            &SessionBinding::Endpoint {
                endpoint_id: device,
                device_name: None,
                platform: Platform::Ios,
            },
            auth.store().now() + 3600,
            None,
        )
        .await
        .unwrap();
    let told = Told::default();
    auth.on_profile(told.clone());
    let mut seen = None;
    set_pin_required(&auth, &caller, None, true, |this_device| {
        seen = Some((this_device, told.news()));
    })
    .await
    .unwrap();
    assert_eq!(
        seen,
        Some((true, Vec::new())),
        "the news was told before the caller's connection kept its lock"
    );
    assert_eq!(
        told.news(),
        [ProfileNews::PinChanged {
            user,
            required: true,
            device: Some(device.to_string()),
            except: Some(caller.origin),
        }]
    );
}

fn run() -> PlexSyncRun {
    PlexSyncRun {
        at: 1_790_000_100,
        libraries: 2,
        pulled: 3,
        pushed: 4,
        skipped: 5,
        failed: 1,
        notes: vec!["Cabin movies skipped".into()],
    }
}

#[test]
fn a_linked_account_is_shown_with_its_last_sync_and_never_its_token() {
    let link = Link::Account(AccountLink {
        token: "plex-token".into(),
        username: Some("alice_plex".into()),
        email: Some("alice@example.com".into()),
        linked_at: 1_790_000_000,
    });
    let shown = plex_link(Some(link), (Some(run()), true)).unwrap();
    assert_eq!(
        shown,
        PlexLink {
            username: Some("alice_plex".into()),
            email: Some("alice@example.com".into()),
            by_config: false,
            linked_at: Some(spoolframe_types::serde_time::unix_seconds::from_wire(
                1_790_000_000
            )),
            last_sync: Some(PlexSyncSummary {
                at: 1_790_000_100,
                libraries: 2,
                pulled: 3,
                pushed: 4,
                skipped: 5,
                failed: 1,
            }),
            syncing: true,
        }
    );
    // What is sent: the link as it is encoded in its reply.
    let wire = spoolframe_protocol::codec::encode(&Some(shown)).unwrap();
    assert!(!wire.windows(10).any(|w| w == b"plex-token"));
}

#[test]
fn the_config_s_owner_link_has_no_account_details() {
    let shown = plex_link(Some(Link::Owner), (None, false)).unwrap();
    assert!(shown.by_config);
    assert_eq!(
        (shown.username, shown.linked_at, shown.last_sync),
        (None, None, None)
    );
}

#[test]
fn no_link_is_none_whatever_the_sync_says() {
    assert_eq!(plex_link(None, (Some(run()), false)), None);
}
