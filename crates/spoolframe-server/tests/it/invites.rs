//! Invites (P6-01): an admin makes one over the admin API, and a device
//! with nothing but its link redeems it over the client protocol, making
//! its own account. The server here is off the LAN; its link's addresses
//! are its own, as `network.announce` tells them.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use jsonrpsee::ws_client::{HeaderMap, WsClient, WsClientBuilder};
use spoolframe_admin_api::{
    AdminApiClient, InviteCreated, InviteKind, MeApiClient, NewInvite, Role, error_code, invite,
};
use spoolframe_protocol::invite::{normalize_code, parse_link};
use spoolframe_protocol::rpc::RpcRequest;
use spoolframe_protocol::{
    Error, RedeemInvite, Reply, Request, RequestEnvelope, Response, WhoAmIReply,
};
use spoolframe_server::admin::{Admin, Origins, StatusSource, TrustedProxies};
use spoolframe_server::auth::{Bucket, hash_password};

use crate::admin::{anonymous, code, creds, with_token};
use crate::support::{
    self, LogCapture, ServerOptions, TestClient, TestServer, alone, mkv_capabilities, movie,
};

/// Where browsers reach the admin API beside the server.
const PUBLIC_URL: &str = "https://media.example.org";

/// A server with root as its admin, the admin API beside it over the same
/// store, and root signed in to it just now.
struct Invites {
    server: TestServer,
    addr: SocketAddr,
    root: WsClient,
    root_token: String,
}

impl Invites {
    async fn start(test: &str) -> Self {
        Self::start_with(test, ServerOptions::default()).await
    }

    async fn start_with(test: &str, options: ServerOptions) -> Self {
        let server = TestServer::start_with(support::fresh_dir(test).await, options).await;
        let phc = hash_password("correct horse").await.unwrap();
        server
            .store
            .add_user("root", None, &phc, Role::Admin)
            .await
            .unwrap();
        let status = StatusSource::new(
            server.name.clone(),
            server.server_id.clone(),
            support::transcoding(),
        );
        status.set_endpoint_id(spoolframe_kernel::identity::endpoint_key(
            &server.server.id(),
        ));
        status.set_told(server.server.told());
        let origins = Origins::Exactly(PUBLIC_URL.to_owned());
        let (addr, handle) = spoolframe_server::admin::serve(
            "127.0.0.1:0".parse().unwrap(),
            Admin {
                status: Arc::new(status),
                ..crate::admin::admin(server.auth.clone(), None)
            },
            origins,
            TrustedProxies::default(),
        )
        .await
        .unwrap();
        std::mem::forget(handle);
        let root_token = anonymous(addr)
            .await
            .login(creds("root", "correct horse"))
            .await
            .unwrap()
            .token;
        let root = with_token(addr, &root_token).await;
        Self {
            server,
            addr,
            root,
            root_token,
        }
    }

    /// Made as the CLI makes it: with no page origin, by "server CLI".
    async fn create(&self, invite: NewInvite) -> InviteCreated {
        self.root.invite_create(invite).await.unwrap()
    }

    /// Made in the web UI: by root.
    async fn create_from_page(&self, invite: NewInvite) -> InviteCreated {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", self.root_token).parse().unwrap(),
        );
        headers.insert("origin", PUBLIC_URL.parse().unwrap());
        let page = WsClientBuilder::default()
            .set_headers(headers)
            .build(format!("ws://{}", self.addr))
            .await
            .unwrap();
        page.invite_create(invite).await.unwrap()
    }

    /// A device the server has never seen, past `Hello`, able to play the
    /// stand-in MKV.
    async fn stranger(&self) -> TestClient {
        let device = self.server.client().await;
        device.hello_with(None, Some(mkv_capabilities())).await;
        device
    }
}

/// The default invite: one use, seven days, a consumer.
fn create_user() -> NewInvite {
    NewInvite {
        kind: InviteKind::CreateUser,
        note: Some("Mum's iPad".into()),
        uses: None,
        expires: None,
        role: None,
    }
}

fn redeem(code: &str, username: &str) -> Request {
    Request::RedeemInvite(RedeemInvite {
        code: code.into(),
        username: username.into(),
        display_name: Some("Mum".into()),
        password: "correct horse battery".into(),
    })
}

fn logged_in(response: Response) -> spoolframe_protocol::SessionId {
    match response {
        Response::Ok(Reply::LoggedIn {
            session,
            remembered: false,
            password_change_required: false,
            ..
        }) => session,
        other => panic!("not signed in: {other:?}"),
    }
}

/// A code no invite has.
const WRONG: &str = "AAAA-BBBB-CCCC";

#[tokio::test]
async fn an_invite_makes_an_account_that_signs_in_and_plays() {
    let invites = Invites::start("invite-plays").await;
    let file = invites.server.write_media(1 << 20);
    let created = invites.create(create_user()).await;
    let device = invites.stranger().await;
    let session = logged_in(device.call(None, redeem(&created.code, "Mum")).await);

    let Response::Ok(Reply::WhoAmI(WhoAmIReply { user: me, .. })) =
        device.call(Some(&session), Request::WhoAmI).await
    else {
        panic!("no WhoAmI");
    };
    assert_eq!(
        (me.username.as_str(), me.display_name.as_str(), me.role),
        ("mum", "Mum", Role::Consumer)
    );
    let started = device
        .call(
            Some(&session),
            Request::StartPlayback {
                id: movie().id().clone(),
                selection: None,
                start_ms: None,
                bitmap: Default::default(),
                quality: Default::default(),
                display: None,
                capabilities: None,
                onward_share: None,
                source: None,
            },
        )
        .await;
    let Response::Ok(Reply::PlaybackStarted { handle, .. }) = started else {
        panic!("playback did not start: {started:?}");
    };
    let (_, bytes) = device.read(&session, &handle, 0, 4096).await;
    assert_eq!(bytes, file[..4096]);

    // Bound to the device that redeemed it (P1-12).
    let other = invites.stranger().await;
    assert_eq!(
        other.call(Some(&session), Request::WhoAmI).await,
        Response::Err(Error::Unauthenticated)
    );
    // The invite had one use.
    assert!(invites.root.invite_list().await.unwrap().is_empty());
    invites.server.stop().await;
}

#[tokio::test]
async fn the_account_has_the_invite_s_role() {
    let invites = Invites::start("invite-role").await;
    let created = invites
        .create(NewInvite {
            role: Some(Role::Admin),
            ..create_user()
        })
        .await;
    let device = invites.stranger().await;
    let session = logged_in(device.call(None, redeem(&created.code, "cabin")).await);
    let Response::Ok(Reply::WhoAmI(WhoAmIReply { user: me, .. })) =
        device.call(Some(&session), Request::WhoAmI).await
    else {
        panic!("no WhoAmI");
    };
    assert_eq!(me.role, Role::Admin);
    invites.server.stop().await;
}

#[tokio::test]
async fn the_link_carries_the_key_the_hints_and_the_code_and_the_list_never_the_code() {
    let invites = Invites::start("invite-link").await;
    let created = invites
        .create(NewInvite {
            uses: Some(4),
            ..create_user()
        })
        .await;
    let link = parse_link(&created.link).expect("an invite link");
    assert_eq!(parse_link(&created.share_link).as_ref(), Some(&link));
    assert_eq!(
        link.server,
        spoolframe_kernel::identity::endpoint_key(&invites.server.server.id())
    );
    assert_eq!(link.name.as_deref(), Some("Home Media"));
    let told = invites.server.server.told();
    let addrs = tokio::task::spawn_blocking(move || told.addrs())
        .await
        .unwrap();
    assert_eq!(link.addrs, addrs);
    assert!(link.relays.is_empty(), "{:?}", link.relays);
    assert_eq!(link.code, normalize_code(&created.code));
    assert_eq!(link.role, Some(Role::Consumer));
    let expires_at = u64::try_from(created.invite.expires_at).unwrap();
    assert_eq!(link.expires_at, Some(expires_at));
    let now = invites.server.clock.unix_secs();
    assert!(
        (created.invite.expires_at - now - 7 * 24 * 3600).abs() <= 5,
        "{created:?}"
    );
    assert_eq!(created.code.len(), 14, "grouped in fours: {created:?}");

    let listed = invites.root.invite_list().await.unwrap();
    assert_eq!(listed, std::slice::from_ref(&created.invite));
    assert_eq!(
        (
            listed[0].uses,
            listed[0].uses_left,
            listed[0].note.as_deref()
        ),
        (4, 4, Some("Mum's iPad"))
    );
    let json = serde_json::to_string(&listed).unwrap();
    let bare = normalize_code(&created.code).unwrap();
    assert!(
        !json.contains(&created.code) && !json.contains(&bare),
        "{json}"
    );
    invites.server.stop().await;
}

#[tokio::test]
async fn the_server_link_finds_the_server_and_has_no_code() {
    let invites = Invites::start("invite-server-link").await;
    let both = invites.root.invite_link().await.unwrap();
    let link = parse_link(&both.link).expect("an invite link");
    // PX-45: the https form, sent as text, is the same link.
    assert!(both.link.starts_with("spoolframe://invite?"), "{both:?}");
    assert!(
        both.share_link.starts_with("https://spoolframe.app/i#"),
        "{both:?}"
    );
    assert_eq!(parse_link(&both.share_link).as_ref(), Some(&link));
    assert_eq!(
        link.server,
        spoolframe_kernel::identity::endpoint_key(&invites.server.server.id())
    );
    assert_eq!(link.name.as_deref(), Some("Home Media"));
    assert_eq!((link.code, link.expires_at, link.role), (None, None, None));
    invites.server.stop().await;
}

/// A-13: each wrong code is counted before it is checked, and after the
/// limit even the right one is refused from that device. Another device
/// is not held to it.
#[tokio::test]
async fn wrong_codes_count_as_guesses_and_are_limited() {
    let invites = Invites::start("invite-guesses").await;
    let created = invites.create(create_user()).await;
    let guesser = invites.stranger().await;
    for wrong in [WRONG, "not a code", WRONG, "QQQQ-QQQQ-QQQ", WRONG] {
        assert_eq!(
            guesser.call(None, redeem(wrong, "mallory")).await,
            Response::Err(Error::InviteInvalid),
            "{wrong}"
        );
    }
    assert!(
        matches!(
            guesser.call(None, redeem(&created.code, "mallory")).await,
            Response::Err(Error::RateLimited { .. })
        ),
        "a sixth guess was checked"
    );
    let device = invites.stranger().await;
    logged_in(device.call(None, redeem(&created.code, "mum")).await);
    invites.server.stop().await;
}

/// Redemptions are sign-ins strangers make: they share the strangers'
/// one budget (PX-10), whatever device they come from.
#[tokio::test]
async fn strangers_redemptions_draw_on_the_shared_budget() {
    let invites = Invites::start_with(
        "invite-bucket",
        ServerOptions {
            stranger_attempts: Bucket {
                capacity: 2,
                refill_every: Duration::from_secs(3600),
            },
            ..ServerOptions::default()
        },
    )
    .await;
    let created = invites.create(create_user()).await;
    for _ in 0..2 {
        let stranger = invites.stranger().await;
        assert_eq!(
            stranger.call(None, redeem(WRONG, "mallory")).await,
            Response::Err(Error::InviteInvalid)
        );
    }
    let fresh = invites.stranger().await;
    assert!(
        matches!(
            fresh.call(None, redeem(&created.code, "mum")).await,
            Response::Err(Error::RateLimited { .. })
        ),
        "a third stranger's redemption was let through"
    );
    assert_eq!(invites.server.store.user_count().await.unwrap(), 1);
    invites.server.stop().await;
}

/// Finding 48: a refused redemption changed nothing, so it is not kept.
/// The same operation sent again runs again: kept, it would be refused as
/// a conflict, its arguments being others.
#[tokio::test]
async fn a_refused_redemption_is_not_kept_as_an_operation() {
    let invites = Invites::start("invite-not-kept").await;
    let created = invites.create(create_user()).await;
    let device = invites.stranger().await;
    let operation = device.operation();
    let send = |request: Request| {
        let device = device.clone();
        let operation = operation.clone();
        async move {
            device
                .wire(&RpcRequest {
                    envelope: RequestEnvelope {
                        session: None,
                        request,
                    },
                    operation: Some(operation),
                    expected_revision: None,
                    trace: None,
                })
                .await
                .reply
                .response
        }
    };
    for refused in [
        redeem(WRONG, "mum"),
        redeem(&created.code, "root"),
        redeem(&created.code, "not a name!"),
    ] {
        assert!(
            matches!(
                send(refused).await,
                Response::Err(
                    Error::InviteInvalid | Error::UsernameTaken | Error::InvalidInput { .. }
                )
            ),
            "not refused"
        );
    }
    logged_in(send(redeem(&created.code, "mum")).await);
    invites.server.stop().await;
}

/// The ticket's race, over the wire: two devices redeem the last use at
/// once, and exactly one gets an account.
#[tokio::test]
async fn two_devices_redeeming_the_last_use_at_once_make_one_user() {
    let invites = Invites::start("invite-race").await;
    let created = invites.create(create_user()).await;
    let (a, b) = (invites.stranger().await, invites.stranger().await);
    let (first, second) = tokio::join!(
        a.call(None, redeem(&created.code, "anna")),
        b.call(None, redeem(&created.code, "bob"))
    );
    let signed_in = [&first, &second]
        .iter()
        .filter(|r| matches!(r, Response::Ok(Reply::LoggedIn { .. })))
        .count();
    assert_eq!(signed_in, 1, "{first:?} {second:?}");
    assert!(
        [&first, &second].contains(&&Response::Err(Error::InviteExhausted)),
        "{first:?} {second:?}"
    );
    // Root and one of them.
    assert_eq!(invites.server.store.user_count().await.unwrap(), 2);
    invites.server.stop().await;
}

#[tokio::test]
async fn an_expired_invite_answers_invite_expired() {
    let invites = Invites::start("invite-expired").await;
    let created = invites
        .create(NewInvite {
            expires: Some(invite::MIN_EXPIRES_SECS),
            ..create_user()
        })
        .await;
    invites.server.clock.advance(Duration::from_secs(3601));
    let device = invites.stranger().await;
    assert_eq!(
        device.call(None, redeem(&created.code, "mum")).await,
        Response::Err(Error::InviteExpired)
    );
    assert_eq!(invites.server.store.user_count().await.unwrap(), 1);
    invites.server.stop().await;
}

#[tokio::test]
async fn a_revoked_invite_answers_invite_invalid_and_the_list_drops_it() {
    let invites = Invites::start("invite-revoked").await;
    let created = invites.create(create_user()).await;
    invites
        .root
        .invite_revoke(created.invite.id.clone())
        .await
        .unwrap();
    assert!(invites.root.invite_list().await.unwrap().is_empty());
    let device = invites.stranger().await;
    assert_eq!(
        device.call(None, redeem(&created.code, "mum")).await,
        Response::Err(Error::InviteInvalid)
    );
    let again = invites
        .root
        .invite_revoke(created.invite.id.clone())
        .await
        .unwrap_err();
    assert_eq!(code(again), error_code::NO_SUCH_INVITE);
    invites.server.stop().await;
}

#[tokio::test]
async fn a_used_up_invite_answers_invite_exhausted() {
    let invites = Invites::start("invite-used-up").await;
    let created = invites.create(create_user()).await;
    logged_in(
        invites
            .stranger()
            .await
            .call(None, redeem(&created.code, "anna"))
            .await,
    );
    assert_eq!(
        invites
            .stranger()
            .await
            .call(None, redeem(&created.code, "bob"))
            .await,
        Response::Err(Error::InviteExhausted)
    );
    invites.server.stop().await;
}

/// Picking a name someone has, or one that cannot be a username, uses
/// nothing up: the same invite then makes the account.
#[tokio::test]
async fn a_taken_or_invalid_username_keeps_the_invite() {
    let invites = Invites::start("invite-taken").await;
    let created = invites.create(create_user()).await;
    let device = invites.stranger().await;
    assert_eq!(
        device.call(None, redeem(&created.code, "Root")).await,
        Response::Err(Error::UsernameTaken)
    );
    assert!(matches!(
        device
            .call(None, redeem(&created.code, "not a name!"))
            .await,
        Response::Err(Error::InvalidInput { .. })
    ));
    let short = Request::RedeemInvite(RedeemInvite {
        code: created.code.clone(),
        username: "mum".into(),
        display_name: None,
        password: "short".into(),
    });
    assert!(matches!(
        device.call(None, short).await,
        Response::Err(Error::InvalidInput { .. })
    ));
    logged_in(device.call(None, redeem(&created.code, "mum")).await);
    invites.server.stop().await;
}

/// What makes an account, or stops a code, needs a recent sign-in; seeing
/// the list and the server's own link does not.
#[tokio::test]
async fn making_or_revoking_an_invite_needs_a_recent_sign_in() {
    let invites = Invites::start("invite-recent").await;
    let created = invites.create(create_user()).await;
    crate::recent_admin::age(invites.server.dir.as_ref(), "root").await;
    let refused = invites.root.invite_create(create_user()).await.unwrap_err();
    assert_eq!(code(refused), error_code::RECENT_SIGN_IN_REQUIRED);
    let refused = invites
        .root
        .invite_revoke(created.invite.id.clone())
        .await
        .unwrap_err();
    assert_eq!(code(refused), error_code::RECENT_SIGN_IN_REQUIRED);
    assert_eq!(invites.root.invite_list().await.unwrap(), [created.invite]);
    invites.root.invite_link().await.unwrap();
    invites.server.stop().await;
}

#[tokio::test]
async fn a_consumer_sees_no_invites() {
    let invites = Invites::start("invite-consumer").await;
    invites
        .server
        .add_user("alice", "battery staple", None)
        .await;
    let token = anonymous(invites.addr)
        .await
        .login(creds("alice", "battery staple"))
        .await
        .unwrap()
        .token;
    let alice = with_token(invites.addr, &token).await;
    for refused in [
        alice.invite_create(create_user()).await.map(|_| ()),
        alice.invite_list().await.map(|_| ()),
        alice.invite_link().await.map(|_| ()),
        alice.invite_revoke("x".into()).await,
    ] {
        assert_eq!(code(refused.unwrap_err()), error_code::FORBIDDEN);
    }
    invites.server.stop().await;
}

/// `federation` is parsed and refused while `experimental.federation` is
/// off, saying so (P8-01): nothing is made, so nothing can be
/// half-redeemed or made another kind of invite instead.
#[tokio::test]
async fn federation_invites_are_refused_and_nothing_is_made() {
    let invites = Invites::start("invite-kinds").await;
    let refused = invites
        .root
        .invite_create(NewInvite {
            kind: InviteKind::Federation,
            ..create_user()
        })
        .await
        .unwrap_err();
    let jsonrpsee::core::ClientError::Call(refused) = refused else {
        panic!("not a call error");
    };
    assert_eq!(refused.code(), error_code::INVALID_INPUT);
    assert!(
        refused.message().contains("experimental.federation"),
        "{}",
        refused.message()
    );
    assert!(invites.root.invite_list().await.unwrap().is_empty());
    invites.server.stop().await;
}

// P7-05: portable-account invites, redeemed by a portable identity's
// device credential into a grant, never an account.

mod portable {
    use ed25519_dalek::{Signer, SigningKey};
    use spoolframe_protocol::invite::InviteLinkKind;
    use spoolframe_protocol::portable::{
        DevicePublicKey, MAX_CREDENTIAL_VALIDITY, PortableUserId, UserDeviceCredential,
        device_proof_message,
    };
    use spoolframe_protocol::{PortableSignIn, RedeemPortableInvite};

    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn identity(seed: u8) -> PortableUserId {
        PortableUserId::from_bytes(key(seed).verifying_key().to_bytes()).unwrap()
    }

    fn guest_invite() -> NewInvite {
        NewInvite {
            kind: InviteKind::PortableAccount,
            note: Some("Sam".into()),
            uses: None,
            expires: None,
            role: None,
        }
    }

    /// Identity 7's sign-in from device 9 on `device`, over a nonce it
    /// begins now.
    async fn sign_in(invites: &Invites, device: &TestClient) -> PortableSignIn {
        let Response::Ok(Reply::PortableSignInBegun { nonce, .. }) =
            device.call(None, Request::BeginPortableSignIn).await
        else {
            panic!("not begun");
        };
        let now = invites.server.store.clock().unix_secs();
        PortableSignIn {
            credential: UserDeviceCredential::new(
                identity(7),
                DevicePublicKey::from_bytes(key(9).verifying_key().to_bytes()).unwrap(),
                1,
                now - 60,
                now - 60 + MAX_CREDENTIAL_VALIDITY,
                |m| key(7).sign(m),
            ),
            proof: key(9).sign(&device_proof_message(
                &spoolframe_protocol::EndpointKey::from_bytes(*device.conn.remote_id().as_bytes()),
                &nonce,
            )),
            states: vec![],
            display_name: Some("Sam".into()),
        }
    }

    async fn redeem_as_guest(invites: &Invites, device: &TestClient, code: &str) -> Response {
        let sign_in = sign_in(invites, device).await;
        device
            .call(
                None,
                Request::RedeemPortableInvite(RedeemPortableInvite {
                    code: code.into(),
                    sign_in,
                }),
            )
            .await
    }

    #[tokio::test]
    async fn a_guest_invite_grants_a_portable_identity_and_makes_no_account() {
        let invites = Invites::start("invite-portable").await;
        let created = invites.create(guest_invite()).await;
        let link = parse_link(&created.link).unwrap();
        assert_eq!(link.kind, InviteLinkKind::PortableAccount);
        assert_eq!(link.role, None);
        assert_eq!(created.invite.kind, InviteKind::PortableAccount);
        let users = invites.root.user_list().await.unwrap();

        let phone = invites.stranger().await;
        let session = logged_in(redeem_as_guest(&invites, &phone, &created.code).await);
        match phone.call(Some(&session), Request::WhoAmI).await {
            Response::Ok(Reply::WhoAmI(WhoAmIReply { user: me, .. })) => {
                assert_eq!(me.user_id, format!("portable:{}", identity(7)));
                assert_eq!(me.display_name, "Sam");
            }
            other => panic!("no WhoAmI: {other:?}"),
        }
        let grants = invites.root.grant_list().await.unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].id, identity(7).to_string());
        assert_eq!(
            grants[0].invite_id.as_deref(),
            Some(created.invite.id.as_str())
        );
        assert_eq!(invites.root.user_list().await.unwrap(), users);
        // Used up: the list drops it.
        assert!(invites.root.invite_list().await.unwrap().is_empty());
        invites.server.stop().await;
    }

    /// A second redeem by an identity granted already says so, and the
    /// invite keeps its use; the first says nothing of it.
    #[tokio::test]
    async fn a_second_redeem_says_already_granted_and_keeps_the_use() {
        let invites = Invites::start("invite-portable-again").await;
        let first = invites
            .create(NewInvite {
                uses: Some(2),
                ..guest_invite()
            })
            .await;
        let phone = invites.stranger().await;
        let already = |response: Response| match response {
            Response::Ok(Reply::LoggedIn {
                already_granted, ..
            }) => already_granted,
            other => panic!("not signed in: {other:?}"),
        };
        assert!(!already(
            redeem_as_guest(&invites, &phone, &first.code).await
        ));
        assert!(already(
            redeem_as_guest(&invites, &phone, &first.code).await
        ));
        let left: Vec<u32> = invites
            .root
            .invite_list()
            .await
            .unwrap()
            .iter()
            .map(|i| i.uses_left)
            .collect();
        assert_eq!(left, [1]);
        assert_eq!(invites.root.grant_list().await.unwrap().len(), 1);
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn a_code_redeems_only_as_its_kind_and_keeps_its_use() {
        let invites = Invites::start("invite-portable-kind").await;
        let guest = invites.create(guest_invite()).await;
        let account = invites.create(create_user()).await;
        let device = invites.stranger().await;
        assert_eq!(
            device.call(None, redeem(&guest.code, "sam")).await,
            Response::Err(Error::WrongInviteKind)
        );
        assert_eq!(
            redeem_as_guest(&invites, &device, &account.code).await,
            Response::Err(Error::WrongInviteKind)
        );
        let left: Vec<u32> = invites
            .root
            .invite_list()
            .await
            .unwrap()
            .iter()
            .map(|i| i.uses_left)
            .collect();
        assert_eq!(left, [1, 1]);
        assert!(invites.root.grant_list().await.unwrap().is_empty());
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn an_expired_or_revoked_guest_invite_is_refused_with_a_good_credential() {
        let invites = Invites::start("invite-portable-refused").await;
        let revoked = invites.create(guest_invite()).await;
        invites
            .root
            .invite_revoke(revoked.invite.id.clone())
            .await
            .unwrap();
        let expiring = invites
            .create(NewInvite {
                expires: Some(invite::MIN_EXPIRES_SECS),
                ..guest_invite()
            })
            .await;
        let device = invites.stranger().await;
        assert_eq!(
            redeem_as_guest(&invites, &device, &revoked.code).await,
            Response::Err(Error::InviteInvalid)
        );
        invites.server.clock.advance(Duration::from_secs(3601));
        assert_eq!(
            redeem_as_guest(&invites, &device, &expiring.code).await,
            Response::Err(Error::InviteExpired)
        );
        // The admin's API session idled out with the clock: the store.
        assert!(invites.server.store.grants().await.unwrap().is_empty());
        invites.server.stop().await;
    }

    /// Review, finding 2: a revoked guest cannot redeem the invite that
    /// brought them again; only a newer invite lets them back.
    #[tokio::test]
    async fn a_revoked_guest_needs_a_new_invite() {
        let invites = Invites::start("invite-portable-revoked-guest").await;
        let created = invites
            .create(NewInvite {
                uses: Some(3),
                ..guest_invite()
            })
            .await;
        let device = invites.stranger().await;
        logged_in(redeem_as_guest(&invites, &device, &created.code).await);
        invites
            .root
            .grant_revoke(identity(7).to_string())
            .await
            .unwrap();
        let device = invites.stranger().await;
        assert_eq!(
            redeem_as_guest(&invites, &device, &created.code).await,
            Response::Err(Error::InviteInvalid)
        );
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 2);
        assert!(invites.root.grant_list().await.unwrap().is_empty());
        invites.server.clock.advance(Duration::from_secs(2));
        let newer = invites.create(guest_invite()).await;
        logged_in(redeem_as_guest(&invites, &device, &newer.code).await);
        assert_eq!(invites.root.grant_list().await.unwrap().len(), 1);
        invites.server.stop().await;
    }

    /// Review: an identity tied to an account here signs in as it; no
    /// grant is made and the invite keeps its use.
    #[tokio::test]
    async fn a_tied_identity_redeeming_signs_in_as_its_account() {
        let invites = Invites::start("invite-portable-tied").await;
        invites
            .server
            .add_user("alice", "correct horse", None)
            .await;
        let alice = invites
            .server
            .store
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|u| u.username == "alice")
            .unwrap()
            .id;
        invites
            .server
            .store
            .tie(alice, identity(7), "root")
            .await
            .unwrap();
        let created = invites.create(guest_invite()).await;
        let device = invites.stranger().await;
        let session = logged_in(redeem_as_guest(&invites, &device, &created.code).await);
        match device.call(Some(&session), Request::WhoAmI).await {
            Response::Ok(Reply::WhoAmI(WhoAmIReply { user: me, .. })) => {
                assert_eq!(me.username, "alice")
            }
            other => panic!("no WhoAmI: {other:?}"),
        }
        assert!(invites.root.grant_list().await.unwrap().is_empty());
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 1);
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn a_guest_invite_with_a_role_other_than_consumer_is_refused() {
        let invites = Invites::start("invite-portable-role").await;
        let refused = invites
            .root
            .invite_create(NewInvite {
                role: Some(Role::Admin),
                ..guest_invite()
            })
            .await
            .unwrap_err();
        assert_eq!(code(refused), error_code::INVALID_INPUT);
        invites.server.stop().await;
    }
}

#[tokio::test]
async fn out_of_range_invites_are_refused() {
    let invites = Invites::start("invite-ranges").await;
    for wrong in [
        NewInvite {
            uses: Some(0),
            ..create_user()
        },
        NewInvite {
            uses: Some(invite::MAX_USES + 1),
            ..create_user()
        },
        NewInvite {
            expires: Some(invite::MIN_EXPIRES_SECS - 1),
            ..create_user()
        },
        NewInvite {
            expires: Some(invite::MAX_EXPIRES_SECS + 1),
            ..create_user()
        },
        NewInvite {
            note: Some("x".repeat(invite::MAX_NOTE_CHARS + 1)),
            ..create_user()
        },
        NewInvite {
            role: Some(Role::Unknown),
            ..create_user()
        },
    ] {
        let refused = invites.root.invite_create(wrong.clone()).await.unwrap_err();
        assert_eq!(code(refused), error_code::INVALID_INPUT, "{wrong:?}");
    }
    assert!(invites.root.invite_list().await.unwrap().is_empty());
    invites.server.stop().await;
}

/// The design's "Made by": the admin for one made in the web UI, "server
/// CLI" for one made by a caller with no page (the CLI).
#[tokio::test]
async fn made_by_is_the_admin_from_a_page_and_server_cli_otherwise() {
    let invites = Invites::start("invite-made-by").await;
    let from_cli = invites.create(create_user()).await;
    assert_eq!(from_cli.invite.created_by, invite::MADE_BY_CLI);
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", invites.root_token).parse().unwrap(),
    );
    headers.insert("origin", PUBLIC_URL.parse().unwrap());
    let page = WsClientBuilder::default()
        .set_headers(headers)
        .build(format!("ws://{}", invites.addr))
        .await
        .unwrap();
    let from_page = page.invite_create(create_user()).await.unwrap();
    assert_eq!(from_page.invite.created_by, "root");
    invites.server.stop().await;
}

/// A refused redemption is logged as a refused sign-in, and neither the
/// code nor the password is in the log.
#[tokio::test]
async fn a_refused_redemption_is_logged_without_its_secrets() {
    if !alone("invites::a_refused_redemption_is_logged_without_its_secrets") {
        return;
    }
    let invites = Invites::start("invite-logged").await;
    let device = invites.stranger().await;
    let (capture, _guard) = LogCapture::start();
    assert_eq!(
        device.call(None, redeem(WRONG, "mallory")).await,
        Response::Err(Error::InviteInvalid)
    );
    let lines = capture.refused();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    for (name, value) in [
        ("kind", "sign_in_failed"),
        ("channel", "quic"),
        ("request", "redeem_invite"),
        ("reason", "wrong or revoked invite code"),
    ] {
        assert_eq!(lines[0].field(name), Some(value), "{name} in {lines:#?}");
    }
    let text = capture.text();
    assert!(!text.contains("AAAA"), "the code was logged: {text}");
    assert!(
        !text.contains("correct horse battery"),
        "the password was logged: {text}"
    );
    invites.server.stop().await;
}

/// P6-07, glm E-8: a working code with a taken username or a password
/// too short is a refusal too, and leaves a line; the code and the
/// password do not reach it.
#[tokio::test]
async fn a_redemption_refused_for_its_username_or_password_is_logged() {
    if !alone("invites::a_redemption_refused_for_its_username_or_password_is_logged") {
        return;
    }
    let invites = Invites::start("invite-logged-taken").await;
    let created = invites.create(create_user()).await;
    let device = invites.stranger().await;
    let (capture, _guard) = LogCapture::start();
    assert_eq!(
        device.call(None, redeem(&created.code, "Root")).await,
        Response::Err(Error::UsernameTaken)
    );
    let short = Request::RedeemInvite(RedeemInvite {
        code: created.code.clone(),
        username: "mum".into(),
        display_name: None,
        password: "short".into(),
    });
    assert!(matches!(
        device.call(None, short).await,
        Response::Err(Error::InvalidInput { .. })
    ));
    let lines = capture.refused();
    let reasons: Vec<_> = lines.iter().map(|l| l.field("reason")).collect();
    assert_eq!(
        reasons,
        [
            Some("username taken"),
            Some("username or password not acceptable")
        ],
        "{lines:#?}"
    );
    for line in &lines {
        assert_eq!(line.field("kind"), Some("sign_in_failed"), "{line:#?}");
        assert_eq!(line.field("request"), Some("redeem_invite"), "{line:#?}");
    }
    let text = capture.text();
    assert!(!text.contains(&created.code), "the code was logged: {text}");
    assert!(!text.contains("short"), "the password was logged: {text}");
    invites.server.stop().await;
}

// The SDK (P6-01): a device that has nothing but the link. Its server
// tells loopback besides its LAN addresses, so the link reaches it on a
// machine with no network.

// Looking an invite up before joining: what a code is, from a device with
// no session, and nothing used up.

mod lookup {
    use spoolframe_protocol::invite_admin::InviteKind as WireKind;
    use spoolframe_protocol::{InviteLookupOutcome as Outcome, LookupInvite};

    use super::*;

    /// A device the server has never seen, its `Hello` naming no feature:
    /// the lookup is base protocol.
    async fn looker(invites: &Invites) -> TestClient {
        let device = invites.server.client().await;
        device.hello_info().await;
        device
    }

    fn look_up(code: &str) -> Request {
        Request::LookupInvite(LookupInvite { code: code.into() })
    }

    async fn outcome(device: &TestClient, code: &str) -> Outcome {
        match device.call(None, look_up(code)).await {
            Response::Ok(Reply::InviteLookup { outcome }) => outcome,
            other => panic!("not looked up: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_live_invite_is_valid_with_its_kind_role_expiry_and_inviter() {
        let invites = Invites::start("invite-lookup-valid").await;
        let store = &invites.server.store;
        let root = store.user_by_name("root").await.unwrap().unwrap();
        store
            .set_display_name(root.id, Some("Andrey"))
            .await
            .unwrap();
        let created = invites
            .create_from_page(NewInvite {
                role: Some(Role::Admin),
                ..create_user()
            })
            .await;
        let device = looker(&invites).await;
        // Typed in lowercase, without its dashes, as people do.
        let typed = normalize_code(&created.code).unwrap().to_lowercase();
        assert_eq!(
            outcome(&device, &typed).await,
            Outcome::Valid {
                kind: WireKind::CreateUser,
                role: Role::Admin,
                expires_at: created.invite.expires_at,
                inviter: Some("Andrey".into()),
                fingerprint: None,
            }
        );
        invites.server.stop().await;
    }

    /// Only a display name is told, never a username: root has none here,
    /// and the CLI is no one.
    #[tokio::test]
    async fn a_guest_invite_is_valid_as_a_portable_account_s_and_names_no_username() {
        let invites = Invites::start("invite-lookup-guest").await;
        let guest = NewInvite {
            kind: InviteKind::PortableAccount,
            ..create_user()
        };
        let from_page = invites.create_from_page(guest.clone()).await;
        let from_cli = invites.create(guest).await;
        let device = looker(&invites).await;
        for created in [from_page, from_cli] {
            assert!(matches!(
                outcome(&device, &created.code).await,
                Outcome::Valid {
                    kind: WireKind::PortableAccount,
                    role: Role::Consumer,
                    inviter: None,
                    ..
                }
            ));
        }
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn an_expired_invite_says_when_it_expired() {
        let invites = Invites::start("invite-lookup-expired").await;
        let created = invites
            .create(NewInvite {
                expires: Some(invite::MIN_EXPIRES_SECS),
                ..create_user()
            })
            .await;
        invites.server.clock.advance(Duration::from_secs(3601));
        let device = looker(&invites).await;
        assert_eq!(
            outcome(&device, &created.code).await,
            Outcome::Expired {
                at: created.invite.expires_at
            }
        );
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn a_used_up_invite_is_used() {
        let invites = Invites::start("invite-lookup-used").await;
        let created = invites.create(create_user()).await;
        logged_in(
            invites
                .stranger()
                .await
                .call(None, redeem(&created.code, "anna"))
                .await,
        );
        let device = looker(&invites).await;
        assert_eq!(outcome(&device, &created.code).await, Outcome::Used);
        invites.server.stop().await;
    }

    /// Unlike a redemption, which says `InviteInvalid` for both, a lookup
    /// tells a revoked invite from no invite.
    #[tokio::test]
    async fn a_revoked_invite_is_revoked() {
        let invites = Invites::start("invite-lookup-revoked").await;
        let created = invites.create(create_user()).await;
        invites
            .root
            .invite_revoke(created.invite.id.clone())
            .await
            .unwrap();
        let device = looker(&invites).await;
        assert_eq!(outcome(&device, &created.code).await, Outcome::Revoked);
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn a_code_no_invite_has_is_no_match() {
        let invites = Invites::start("invite-lookup-no-match").await;
        invites.create(create_user()).await;
        let device = looker(&invites).await;
        for wrong in [WRONG, "not a code"] {
            assert_eq!(outcome(&device, wrong).await, Outcome::NoMatch, "{wrong}");
        }
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn looking_up_leaves_the_invite_s_uses_as_they_were() {
        let invites = Invites::start("invite-lookup-uses").await;
        let created = invites
            .create(NewInvite {
                uses: Some(2),
                ..create_user()
            })
            .await;
        let device = looker(&invites).await;
        for _ in 0..3 {
            assert!(matches!(
                outcome(&device, &created.code).await,
                Outcome::Valid { .. }
            ));
        }
        let listed = invites.root.invite_list().await.unwrap();
        assert_eq!((listed[0].uses, listed[0].uses_left), (2, 2));
        invites.server.stop().await;
    }

    /// A-13, as for redeeming: each code no invite has is a wrong guess,
    /// and after the limit even a right one is refused from that device,
    /// lookups and redemptions counted together. Another device is not
    /// held to it.
    #[tokio::test]
    async fn codes_that_match_nothing_count_as_guesses_and_are_limited() {
        let invites = Invites::start("invite-lookup-guesses").await;
        let created = invites.create(create_user()).await;
        let guesser = looker(&invites).await;
        for _ in 0..5 {
            assert_eq!(outcome(&guesser, WRONG).await, Outcome::NoMatch);
        }
        assert!(
            matches!(
                guesser.call(None, look_up(&created.code)).await,
                Response::Err(Error::RateLimited { .. })
            ),
            "a sixth lookup was checked"
        );
        assert!(
            matches!(
                guesser.call(None, redeem(&created.code, "mallory")).await,
                Response::Err(Error::RateLimited { .. })
            ),
            "a redemption after five wrong lookups was checked"
        );
        let device = looker(&invites).await;
        assert!(matches!(
            outcome(&device, &created.code).await,
            Outcome::Valid { .. }
        ));
        invites.server.stop().await;
    }

    /// Lookups are guesses strangers make: they share the strangers' one
    /// budget (PX-10) with sign-ins and redemptions, whatever device they
    /// come from.
    #[tokio::test]
    async fn strangers_lookups_draw_on_the_shared_budget() {
        let invites = Invites::start_with(
            "invite-lookup-bucket",
            ServerOptions {
                stranger_attempts: Bucket {
                    capacity: 2,
                    refill_every: Duration::from_secs(3600),
                },
                ..ServerOptions::default()
            },
        )
        .await;
        let created = invites.create(create_user()).await;
        for _ in 0..2 {
            let stranger = looker(&invites).await;
            assert!(matches!(
                outcome(&stranger, &created.code).await,
                Outcome::Valid { .. }
            ));
        }
        let fresh = looker(&invites).await;
        assert!(
            matches!(
                fresh.call(None, look_up(&created.code)).await,
                Response::Err(Error::RateLimited { .. })
            ),
            "a third stranger's lookup was let through"
        );
        invites.server.stop().await;
    }

    /// A revoked or expired code was still a right one: telling so helps
    /// no one guess, so it is not counted.
    #[tokio::test]
    async fn revoked_and_expired_codes_are_not_counted() {
        let invites = Invites::start("invite-lookup-not-counted").await;
        let revoked = invites.create(create_user()).await;
        invites
            .root
            .invite_revoke(revoked.invite.id.clone())
            .await
            .unwrap();
        let expiring = invites
            .create(NewInvite {
                expires: Some(invite::MIN_EXPIRES_SECS),
                ..create_user()
            })
            .await;
        // Made before the clock moves, while root's sign-in is recent.
        let live = invites.create(create_user()).await;
        invites.server.clock.advance(Duration::from_secs(3601));
        let device = looker(&invites).await;
        for _ in 0..3 {
            assert_eq!(outcome(&device, &revoked.code).await, Outcome::Revoked);
            assert!(matches!(
                outcome(&device, &expiring.code).await,
                Outcome::Expired { .. }
            ));
        }
        assert!(matches!(
            outcome(&device, &live.code).await,
            Outcome::Valid { .. }
        ));
        invites.server.stop().await;
    }
}

mod sdk {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use spoolframe_admin_api::{AdminApiClient, NewInvite, Role};
    use spoolframe_client_ffi::{SpoolClient, SpoolError};
    use spoolframe_client_sdk::{
        Client, Device, InviteKind, InviteOutcome, MemoryStorage, SdkError, Selection,
    };
    use spoolframe_server::announce::{Added, Announce};

    use super::{Invites, create_user};
    use crate::support::{self, ServerOptions, mkv_capabilities, movie};

    fn device() -> Device {
        Device {
            name: "Mum's iPad".into(),
            client_name: "sdk-test".into(),
            client_version: "0".into(),
            platform: spoolframe_client_sdk::types::Platform::Ios,
            capabilities: mkv_capabilities(),
        }
    }

    /// A device that has never seen a server: no LAN discovery, no
    /// address given.
    async fn new_device() -> Client {
        support::sdk_client(Arc::new(MemoryStorage::default()), device())
            .await
            .unwrap()
    }

    fn reached_on_loopback() -> ServerOptions {
        ServerOptions {
            announce: Announce {
                add: vec![Added::Ip([127, 0, 0, 1].into())],
                ..Announce::default()
            },
            ..ServerOptions::default()
        }
    }

    async fn invites(test: &str) -> Invites {
        Invites::start_with(test, reached_on_loopback()).await
    }

    const PASSWORD: &str = "correct horse battery";

    /// The ticket's first check: a client with no prior knowledge redeems
    /// over the network, makes its user, and plays.
    #[tokio::test]
    async fn a_device_with_nothing_but_the_link_joins_and_plays() {
        let invites = invites("sdk-invite-plays").await;
        let file = invites.server.write_media(1 << 20);
        let created = invites.create(create_user()).await;
        let id = crate::support::key(invites.server.server.id());
        let client = new_device().await;
        // As a message carries it: the https form (PX-45).
        let link = &created.share_link;

        let info = client.read_invite(link).await.unwrap();
        assert_eq!(info.endpoint_id, id);
        assert_eq!(info.fingerprint, id.fingerprint());
        assert_eq!(info.name.as_deref(), Some("Home Media"));
        assert!(info.has_code && !info.saved, "{info:?}");
        assert_eq!(info.role, Some(Role::Consumer));
        let expires = UNIX_EPOCH + Duration::from_secs(created.invite.expires_at as u64);
        assert_eq!(info.expires_at, Some(expires));

        // "Is this the server you were invited to?": who answers, before
        // anything is saved.
        let entry = client.connect_invite(link).await.unwrap();
        assert_eq!(entry.name, "Home Media");
        assert_eq!(
            entry.server_id.as_ref().map(|id| id.as_str()),
            Some(invites.server.server_id.to_string().as_str())
        );
        assert!(!entry.pinned, "{entry:?}");

        let session = client
            .redeem_invite(link, "mum", Some("Mum"), PASSWORD)
            .await
            .unwrap();
        assert_eq!(session.user().username, "mum");
        assert_eq!(session.user().display_name, "Mum");

        // Pinned from the link, no trust on first use: the key and the
        // server id it answered with.
        let saved = client.servers().await.unwrap();
        let entry = saved.iter().find(|s| s.endpoint_id == id).unwrap();
        assert!(entry.pinned && entry.verified, "{entry:?}");
        assert_eq!(
            entry.server_id.as_ref().map(|id| id.as_str()),
            Some(invites.server.server_id.to_string().as_str())
        );

        let playback = session
            .start_playback(movie().id(), Some(Selection::default()))
            .await
            .unwrap();
        let bytes = session.read(&playback.handle, 0, 4096).await.unwrap();
        assert_eq!(bytes, file[..4096]);

        // The user is kept: the app opened again finds the profile.
        assert_eq!(client.profiles(&id).await.unwrap().len(), 1);
        client.close().await;
        invites.server.stop().await;
    }

    /// A `spoolframe://` link as one was written before PX-45, by hand
    /// here, as a QR code printed then holds it, still redeems.
    #[tokio::test]
    async fn a_spoolframe_link_from_before_share_links_still_redeems() {
        let invites = invites("sdk-invite-old-link").await;
        let created = invites.create(create_user()).await;
        let told = invites.server.server.told();
        let addrs = tokio::task::spawn_blocking(move || told.addrs())
            .await
            .unwrap();
        let mut link = format!(
            "spoolframe://invite?server={}&name=Home%20Media",
            invites.server.server.id()
        );
        for addr in addrs {
            link.push_str(&format!("&addr={addr}"));
        }
        link.push_str(&format!(
            "&exp={}&role=consumer&cap={}",
            created.invite.expires_at, created.code
        ));
        let client = new_device().await;
        let session = client
            .redeem_invite(&link, "mum", None, PASSWORD)
            .await
            .unwrap();
        assert_eq!(session.user().username, "mum");
        client.close().await;
        invites.server.stop().await;
    }

    /// A phone joins with a guest invite as its portable identity, in
    /// the order the phone app calls: read the link, ask the server about
    /// it, then redeem. The redeem returns the identity's session, within
    /// a bound, so a wait that never ends fails here.
    #[tokio::test]
    async fn a_portable_invite_redeemed_returns_its_session() {
        let home = invites("sdk-redeem-portable-returns").await;
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let created = home
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        phone.read_invite(&created.link).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), phone.look_up_invite(&created.link))
            .await
            .expect("looking the invite up hung")
            .unwrap();
        let redeemed = tokio::time::timeout(
            Duration::from_secs(30),
            phone.redeem_invite_portable(&created.link, identity, Some("Sam")),
        )
        .await
        .expect("redeeming a portable invite hung")
        .unwrap();
        assert!(!redeemed.already_granted);
        let id = crate::support::key(home.server.server.id());
        assert_eq!(redeemed.session.server(), id);
        // Kept: the server saved and the identity's profile on it.
        assert!(phone.server(&id).await.unwrap().is_some_and(|s| s.pinned));
        assert_eq!(phone.profiles(&id).await.unwrap().len(), 1);
        phone.close().await;
        home.server.stop().await;
    }

    /// Which server a TV starts on goes by `last_used_at`, which only a
    /// person opening a profile moves: a guest pairing's sign-ins to three
    /// servers leave it unset on all three, opening a profile sets it on
    /// that server alone, and a reconnect after leaves it as it was.
    #[tokio::test]
    async fn only_opening_a_profile_marks_a_server_used() {
        let homes = [
            invites("sdk-last-used-a").await,
            invites("sdk-last-used-b").await,
            invites("sdk-last-used-c").await,
        ];
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let mut servers = Vec::new();
        for home in &homes {
            let created = home
                .create(NewInvite {
                    kind: spoolframe_admin_api::InviteKind::PortableAccount,
                    note: Some("Sam".into()),
                    uses: None,
                    expires: None,
                    role: None,
                })
                .await;
            phone
                .redeem_invite_portable(&created.link, identity, Some("Sam"))
                .await
                .unwrap();
            servers.push(home.server.server.id().to_string());
        }

        let tv = support::sdk_client(Arc::new(MemoryStorage::default()), device())
            .await
            .unwrap();
        tv.portable().set_allow_guests(true).await.unwrap();
        let pairing = tv.start_pairing("Living room TV").await.unwrap();
        let offer = phone.scan_pairing(pairing.link(), identity).await.unwrap();
        let (authorized, paired) = tokio::join!(offer.authorize(None), async {
            pairing.wait().await.unwrap().confirm().await
        });
        authorized.unwrap();
        assert_eq!(paired.unwrap().servers.len(), 3);
        let signed = tv
            .sign_in_paired(identity, &crate::support::keys(&servers))
            .await;
        assert_eq!(signed.sessions.len(), 3, "{:?}", signed.failed);

        let used = |tv: Client| async move {
            let mut used = Vec::new();
            for entry in tv.servers().await.unwrap() {
                used.push((
                    entry.endpoint_id,
                    entry.last_used_at,
                    entry.last_connected_at,
                ));
            }
            used.sort();
            used
        };
        // Signed in to all three, connected to all three: used by no one.
        let before = used(tv.clone()).await;
        assert_eq!(before.len(), 3);
        for (id, last_used, last_connected) in &before {
            assert_eq!(*last_used, None, "{id}");
            assert!(last_connected.is_some(), "{id}");
        }

        let session = &signed.sessions[1];
        let opened = tv
            .open_profile(
                &spoolframe_client_sdk::parse_server_key(&servers[1]).unwrap(),
                &session.user().username,
            )
            .await
            .unwrap();
        let after = used(tv.clone()).await;
        for (id, last_used, _) in &after {
            if *id == spoolframe_client_sdk::parse_server_key(&servers[1]).unwrap() {
                assert!(last_used.is_some(), "{id}");
            } else {
                assert_eq!(*last_used, None, "{id}");
            }
        }
        let opened_at = after
            .iter()
            .find(|(id, ..)| *id == spoolframe_client_sdk::parse_server_key(&servers[1]).unwrap())
            .and_then(|(_, at, _)| *at);

        // A reconnect: the open connection closed, the next call dials.
        tv.set_server_relays(
            &spoolframe_client_sdk::parse_server_key(&servers[1]).unwrap(),
            Some(false),
        )
        .await
        .unwrap();
        opened.libraries().await.unwrap();
        let reconnected = used(tv.clone()).await;
        let now_at = reconnected
            .iter()
            .find(|(id, ..)| *id == spoolframe_client_sdk::parse_server_key(&servers[1]).unwrap())
            .and_then(|(_, at, _)| *at);
        assert_eq!(now_at, opened_at);

        tv.close().await;
        phone.close().await;
        for home in homes {
            home.server.stop().await;
        }
    }

    /// Forgetting a guest on the TV signs it out everywhere it was signed
    /// in as that guest: off "Who's watching" on each server, nothing
    /// opens as it, also once the app starts again on the same storage.
    /// The servers stay saved.
    #[tokio::test]
    async fn a_forgotten_guest_is_signed_out_of_every_server() {
        let homes = [
            invites("sdk-forget-guest-a").await,
            invites("sdk-forget-guest-b").await,
        ];
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let mut servers = Vec::new();
        for home in &homes {
            let created = home
                .create(NewInvite {
                    kind: spoolframe_admin_api::InviteKind::PortableAccount,
                    note: Some("Sam".into()),
                    uses: None,
                    expires: None,
                    role: None,
                })
                .await;
            phone
                .redeem_invite_portable(&created.link, identity, Some("Sam"))
                .await
                .unwrap();
            servers.push(home.server.server.id().to_string());
        }

        let storage = Arc::new(MemoryStorage::default());
        let tv = support::sdk_client(storage.clone(), device())
            .await
            .unwrap();
        tv.portable().set_allow_guests(true).await.unwrap();
        let pairing = tv.start_pairing("Living room TV").await.unwrap();
        let offer = phone.scan_pairing(pairing.link(), identity).await.unwrap();
        let (authorized, paired) = tokio::join!(offer.authorize(None), async {
            pairing.wait().await.unwrap().confirm().await
        });
        authorized.unwrap();
        assert_eq!(paired.unwrap().servers.len(), 2);
        let signed = tv
            .sign_in_paired(identity, &crate::support::keys(&servers))
            .await;
        assert_eq!(signed.sessions.len(), 2, "{:?}", signed.failed);
        tv.remember_last(
            &spoolframe_client_sdk::parse_server_key(&servers[0]).unwrap(),
            &signed.sessions[0].user().username,
        )
        .await
        .unwrap();
        for server in &servers {
            assert_eq!(
                tv.whos_watching(&spoolframe_client_sdk::parse_server_key(server).unwrap())
                    .await
                    .unwrap()
                    .profiles
                    .len(),
                1
            );
        }

        tv.forget_guest(identity).await.unwrap();
        let gone = |tv: Client| {
            let servers = servers.clone();
            async move {
                for server in &servers {
                    assert!(
                        tv.whos_watching(&spoolframe_client_sdk::parse_server_key(server).unwrap())
                            .await
                            .unwrap()
                            .profiles
                            .is_empty()
                    );
                    assert!(
                        tv.saved_profiles(
                            &spoolframe_client_sdk::parse_server_key(server).unwrap()
                        )
                        .await
                        .unwrap()
                        .is_empty()
                    );
                    assert!(
                        tv.profiles(&spoolframe_client_sdk::parse_server_key(server).unwrap())
                            .await
                            .unwrap()
                            .is_empty()
                    );
                }
                assert_eq!(tv.last_profile().await.unwrap(), None);
                // The servers stay.
                assert_eq!(tv.servers().await.unwrap().len(), 2);
                tv.close().await;
            }
        };
        gone(tv).await;
        // Ended on the servers, not only here.
        for (home, session) in homes.iter().zip(&signed.sessions) {
            assert_eq!(
                home.root.grant_list().await.unwrap()[0].live_sessions,
                1,
                "only the phone's: {session:?}"
            );
        }
        // And after a restart, on the same storage.
        gone(support::sdk_client(storage, device()).await.unwrap()).await;
        phone.close().await;
        for home in homes {
            home.server.stop().await;
        }
    }

    /// P7: the user's goal, end to end. A new portable identity on the
    /// phone joins the server with a guest invite; the living-room TV,
    /// guests allowed, pairs with the phone by QR, saves the server the
    /// phone hands it, signs in as the identity and plays. The server
    /// gains a grant, and no user.
    /// The SDK says when a redeem found the identity granted already,
    /// and that redeem keeps the invite's use.
    #[tokio::test]
    async fn the_sdk_says_an_identity_was_granted_already() {
        let invites = invites("sdk-portable-again").await;
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: Some(2),
                expires: None,
                role: None,
            })
            .await;
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let first = phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap();
        assert!(!first.already_granted);
        let again = phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap();
        assert!(again.already_granted);
        assert_eq!(again.session.user().user_id, format!("portable:{identity}"));
        let left: Vec<u32> = invites
            .root
            .invite_list()
            .await
            .unwrap()
            .iter()
            .map(|i| i.uses_left)
            .collect();
        assert_eq!(left, [1]);
        phone.close().await;
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn a_new_identity_joins_on_the_phone_and_watches_on_the_tv() {
        let invites = invites("sdk-portable-tv").await;
        let file = invites.server.write_media(1 << 20);
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        let users = invites.root.user_list().await.unwrap();
        let server = crate::support::key(invites.server.server.id());

        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let info = phone.read_invite(&created.link).await.unwrap();
        assert_eq!(
            info.kind,
            spoolframe_client_sdk::InviteLinkKind::PortableAccount
        );
        let on_phone = phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap()
            .session;
        assert_eq!(on_phone.user().user_id, format!("portable:{identity}"));
        assert_eq!(on_phone.user().display_name, "Sam");

        let tv = new_device().await;
        tv.portable().set_allow_guests(true).await.unwrap();
        let pairing = tv.start_pairing("Living room TV").await.unwrap();
        let offer = phone.scan_pairing(pairing.link(), identity).await.unwrap();
        let (authorized, paired) = tokio::join!(offer.authorize(None), async {
            pairing.wait().await.unwrap().confirm().await
        });
        authorized.unwrap();
        let paired = paired.unwrap();
        assert_eq!(paired.identity, identity);
        let handed: Vec<_> = paired.servers.iter().map(|s| &s.endpoint_id).collect();
        assert_eq!(handed, [&server.to_string()]);

        // Pinned on the TV, not verified: the guest's phone vouched.
        let pinned = tv.servers().await.unwrap();
        let entry = pinned.iter().find(|s| s.endpoint_id == server).unwrap();
        assert!(entry.pinned && !entry.verified, "{entry:?}");
        // Each server's result as it comes: the one the phone handed, and
        // one the TV never heard of.
        let unknown = crate::support::key(iroh::SecretKey::from_bytes(&[0x42; 32]).public());
        let mut signing = tv.sign_in_paired_progress(identity, vec![server, unknown]);
        assert_eq!(signing.total(), Some(2));
        let mut on_tv = None;
        let mut failed = Vec::new();
        while let Some(done) = signing.next().await {
            match done.result {
                Ok(session) => on_tv = Some((done.server, session)),
                Err(e) => failed.push((done.server, e)),
            }
        }
        let (signed_to, on_tv) = on_tv.expect("signed in to the handed server");
        assert_eq!(signed_to, Some(server));
        assert!(
            matches!(
                failed.as_slice(),
                [(s, spoolframe_client_sdk::SdkError::NotPinned(_))] if *s == Some(unknown)
            ),
            "{failed:?}"
        );
        assert_eq!(on_tv.user().user_id, format!("portable:{identity}"));
        let playback = on_tv
            .start_playback(movie().id(), Some(Selection::default()))
            .await
            .unwrap();
        let bytes = on_tv.read(&playback.handle, 0, 4096).await.unwrap();
        assert_eq!(bytes, file[..4096]);

        // Signed out on the TV, it signs in again with no password.
        let profiles = tv.saved_profiles(&server).await.unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(
            profiles[0].method,
            Some(spoolframe_client_sdk::SignInMethod::Portable)
        );
        assert_eq!(profiles[0].portable, Some(identity));

        let grants = invites.root.grant_list().await.unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].id, identity.to_string());
        assert_eq!(grants[0].live_sessions, 2);
        assert_eq!(invites.root.user_list().await.unwrap(), users);
        phone.close().await;
        tv.close().await;
        invites.server.stop().await;
    }

    /// P7-08, end to end: an identity rooted in two security keys (one in
    /// hand, one in a drawer) is made on a Linux desktop, which pairs
    /// itself and joins with a guest invite. The TV, with no camera on
    /// the desktop to scan it, pairs by a code through the server; the
    /// desktop answers with the backup key. A fresh install with only the
    /// backup key fetches the identity from the server and acts for it.
    #[tokio::test]
    async fn a_key_identity_joins_pairs_a_tv_by_code_and_recovers_with_its_backup() {
        use spoolframe_client_sdk::{RootSigner, SecurityKey, SoftSecurityKey};

        let invites = invites("sdk-p7-08").await;
        let file = invites.server.write_media(1 << 20);
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        let server = crate::support::key(invites.server.server.id());
        let (in_hand, drawer) = (SoftSecurityKey::new(), SoftSecurityKey::new());

        let desktop = new_device().await;
        let identity = desktop
            .portable()
            .create_with_keys(&[&in_hand, &drawer], "Sam")
            .await
            .unwrap();
        desktop
            .portable()
            .pair_self(identity, RootSigner::Key(&in_hand))
            .await
            .unwrap();
        let on_desktop = desktop
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap()
            .session;
        assert_eq!(on_desktop.user().user_id, format!("portable:{identity}"));

        // The TV knows the server (a link with no code), and offers.
        let tv = new_device().await;
        tv.portable().set_allow_guests(true).await.unwrap();
        let find = invites.root.invite_link().await.unwrap().link;
        tv.save_invite_server(&find).await.unwrap();
        let offered = tv
            .offer_relay_pairing(&server, "Living room TV")
            .await
            .unwrap();
        assert!(tv.collect_relay_pairing(&offered).await.unwrap().is_none());

        // The desktop types the code (lower case, as people do), checks
        // the fingerprint, and answers with the backup key.
        let request = desktop
            .fetch_relay_pairing(&server, &offered.code().to_lowercase())
            .await
            .unwrap();
        assert_eq!(request.name(), "Living room TV");
        assert_eq!(request.fingerprint(), offered.fingerprint());
        desktop
            .answer_relay_pairing(&request, identity, RootSigner::Key(&drawer), Some("TV"))
            .await
            .unwrap();

        let answer = tv.collect_relay_pairing(&offered).await.unwrap().unwrap();
        assert_eq!(answer.identity_fingerprint(), identity.fingerprint());
        let paired = tv.accept_relay_pairing(answer).await.unwrap();
        assert_eq!(paired.identity, identity);
        let handed: Vec<_> = paired.servers.iter().map(|s| &s.endpoint_id).collect();
        assert_eq!(handed, [&server.to_string()]);
        let on_tv = tv.sign_in_portable(&server, identity).await.unwrap();
        assert_eq!(on_tv.user().user_id, format!("portable:{identity}"));
        let playback = on_tv
            .start_playback(movie().id(), Some(Selection::default()))
            .await
            .unwrap();
        let bytes = on_tv.read(&playback.handle, 0, 4096).await.unwrap();
        assert_eq!(bytes, file[..4096]);

        // A fresh install with only the drawer key: the server knows the
        // identity, so it hands over its record.
        let fresh = new_device().await;
        fresh.save_invite_server(&find).await.unwrap();
        let record = fresh
            .fetch_identity_record(&server, identity)
            .await
            .unwrap();
        assert!(record.genesis.is_some(), "{record:?}");
        fresh.portable().import_record(record, "Sam").await.unwrap();
        fresh
            .portable()
            .pair_self(identity, RootSigner::Key(&drawer))
            .await
            .unwrap();
        let on_fresh = fresh.sign_in_portable(&server, identity).await.unwrap();
        assert_eq!(on_fresh.user().user_id, format!("portable:{identity}"));

        // A stranger's identity is not one the server hands over.
        let (stranger, _) = new_device().await.portable().create("Eve").await.unwrap();
        assert!(matches!(
            fresh.fetch_identity_record(&server, stranger).await,
            Err(SdkError::NotFound(_))
        ));

        // Another fresh install knows neither the id nor a record: only the
        // drawer key, whose credential carries the identity's handle.
        let bare = new_device().await;
        bare.save_invite_server(&find).await.unwrap();
        let recovered = bare
            .recover_with_key(&server, &drawer, "Sam")
            .await
            .unwrap();
        assert_eq!(recovered, identity);
        bare.portable()
            .pair_self(identity, RootSigner::Key(&drawer))
            .await
            .unwrap();
        let on_bare = bare.sign_in_portable(&server, identity).await.unwrap();
        assert_eq!(on_bare.user().user_id, format!("portable:{identity}"));
        // A key the server knows no identity of finds nothing.
        let unknown = SoftSecurityKey::new();
        unknown
            .register(spoolframe_client_sdk::PORTABLE_RP, [7; 32], "nobody")
            .await
            .unwrap();
        assert!(matches!(
            bare.recover_with_key(&server, &unknown, "Nobody").await,
            Err(SdkError::NotFound(_))
        ));
        // Once the drawer key is removed, it recovers nothing: the record
        // names its identity, but the key is not one of its roots now.
        desktop
            .portable()
            .remove_root(
                identity,
                RootSigner::Key(&in_hand),
                &drawer.credentials()[0].root(),
            )
            .await
            .unwrap();
        // Signing in carries the state to the server.
        desktop.sign_in_portable(&server, identity).await.unwrap();
        let later = new_device().await;
        later.save_invite_server(&find).await.unwrap();
        assert!(matches!(
            later.recover_with_key(&server, &drawer, "Sam").await,
            Err(SdkError::NotARoot)
        ));
        desktop.close().await;
        tv.close().await;
        fresh.close().await;
        bare.close().await;
        later.close().await;
        invites.server.stop().await;
    }

    /// P7-08, Apple: one key, one identity, two APIs. An identity made on
    /// a Linux desktop with a key over raw CTAP2 joins a server; an iPhone
    /// with nothing but that key, reached through the system WebAuthn API,
    /// finds the identity by the handle the key gives back, pairs itself
    /// and signs in. Then the reverse: an identity made on the iPhone
    /// through WebAuthn is recovered by a Linux desktop over CTAP2.
    #[tokio::test]
    async fn a_key_identity_crosses_between_ctap_and_webauthn_devices() {
        use spoolframe_client_sdk::{RootSignature, RootSigner, SoftSecurityKey};

        let invites = invites("sdk-p7-08-webauthn").await;
        let server = crate::support::key(invites.server.server.id());
        let find = invites.root.invite_link().await.unwrap().link;
        let new_invite = || {
            invites.create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: None,
                expires: None,
                role: None,
            })
        };

        for made_through_webauthn in [false, true] {
            let key = if made_through_webauthn {
                SoftSecurityKey::webauthn()
            } else {
                SoftSecurityKey::new()
            };
            let other_way = if made_through_webauthn {
                key.as_ctap()
            } else {
                key.as_webauthn()
            };
            let maker = new_device().await;
            let identity = maker
                .portable()
                .create_with_keys(&[&key], "Sam")
                .await
                .unwrap();
            maker
                .portable()
                .pair_self(identity, RootSigner::Key(&key))
                .await
                .unwrap();
            let created = new_invite().await;
            maker
                .redeem_invite_portable(&created.link, identity, Some("Sam"))
                .await
                .unwrap();

            let other = new_device().await;
            other.save_invite_server(&find).await.unwrap();
            let handle = maker
                .portable()
                .identity_record(identity)
                .await
                .unwrap()
                .genesis
                .unwrap()
                .handle;
            let record = other
                .fetch_identity_record_by_handle(&server, handle)
                .await
                .unwrap();
            assert_eq!(record.user, identity);
            assert_eq!(
                other
                    .recover_with_key(&server, &other_way, "Sam")
                    .await
                    .unwrap(),
                identity
            );
            let credential = other
                .portable()
                .pair_self(identity, RootSigner::Key(&other_way))
                .await
                .unwrap();
            assert_eq!(
                matches!(credential.signature, RootSignature::WebAuthn { .. }),
                !made_through_webauthn,
                "{credential:?}"
            );
            let signed_in = other.sign_in_portable(&server, identity).await.unwrap();
            assert_eq!(signed_in.user().user_id, format!("portable:{identity}"));
            maker.close().await;
            other.close().await;
        }
        invites.server.stop().await;
    }

    /// P7-08: a key added to a phrase identity carries the identity's id as
    /// its handle, so a fresh install with only that key finds the
    /// identity by handle too, and keeps its id.
    #[tokio::test]
    async fn a_phrase_identity_s_added_key_recovers_it_by_handle() {
        use spoolframe_client_sdk::{RootSigner, SoftSecurityKey};

        let invites = invites("sdk-p7-08-phrase-key").await;
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: Some("Sam".into()),
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        let server = crate::support::key(invites.server.server.id());
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap();
        let key = SoftSecurityKey::new();
        phone
            .portable()
            .add_root(identity, RootSigner::Phrase, &key, "Sam")
            .await
            .unwrap();
        assert_eq!(
            key.credentials()[0].user_handle(),
            Some(*identity.as_bytes())
        );
        // Signing in again carries the state that adds the key.
        phone.sign_in_portable(&server, identity).await.unwrap();

        let find = invites.root.invite_link().await.unwrap().link;
        let fresh = new_device().await;
        fresh.save_invite_server(&find).await.unwrap();
        let record = fresh
            .fetch_identity_record_by_handle(&server, *identity.as_bytes())
            .await
            .unwrap();
        assert_eq!(record.user, identity);
        assert!(record.genesis.is_none(), "{record:?}");
        assert_eq!(
            fresh.recover_with_key(&server, &key, "Sam").await.unwrap(),
            identity
        );
        fresh
            .portable()
            .pair_self(identity, RootSigner::Key(&key))
            .await
            .unwrap();
        let on_fresh = fresh.sign_in_portable(&server, identity).await.unwrap();
        assert_eq!(on_fresh.user().user_id, format!("portable:{identity}"));
        phone.close().await;
        fresh.close().await;
        invites.server.stop().await;
    }

    /// A link without a code only finds and saves the server; the user
    /// signs in with an account they have.
    #[tokio::test]
    async fn a_link_without_a_code_saves_the_server_to_sign_in_to() {
        let invites = invites("sdk-invite-no-code").await;
        invites
            .server
            .add_user("alice", "battery staple", None)
            .await;
        // As sent: the https form (PX-45).
        let link = invites.root.invite_link().await.unwrap().share_link;
        let client = new_device().await;
        let info = client.read_invite(&link).await.unwrap();
        assert!(!info.has_code, "{info:?}");
        let entry = client.save_invite_server(&link).await.unwrap();
        assert!(entry.pinned && entry.verified, "{entry:?}");
        assert!(matches!(
            client.redeem_invite(&link, "mum", None, PASSWORD).await,
            Err(SdkError::InvalidInput(_))
        ));
        let alice = client
            .sign_in(&entry.endpoint_id, "alice", "battery staple", false)
            .await
            .unwrap();
        assert_eq!(alice.user().username, "alice");
        client.close().await;
        invites.server.stop().await;
    }

    /// A device with nothing but the link makes an account with an app
    /// passkey, and keeps its session; the server is saved. The feature's
    /// calls are reached through it being on; one the server does not
    /// have is refused before anything is sent.
    #[tokio::test]
    async fn a_device_joins_with_a_passkey_and_no_password() {
        let invites = invites("sdk-invite-passkey").await;
        let created = invites.create(create_user()).await;
        let id = crate::support::key(invites.server.server.id());
        let client = new_device().await;
        let link = &created.share_link;
        let mut app = crate::app_passkeys::App::new();

        let invited = client
            .invited::<spoolframe_client_sdk::gate::October2026>(link)
            .await
            .unwrap();
        let creation = invited
            .begin_invite_passkey("pia", Some("Pia"))
            .await
            .unwrap();
        assert_eq!(creation.user_name, "pia @ Home Media");
        let made = app.create(&creation, "Pia's iPhone");
        let session = invited.redeem_invite_passkey(made, false).await.unwrap();
        assert!(session.has_feature(spoolframe_client_sdk::Feature::October2026));

        assert_eq!(
            (
                session.user().username.as_str(),
                session.user().display_name.as_str()
            ),
            ("pia", "Pia")
        );
        let saved = client.servers().await.unwrap();
        assert!(saved.iter().any(|s| s.endpoint_id == id && s.pinned));
        assert_eq!(client.profiles(&id).await.unwrap().len(), 1);
        client.close().await;
        invites.server.stop().await;
    }

    /// The same through the FFI: the invite's calls are an object of
    /// their own, got from the link.
    #[tokio::test]
    async fn an_app_joins_with_a_passkey_through_the_ffi() {
        let invites = invites("ffi-invite-passkey").await;
        let created = invites.create(create_user()).await;
        let client = new_device().await;
        let app = SpoolClient::from(client.clone());
        let mut passkeys = crate::app_passkeys::App::new();

        let invited = app
            .invited_october_2026(created.share_link.clone())
            .await
            .unwrap();
        assert_eq!(invited.link(), created.share_link);
        let creation = invited
            .begin_invite_passkey("pia".into(), Some("Pia".into()))
            .await
            .unwrap();
        let made = passkeys.create(&creation, "Pia's iPhone");
        let session = invited.redeem_invite_passkey(made, false).await.unwrap();

        assert!(session.has_feature(spoolframe_client_sdk::Feature::October2026));
        assert_eq!(session.user().username, "pia");
        client.close().await;
        invites.server.stop().await;
    }

    /// An app that did not ask for the feature is told `FeatureOff`, an
    /// older server's case, and makes nothing.
    #[tokio::test]
    async fn the_ffi_refuses_invite_passkeys_with_the_feature_off() {
        let invites = invites("ffi-invite-passkey-off").await;
        let created = invites.create(create_user()).await;
        let client = Client::open_with_options(
            Arc::new(MemoryStorage::default()),
            device(),
            spoolframe_client_sdk::ClientOptions {
                lan_discovery: false,
                features: spoolframe_client_sdk::Features::empty(),
                ..spoolframe_client_sdk::ClientOptions::default()
            },
        )
        .await
        .unwrap();
        let app = SpoolClient::from(client.clone());

        let refused = app
            .invited_october_2026(created.share_link.clone())
            .await
            .err()
            .unwrap();

        assert_eq!(
            (refused.clone(), refused.kind()),
            (
                SpoolError::FeatureOff {
                    feature: spoolframe_client_sdk::Feature::October2026
                },
                spoolframe_client_sdk::ErrorKind::ServerTooOld
            )
        );
        client.close().await;
        invites.server.stop().await;
    }

    /// Refused, nothing is saved; "Save server only" then pins it.
    #[tokio::test]
    async fn a_refused_redemption_saves_nothing_until_save_server_only() {
        let invites = invites("sdk-invite-refused").await;
        let created = invites.create(create_user()).await;
        invites
            .root
            .invite_revoke(created.invite.id.clone())
            .await
            .unwrap();
        let client = new_device().await;
        assert_eq!(
            client
                .redeem_invite(&created.link, "mum", None, PASSWORD)
                .await
                .unwrap_err(),
            SdkError::InviteInvalid
        );
        assert!(client.servers().await.unwrap().iter().all(|s| !s.pinned));
        let entry = client.save_invite_server(&created.link).await.unwrap();
        assert!(entry.pinned, "{entry:?}");
        let info = client.read_invite(&created.link).await.unwrap();
        assert!(info.saved, "{info:?}");
        client.close().await;
        invites.server.stop().await;
    }

    #[tokio::test]
    async fn each_refusal_is_its_own_error() {
        let invites = invites("sdk-invite-errors").await;
        let used = invites.create(create_user()).await;
        let client = new_device().await;
        client
            .redeem_invite(&used.link, "anna", None, PASSWORD)
            .await
            .unwrap();
        let other = new_device().await;
        assert_eq!(
            other
                .redeem_invite(&used.link, "bob", None, PASSWORD)
                .await
                .unwrap_err(),
            SdkError::InviteExhausted
        );
        let fresh = invites
            .create(NewInvite {
                uses: Some(2),
                ..create_user()
            })
            .await;
        assert_eq!(
            other
                .redeem_invite(&fresh.link, "anna", None, PASSWORD)
                .await
                .unwrap_err(),
            SdkError::UsernameTaken
        );
        let short = invites
            .create(NewInvite {
                expires: Some(spoolframe_admin_api::invite::MIN_EXPIRES_SECS),
                ..create_user()
            })
            .await;
        invites.server.clock.advance(Duration::from_secs(3601));
        assert_eq!(
            other
                .redeem_invite(&short.link, "bob", None, PASSWORD)
                .await
                .unwrap_err(),
            SdkError::InviteExpired
        );
        assert!(matches!(
            other.read_invite("https://example.com/invite").await,
            Err(SdkError::NotAnInvite)
        ));
        client.close().await;
        other.close().await;
        invites.server.stop().await;
    }

    /// An invite for a server already saved adds its hints to the
    /// addresses known; nothing else of the pin changes.
    #[tokio::test]
    async fn an_invite_for_a_saved_server_adds_its_hints() {
        let invites = invites("sdk-invite-hints").await;
        let link = invites.root.invite_link().await.unwrap().link;
        let client = new_device().await;
        let first = client.save_invite_server(&link).await.unwrap();
        let mut hinted = spoolframe_protocol::invite::parse_link(&link).unwrap();
        let elsewhere: std::net::SocketAddr = "203.0.113.9:7420".parse().unwrap();
        hinted.addrs.push(elsewhere);
        let again = client.save_invite_server(&hinted.link()).await.unwrap();
        assert_eq!(again.pinned_at, first.pinned_at);
        assert_eq!(again.server_id, first.server_id);
        assert!(again.addrs.contains(&elsewhere), "{again:?}");
        let saved = client.servers().await.unwrap();
        assert!(saved.iter().any(|s| s.addrs.contains(&elsewhere)));
        client.close().await;
        invites.server.stop().await;
    }

    /// P1-13: another key under a saved server's name is another server,
    /// saved beside it, not a change of the first one's identity.
    #[tokio::test]
    async fn another_key_under_a_saved_name_is_another_server() {
        let first = invites("sdk-invite-first").await;
        let second = invites("sdk-invite-second").await;
        assert_eq!(first.server.name.get(), second.server.name.get());
        let client = new_device().await;
        client
            .save_invite_server(&first.root.invite_link().await.unwrap().link)
            .await
            .unwrap();
        client
            .save_invite_server(&second.root.invite_link().await.unwrap().link)
            .await
            .unwrap();
        let saved: Vec<_> = client
            .servers()
            .await
            .unwrap()
            .into_iter()
            .filter(|s| s.pinned)
            .collect();
        assert_eq!(saved.len(), 2, "{saved:?}");
        client.close().await;
        first.server.stop().await;
        second.server.stop().await;
    }

    /// "Got an invite?" with a link: who answers, as `connect_invite`
    /// says it, and what the code is. Nothing is saved or used up.
    #[tokio::test]
    async fn a_link_is_looked_up_with_the_server_that_answered() {
        let invites = invites("sdk-lookup-link").await;
        let created = invites.create(create_user()).await;
        let id = crate::support::key(invites.server.server.id());
        let client = new_device().await;
        let found = client.look_up_invite(&created.share_link).await.unwrap();
        assert_eq!(found.server.endpoint_id, id);
        assert_eq!(found.server.name, "Home Media");
        assert_eq!(found.server.fingerprint, id.fingerprint());
        assert!(!found.server.pinned, "{:?}", found.server);
        assert_eq!(
            found.outcome,
            InviteOutcome::Valid {
                kind: InviteKind::CreateUser,
                role: Role::Consumer,
                expires_at: UNIX_EPOCH + Duration::from_secs(created.invite.expires_at as u64),
                // Made with no page: the CLI, which names no one.
                inviter: None,
            }
        );
        assert!(client.servers().await.unwrap().iter().all(|s| !s.pinned));
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 1);
        // Still unused: it then makes the account.
        client
            .redeem_invite(&created.share_link, "mum", None, PASSWORD)
            .await
            .unwrap();
        client.close().await;
        invites.server.stop().await;
    }

    /// "Got an invite?" with a code typed in, for a server given by its
    /// key and addresses, then for one saved: each outcome is its own.
    #[tokio::test]
    async fn a_typed_code_is_looked_up_at_a_server_and_each_outcome_told() {
        let invites = invites("sdk-lookup-code").await;
        let live = invites.create(create_user()).await;
        let revoked = invites.create(create_user()).await;
        invites
            .root
            .invite_revoke(revoked.invite.id.clone())
            .await
            .unwrap();
        let used = invites.create(create_user()).await;
        let link = spoolframe_protocol::invite::parse_link(&live.link).unwrap();
        let client = new_device().await;
        // As typed, in lowercase with spaces.
        let typed = live.code.replace('-', " ").to_lowercase();
        let found = client
            .look_up_invite_code(
                &spoolframe_client_sdk::parse_server_key(&link.server.to_string()).unwrap(),
                link.addrs.clone(),
                &typed,
            )
            .await
            .unwrap();
        assert_eq!(found.server.name, "Home Media");
        assert!(matches!(found.outcome, InviteOutcome::Valid { .. }));
        let outcome = |code: String| {
            let client = client.clone();
            let server = link.server.to_string();
            async move {
                client
                    .look_up_invite_code(
                        &spoolframe_client_sdk::parse_server_key(&server).unwrap(),
                        Vec::new(),
                        &code,
                    )
                    .await
                    .unwrap()
                    .outcome
            }
        };
        assert_eq!(outcome(revoked.code.clone()).await, InviteOutcome::Revoked);
        assert_eq!(outcome(super::WRONG.into()).await, InviteOutcome::NoMatch);
        client
            .redeem_invite(&used.link, "anna", None, PASSWORD)
            .await
            .unwrap();
        // Saved now: no address needed.
        assert_eq!(outcome(used.code.clone()).await, InviteOutcome::Used);
        let short = invites
            .create(NewInvite {
                expires: Some(spoolframe_admin_api::invite::MIN_EXPIRES_SECS),
                ..create_user()
            })
            .await;
        invites.server.clock.advance(Duration::from_secs(3601));
        assert_eq!(
            outcome(short.code.clone()).await,
            InviteOutcome::Expired {
                at: UNIX_EPOCH + Duration::from_secs(short.invite.expires_at as u64)
            }
        );
        client.close().await;
        invites.server.stop().await;
    }

    /// A code typed in joins with nothing else typed: its lookup's link
    /// names the server and the code, and redeems as a link would. Used,
    /// it is refused as redeeming it would be.
    #[tokio::test]
    async fn a_typed_code_joins_by_its_lookups_link() {
        let invites = invites("sdk-redeem-code").await;
        let created = invites.create(create_user()).await;
        let link = spoolframe_protocol::invite::parse_link(&created.link).unwrap();
        let client = new_device().await;
        let found = client
            .look_up_invite_code(
                &spoolframe_client_sdk::parse_server_key(&link.server.to_string()).unwrap(),
                link.addrs.clone(),
                &created.code,
            )
            .await
            .unwrap();
        let made = spoolframe_protocol::invite::parse_link(&found.link).unwrap();
        assert_eq!(
            (made.server, made.name.as_deref(), made.code.is_some()),
            (link.server, Some("Home Media"), true)
        );
        let session = client
            .redeem_invite_code(
                &spoolframe_client_sdk::parse_server_key(&link.server.to_string()).unwrap(),
                link.addrs.clone(),
                &created.code,
                "mum",
                None,
                PASSWORD,
            )
            .await
            .unwrap();
        assert_eq!(session.user().username, "mum");
        assert_eq!(
            client
                .redeem_invite_code(
                    &spoolframe_client_sdk::parse_server_key(&link.server.to_string()).unwrap(),
                    Vec::new(),
                    &created.code,
                    "dad",
                    None,
                    PASSWORD
                )
                .await
                .unwrap_err(),
            SdkError::InviteExhausted
        );
        client.close().await;
        invites.server.stop().await;
    }

    /// A guest who leaves long after signing in is not asked to confirm:
    /// their credential signs them in again, and that session leaves. The
    /// server goes from this device with its last profile.
    #[tokio::test]
    async fn a_guest_leaves_by_signing_in_again_by_itself() {
        let invites = invites("sdk-guest-leaves").await;
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: None,
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        let server = crate::support::key(invites.server.server.id());
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        let session = phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap()
            .session;
        assert_eq!(session.user().portable_id(), Some(identity));
        invites.server.clock.advance(Duration::from_secs(11 * 60));
        session.leave_server().await.unwrap();
        assert!(
            phone
                .servers()
                .await
                .unwrap()
                .iter()
                .all(|s| s.endpoint_id != server || !s.pinned)
        );
        phone.close().await;
        invites.server.stop().await;
    }

    /// A pairing's servers are each signed in to as the guest, and one
    /// this device cannot sign in to is said, not stopped at.
    #[tokio::test]
    async fn a_paired_guest_is_signed_in_on_each_server_brought() {
        let invites = invites("sdk-sign-in-paired").await;
        let created = invites
            .create(NewInvite {
                kind: spoolframe_admin_api::InviteKind::PortableAccount,
                note: None,
                uses: None,
                expires: None,
                role: None,
            })
            .await;
        let server = crate::support::key(invites.server.server.id());
        let phone = new_device().await;
        let (identity, _phrase) = phone.portable().create("Sam").await.unwrap();
        phone
            .redeem_invite_portable(&created.link, identity, Some("Sam"))
            .await
            .unwrap();
        let tv = new_device().await;
        tv.portable().set_allow_guests(true).await.unwrap();
        let pairing = tv.start_pairing("Living room TV").await.unwrap();
        let offer = phone.scan_pairing(pairing.link(), identity).await.unwrap();
        let (authorized, paired) = tokio::join!(offer.authorize(None), async {
            pairing.wait().await.unwrap().confirm().await
        });
        authorized.unwrap();
        let paired = paired.unwrap();
        let mut servers: Vec<spoolframe_protocol::EndpointKey> = paired
            .servers
            .iter()
            .map(|s| s.endpoint_id.parse().unwrap())
            .collect();
        // Not a point on the curve: no server answers to it.
        let nowhere = spoolframe_protocol::EndpointKey::from_bytes([0xab; 32]);
        servers.push(nowhere);
        let guests = tv.portable().guest_list().await.unwrap();
        assert_eq!(
            guests
                .iter()
                .map(|g| (g.id, g.pairing.server.as_ref().map(|s| s.name.as_str())))
                .collect::<Vec<_>>(),
            [(identity, Some("Home Media"))]
        );
        let signed = tv.sign_in_paired(identity, &servers).await;
        let signed_in: Vec<String> = signed
            .sessions
            .iter()
            .map(|s| s.server().to_string())
            .collect();
        let failed: Vec<_> = signed.failed.iter().map(|(s, _)| *s).collect();
        assert_eq!(
            (signed_in, failed),
            (vec![server.to_string()], vec![Some(nowhere)])
        );
        phone.close().await;
        tv.close().await;
        invites.server.stop().await;
    }

    /// Guessing through the SDK ends as through the wire.
    #[tokio::test]
    async fn codes_that_match_nothing_end_in_rate_limited() {
        let invites = invites("sdk-lookup-guesses").await;
        let created = invites.create(create_user()).await;
        let client = new_device().await;
        let link = spoolframe_protocol::invite::parse_link(&created.link).unwrap();
        for _ in 0..5 {
            assert_eq!(
                client
                    .look_up_invite_code(
                        &spoolframe_client_sdk::parse_server_key(&link.server.to_string()).unwrap(),
                        link.addrs.clone(),
                        super::WRONG
                    )
                    .await
                    .unwrap()
                    .outcome,
                InviteOutcome::NoMatch
            );
        }
        assert!(matches!(
            client.look_up_invite(&created.link).await,
            Err(SdkError::RateLimited { .. })
        ));
        client.close().await;
        invites.server.stop().await;
    }

    /// What is not a code, or a link with none, is refused before
    /// anything is sent; an app that did not list the feature is told so.
    #[tokio::test]
    async fn what_cannot_be_looked_up_is_refused_before_it_is_sent() {
        let invites = invites("sdk-lookup-refused").await;
        let created = invites.create(create_user()).await;
        let no_code = invites.root.invite_link().await.unwrap().link;
        let id = crate::support::key(invites.server.server.id());
        let client = new_device().await;
        assert_eq!(
            client
                .look_up_invite_code(&id, Vec::new(), "QW7K-2MFP")
                .await
                .unwrap_err(),
            SdkError::NotAnInviteCode
        );
        assert_eq!(
            client
                .look_up_invite_code(&id, Vec::new(), &created.link)
                .await
                .unwrap_err(),
            SdkError::NotAnInviteCode
        );
        assert!(matches!(
            client.look_up_invite(&no_code).await,
            Err(SdkError::InvalidInput(_))
        ));
        assert_eq!(
            client.look_up_invite("not a link").await.unwrap_err(),
            SdkError::NotAnInvite
        );
        client.close().await;
        invites.server.stop().await;
    }

    /// The session tokens the device keeps for `server` now.
    async fn tokens(storage: &MemoryStorage, server: &str) -> Vec<String> {
        use spoolframe_client_sdk::Storage as _;
        let key = spoolframe_client_sdk::storage::keys::sessions(server);
        let kept = storage.secret(&key).await.unwrap().unwrap_or_default();
        let sessions: Vec<serde_json::Value> = serde_json::from_slice(&kept).unwrap_or_default();
        sessions
            .iter()
            .filter_map(|s| s["token"].as_str().map(str::to_owned))
            .collect()
    }

    /// Every line the app's log sink is handed, as text.
    #[derive(Clone, Default)]
    struct Sunk(Arc<std::sync::Mutex<String>>);

    impl spoolframe_client_ffi::LogSink for Sunk {
        fn log(&self, _: spoolframe_client_ffi::LogLevel, target: String, message: String) {
            let mut text = self.0.lock().unwrap();
            text.push_str(&format!("{target}: {message}\n"));
        }
    }

    /// What an app's log sink is handed, at its most verbose, while the
    /// device joins with an invite (its code, a password, and a lookup
    /// URL that carries a password and a token of its own), has its
    /// profile locked by a PIN and unlocked with it, signs in with the
    /// password, and makes a
    /// portable identity and recovers it from its phrase: none of those
    /// secrets, nor the session tokens the server gave.
    #[tokio::test]
    async fn no_secret_reaches_the_apps_log_sink() {
        if !support::alone("invites::sdk::no_secret_reaches_the_apps_log_sink") {
            return;
        }
        let sunk = Sunk::default();
        // Every crate the apps link the core from, at TRACE: what a
        // sink can be given at most.
        let filter = [
            "spoolframe_client_ffi",
            "spoolframe_client_sdk",
            "spoolframe_hls_bridge",
            "spoolframe_protocol",
            "spoolframe_types",
        ]
        .map(|krate| format!("{krate}=trace"))
        .join(",");
        assert_eq!(
            spoolframe_client_ffi::set_log_sink(Arc::new(sunk.clone()), filter),
            Ok(true)
        );

        let invites = invites("sdk-invite-log-sink").await;
        let created = invites.create(create_user()).await;
        let id = crate::support::key(invites.server.server.id());
        let storage = Arc::new(MemoryStorage::default());
        let client = support::sdk_client(storage.clone(), device())
            .await
            .unwrap();
        let lookup = "https://relay-user:relay-pa55word@127.0.0.1:9/pkarr?token=lookup-t0ken";
        let link = format!("{}&lookup={lookup}", created.share_link);
        let mut tokens_given = Vec::new();

        let joined = client
            .redeem_invite(&link, "mum", None, PASSWORD)
            .await
            .unwrap();
        tokens_given.extend(tokens(&storage, &id.to_string()).await);
        let pin = "482915";
        joined.set_pin(pin, None).await.unwrap();
        joined.set_pin_required(None, true).await.unwrap();
        client.close().await;

        let client = support::sdk_client(storage.clone(), device())
            .await
            .unwrap();
        let addrs = invites.server.server.addr().ip_addrs().copied().collect();
        client.add_address(&id, addrs).unwrap();
        let mum = client
            .profiles(&id)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.user().username == "mum")
            .unwrap();
        assert!(mum.user().locked);
        mum.unlock(pin).await.unwrap();
        mum.libraries().await.unwrap();
        tokens_given.extend(tokens(&storage, &id.to_string()).await);
        // Signed in again with the password: still behind the PIN here.
        client.sign_in(&id, "mum", PASSWORD, false).await.unwrap();
        tokens_given.extend(tokens(&storage, &id.to_string()).await);

        let portable = spoolframe_client_sdk::portable::Portable::new(storage.clone());
        let (_, phrase) = portable.create("Mum").await.unwrap();
        let phrase = phrase.to_string();
        let elsewhere = Arc::new(MemoryStorage::default());
        spoolframe_client_sdk::portable::Portable::new(elsewhere)
            .recover(&phrase, "Mum")
            .await
            .unwrap();
        // A server looked up at an address typed with a user, a password
        // and a token: refused, or looked up without them; nothing
        // answers there either way.
        for typed in [
            "https://lookup-user:lookup-pa55@127.0.0.1:9/x?token=lookup-qu3ry",
            "127.0.0.1:9/x?token=lookup-qu3ry#lookup-qu3ry",
        ] {
            assert!(client.look_up_server(typed).await.is_err(), "{typed}");
        }
        client.close().await;
        invites.server.stop().await;

        // The sink is handed lines on a thread of its own: one logged
        // now comes after every line above, so once it is there, they
        // all are.
        let last = "the secrets test's last line";
        tracing::info!(target: "spoolframe_client_sdk", "{last}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !sunk.0.lock().unwrap().contains(last) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the sink was not handed the last line"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let text = sunk.0.lock().unwrap().clone();
        assert!(
            text.contains("spoolframe_client_sdk"),
            "the sink was handed the SDK's lines: {text}"
        );
        assert!(!tokens_given.is_empty(), "the server gave tokens");
        let mut secrets = vec![
            ("the invite code", created.code.clone()),
            ("the password", PASSWORD.to_owned()),
            ("the PIN", pin.to_owned()),
            ("the recovery phrase", phrase),
            ("the lookup URL's password", "relay-pa55word".to_owned()),
            ("the lookup URL's token", "lookup-t0ken".to_owned()),
            ("a looked-up address's user", "lookup-user".to_owned()),
            ("a looked-up address's password", "lookup-pa55".to_owned()),
            ("a looked-up address's token", "lookup-qu3ry".to_owned()),
        ];
        secrets.extend(tokens_given.into_iter().map(|t| ("a session token", t)));
        for (what, secret) in secrets {
            assert!(!text.contains(&secret), "{what} reached the sink:\n{text}");
        }
    }
}

/// An account made with an invite and an app passkey, no password:
/// feature `spoolframe:october-2026`.
mod with_passkey {
    use super::*;
    use crate::app_passkeys::App;
    use spoolframe_protocol::{
        BeginInvitePasskey, Feature, Features, FinishPasskeyRegistration, PasskeyCreation,
        RedeemInviteWithPasskey,
    };

    /// A device that has not signed in, its `Hello` naming the feature.
    async fn stranger(invites: &Invites) -> TestClient {
        let device = invites.server.client().await;
        let info = device
            .hello_with_features(
                spoolframe_types::Platform::Linux,
                Features::only(Feature::October2026),
            )
            .await;
        assert!(info.features.contains(Feature::October2026));
        device
    }

    async fn begin(device: &TestClient, code: &str, username: &str) -> Response {
        let request = Request::BeginInvitePasskey(BeginInvitePasskey {
            code: code.into(),
            username: username.into(),
            display_name: Some("Pia".into()),
        });
        device.call(None, request).await
    }

    /// What the platform makes the passkey with, from `begin`'s answer.
    async fn creation(device: &TestClient, begun: Response) -> PasskeyCreation {
        match begun {
            Response::Ok(Reply::PasskeyRegistrationBegun(begun)) => begun.for_server(
                &spoolframe_protocol::EndpointKey::from_bytes(*device.conn.remote_id().as_bytes()),
                &device.server_id().await,
            ),
            other => panic!("not begun: {other:?}"),
        }
    }

    async fn made(
        device: &TestClient,
        app: &mut App,
        code: &str,
        username: &str,
    ) -> FinishPasskeyRegistration {
        let begun = begin(device, code, username).await;
        app.create(&creation(device, begun).await, "Pia's iPhone")
    }

    async fn finish(device: &TestClient, code: &str, made: FinishPasskeyRegistration) -> Response {
        let request = Request::RedeemInviteWithPasskey(RedeemInviteWithPasskey {
            code: code.into(),
            finish: made,
            remember: true,
        });
        device.call(None, request).await
    }

    fn two_uses() -> NewInvite {
        NewInvite {
            uses: Some(2),
            ..create_user()
        }
    }

    /// The whole ceremony: the account is made with the invite's role and
    /// its passkey alone, the device signed in and trusted, a use taken;
    /// the passkey then signs in.
    #[tokio::test]
    async fn an_invite_and_a_passkey_make_an_account_with_no_password() {
        let invites = Invites::start("invite-passkey").await;
        let created = invites.create(two_uses()).await;
        let phone = stranger(&invites).await;
        let mut app = App::new();
        let made = made(&phone, &mut app, &created.code, "pia").await;

        let session = match finish(&phone, &created.code, made).await {
            Response::Ok(Reply::LoggedIn {
                session,
                remembered: true,
                password_change_required: false,
                ..
            }) => session,
            other => panic!("not signed in: {other:?}"),
        };
        match phone.call(Some(&session), Request::WhoAmI).await {
            Response::Ok(Reply::WhoAmI(WhoAmIReply { user, .. })) => {
                assert_eq!(
                    (user.username.as_str(), user.display_name.as_str()),
                    ("pia", "Pia")
                );
            }
            other => panic!("{other:?}"),
        }
        let pia = invites
            .server
            .store
            .user_by_name("pia")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (pia.role, pia.has_password, pia.has_passkey),
            (spoolframe_types::Role::Consumer, false, true)
        );
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 1);

        let tv = stranger(&invites).await;
        let request = match tv
            .call(None, Request::BeginPasskeySignIn { username: None })
            .await
        {
            Response::Ok(Reply::PasskeySignInBegun(begun)) => begun.for_server(
                &spoolframe_protocol::EndpointKey::from_bytes(*tv.conn.remote_id().as_bytes()),
                &tv.server_id().await,
            ),
            other => panic!("{other:?}"),
        };
        let signed = Request::FinishPasskeySignIn {
            signed: app.get(&request),
            remember: false,
        };
        assert!(matches!(
            tv.call(None, signed).await,
            Response::Ok(Reply::LoggedIn { .. })
        ));
        invites.server.stop().await;
    }

    /// A username someone has is refused at the beginning; one taken
    /// between the beginning and the finish, at the finish, and the
    /// invite keeps its use.
    #[tokio::test]
    async fn a_username_taken_before_the_finish_keeps_the_invite() {
        let invites = Invites::start("invite-passkey-taken").await;
        let created = invites.create(two_uses()).await;
        let phone = stranger(&invites).await;
        assert_eq!(
            begin(&phone, &created.code, "root").await,
            Response::Err(Error::UsernameTaken)
        );
        let made = made(&phone, &mut App::new(), &created.code, "pia").await;
        logged_in(
            invites
                .stranger()
                .await
                .call(None, redeem(&created.code, "pia"))
                .await,
        );

        assert_eq!(
            finish(&phone, &created.code, made).await,
            Response::Err(Error::UsernameTaken)
        );
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 1);
        invites.server.stop().await;
    }

    /// An invite used up or expired between the beginning and the finish
    /// says so at the finish, and nothing is made.
    #[tokio::test]
    async fn an_invite_used_up_or_expired_before_the_finish_makes_nothing() {
        let invites = Invites::start("invite-passkey-spent").await;
        let used = invites.create(create_user()).await;
        let phone = stranger(&invites).await;
        let made_for_used = made(&phone, &mut App::new(), &used.code, "pia").await;
        logged_in(
            invites
                .stranger()
                .await
                .call(None, redeem(&used.code, "anna"))
                .await,
        );
        assert_eq!(
            finish(&phone, &used.code, made_for_used).await,
            Response::Err(Error::InviteExhausted)
        );

        let expiring = invites
            .create(NewInvite {
                expires: Some(invite::MIN_EXPIRES_SECS),
                ..create_user()
            })
            .await;
        let made_for_expiring = made(&phone, &mut App::new(), &expiring.code, "pia").await;
        invites.server.clock.advance(Duration::from_secs(3601));
        assert_eq!(
            finish(&phone, &expiring.code, made_for_expiring).await,
            Response::Err(Error::InviteExpired)
        );
        assert!(
            invites
                .server
                .store
                .user_by_name("pia")
                .await
                .unwrap()
                .is_none()
        );
        invites.server.stop().await;
    }

    /// A device whose `Hello` did not name the feature is answered as one
    /// asking what the server does not know, for either half; the invite
    /// is not used.
    #[tokio::test]
    async fn a_device_that_did_not_name_the_feature_is_refused() {
        let invites = Invites::start("invite-passkey-unnamed").await;
        let created = invites.create(create_user()).await;
        let phone = invites.stranger().await;

        assert_eq!(
            begin(&phone, &created.code, "pia").await,
            Response::Err(Error::Unsupported {
                request: "begin_invite_passkey".into()
            })
        );
        let made = made(
            &stranger(&invites).await,
            &mut App::new(),
            &created.code,
            "pia",
        )
        .await;
        assert_eq!(
            finish(&phone, &created.code, made).await,
            Response::Err(Error::Unsupported {
                request: "redeem_invite_with_passkey".into()
            })
        );
        assert_eq!(invites.root.invite_list().await.unwrap()[0].uses_left, 1);
        invites.server.stop().await;
    }

    /// The registration is the device's that began it: another's finish is
    /// refused and leaves it to that device, which then finishes it.
    #[tokio::test]
    async fn a_finish_from_another_device_is_refused() {
        let invites = Invites::start("invite-passkey-other-device").await;
        let created = invites.create(create_user()).await;
        let phone = stranger(&invites).await;
        let made = made(&phone, &mut App::new(), &created.code, "pia").await;
        let thief = stranger(&invites).await;

        assert_eq!(
            finish(&thief, &created.code, made.clone()).await,
            Response::Err(Error::InvalidCredentials)
        );
        assert!(matches!(
            finish(&phone, &created.code, made).await,
            Response::Ok(Reply::LoggedIn { .. })
        ));
        invites.server.stop().await;
    }
}
