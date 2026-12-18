//! What client/1's requests and replies are to their operations, through
//! the services' pools.

use super::*;
use spoolframe_services::operations::{Owner, Pool};

/// Whether `request` draws on the strangers' budget, as its class says.
fn on_strangers_budget(request: &Request) -> bool {
    super::super::classify::of(request).budget == super::super::classify::Budget::Strangers
}

/// The pool `request`'s operation is held in, as its class says.
fn pool(request: &Request) -> Pool {
    super::super::classify::of(request).pool
}

fn operation() -> Operation {
    Operation {
        id: "request-1".into(),
        instance: "process-1".into(),
        expires_at_ms: 10_000,
    }
}

/// An anonymous request from `endpoint`.
fn at(endpoint: &str) -> Owner<'_> {
    Owner {
        endpoint,
        user: None,
    }
}

/// `user`'s request from `endpoint`.
fn of<'a>(endpoint: &'a str, user: &'a str) -> Owner<'a> {
    Owner {
        endpoint,
        user: Some(user),
    }
}

fn media() -> spoolframe_types::MediaId {
    spoolframe_types::MediaId::new(
        spoolframe_types::Namespace::Plex,
        spoolframe_types::MediaKind::Movie,
        "1",
    )
    .unwrap()
}

fn change_subtitle() -> Request {
    Request::ChangeSubtitle {
        handle: spoolframe_protocol::PlaybackHandle::from("h"),
        subtitle: None,
        bitmap: Default::default(),
        position_ms: 0,
        display: None,
        onward_share: None,
    }
}

fn login() -> Request {
    Request::LoginPassword(spoolframe_protocol::LoginPassword {
        username: "alice".into(),
        password: "correct horse".into(),
        remember: false,
    })
}

fn await_sign_in() -> Request {
    Request::AwaitDeviceSignIn {
        request: "r".into(),
    }
}

/// `BeginConfirmPasskey`'s outcome for a user with `passkeys` passkeys
/// whose credential ids are 1 KiB each: nothing caps how many a user
/// has, so it can be far more than the 64 KiB its kind reserves.
fn ceremony(passkeys: usize) -> RpcReply {
    Response::Ok(Reply::PasskeySignInBegun(
        spoolframe_protocol::passkeys::PasskeySignInBegun {
            nonce: vec![0; 32],
            allow_credential_ids: vec![vec![7; 1024]; passkeys],
        },
    ))
    .into()
}

/// `users` users' `BeginConfirmPasskey`s, each from an endpoint of its
/// own, all admitted while none has finished, then each finished with
/// `reply`.
fn confirm_at_once(cache: &ClientOperations, users: usize, reply: &RpcReply) {
    let mut op = operation();
    let begun: Vec<_> = (0..users)
        .map(|i| {
            let user = format!("user-{i}");
            op.id = format!("{user}-confirm").into();
            cache
                .begin(
                    of(&user, &user),
                    "process-1",
                    named(&op),
                    [1; 32],
                    class(&Request::BeginConfirmPasskey),
                    1,
                )
                .unwrap()
        })
        .collect();
    for invocation in begun {
        cache.finish(invocation.execute.unwrap(), completion(reply.clone()), 1);
    }
}

/// One list says which requests draw on the strangers' budget, and the
/// anonymous sign-in pool holds exactly those.
#[test]
fn the_strangers_budget_and_the_sign_in_pool_are_one_list() {
    assert!(on_strangers_budget(&Request::BeginPortableSignIn));
    assert!(on_strangers_budget(&Request::BeginPasskeySignIn {
        username: None
    }));
    assert!(!on_strangers_budget(&Request::BeginDeviceSignIn {
        remember: false
    }));
    assert!(!on_strangers_budget(&Request::Ping));
    assert!(!on_strangers_budget(&Request::AuthMethods));
}

/// Third review G-6 (finding 55): an outcome is admitted at what its
/// kind reserves and kept at its own size, up to a frame, so outcomes
/// larger than they reserved held more than the pool's bytes.
#[test]
fn outcomes_larger_than_reserved_never_hold_more_than_the_pool() {
    let budgets = Budgets::default();
    let cache = new(budgets.clone());
    confirm_at_once(&cache, 100, &ceremony(900));
    let (_, held) = budgets.held(Pool::SignedIn);
    let (_, room) = budgets.capacity(Pool::SignedIn);
    assert!(held <= room, "{held} bytes held of {room}");
}

/// One that did not fit is not kept: a retry runs it again, which for
/// a passkey ceremony makes a new nonce.
#[test]
fn an_outcome_that_does_not_fit_the_pool_runs_again_on_retry() {
    let cache = new(Budgets::default());
    confirm_at_once(&cache, 100, &ceremony(900));
    let mut op = operation();
    op.id = "user-99-confirm".into();
    let retry = cache
        .begin(
            of("user-99", "user-99"),
            "process-1",
            named(&op),
            [1; 32],
            class(&Request::BeginConfirmPasskey),
            2,
        )
        .unwrap();
    assert!(
        retry.execute.is_some(),
        "the retry was answered from a kept outcome"
    );
}

/// An invite's redemption (P6-01) is a sign-in on the strangers'
/// budget: held in their sign-in pool, where a refusal is not kept.
#[test]
fn an_invite_s_redemption_is_held_as_an_anonymous_sign_in() {
    let redeem = Request::RedeemInvite(spoolframe_protocol::RedeemInvite {
        code: "QW7K-2MFP-XR4T".into(),
        username: "mum".into(),
        display_name: None,
        password: "correct horse".into(),
    });
    let pool = pool(&redeem);
    assert!(pool.anonymous());
    assert_eq!(pool, Pool::SignIn);
}

/// Looking an invite up is a guess at its code, as redeeming is: held
/// in the strangers' sign-in pool too.
#[test]
fn an_invite_s_lookup_is_held_as_an_anonymous_sign_in() {
    let lookup = Request::LookupInvite(spoolframe_protocol::LookupInvite {
        code: "QW7K-2MFP-XR4T".into(),
    });
    let pool = pool(&lookup);
    assert!(pool.anonymous());
    assert_eq!(pool, Pool::SignIn);
}

/// Independent review M-1 (finding 48): eight strangers, each keeping
/// its endpoint's share of the anonymous pool with refused requests,
/// held it all, and every other device's sign-in was refused.
#[test]
fn eight_strangers_refused_requests_leave_room_for_a_ninth_s_login() {
    let budgets = Budgets::default();
    let anonymous = new(budgets.clone());
    let mut op = operation();
    let (share, _) = budgets.share(Pool::SignIn);
    for i in 0..spoolframe_services::operations::OWNER_SHARE {
        let endpoint = format!("stranger-{i}");
        for j in 0..share {
            op.id = format!("{endpoint}-{j}").into();
            let invocation = anonymous
                .begin(
                    at(&endpoint),
                    "process-1",
                    named(&op),
                    [1; 32],
                    class(&login()),
                    1,
                )
                .unwrap();
            anonymous.finish(
                invocation.execute.unwrap(),
                completion(
                    Response::Err(Error::RateLimited {
                        retry_after_ms: 200,
                    })
                    .into(),
                ),
                1,
            );
        }
    }
    op.id = "login".into();
    assert!(
        anonymous
            .begin(
                at("fresh-device"),
                "process-1",
                named(&op),
                [1; 32],
                class(&login()),
                2
            )
            .is_ok(),
        "a fresh device's LoginPassword was refused"
    );
}

/// An answer that a device sign-in is still pending changed nothing:
/// asking again waits again, so it is not kept.
#[test]
fn a_pending_answer_to_a_device_s_wait_is_not_kept() {
    let anonymous = new(Budgets::default());
    let mut op = operation();
    op.expires_at_ms = 1 + OPERATION_WINDOW_MS;
    let invocation = anonymous
        .begin(
            at("tv"),
            "process-1",
            named(&op),
            [1; 32],
            class(&await_sign_in()),
            1,
        )
        .unwrap();
    anonymous.finish(
        invocation.execute.unwrap(),
        completion(Response::Ok(Reply::DeviceSignInPending).into()),
        1,
    );
    assert!(
        anonymous
            .lookup(
                pool(&await_sign_in()),
                "tv",
                "process-1",
                named(&op),
                [1; 32],
                2
            )
            .unwrap()
            .is_none()
    );
}

/// Requests that draw on no rate limit (a device's sign-in and its
/// long polls, a trusted device's resume) are held apart from the
/// sign-ins the strangers' bucket meters: waits kept up by a few
/// strangers cannot take a login's room.
#[test]
fn device_sign_ins_waiting_leave_room_for_a_login() {
    let budgets = Budgets::default();
    let cache = new(budgets.clone());
    let (share, _) = budgets.share(pool(&await_sign_in()));
    let mut op = operation();
    let mut pending = Vec::new();
    for i in 0..spoolframe_services::operations::OWNER_SHARE {
        let endpoint = format!("stranger-{i}");
        for j in 0..share {
            op.id = format!("{endpoint}-{j}").into();
            pending.push(
                cache
                    .begin(
                        at(&endpoint),
                        "process-1",
                        named(&op),
                        [1; 32],
                        class(&await_sign_in()),
                        1,
                    )
                    .unwrap(),
            );
        }
    }
    assert!(pool(&login()).anonymous());
    op.id = "login".into();
    assert!(
        cache
            .begin(
                at("fresh-device"),
                "process-1",
                named(&op),
                [1; 32],
                class(&login()),
                1
            )
            .is_ok(),
        "a fresh device's LoginPassword was refused"
    );
}

fn progress_reports() -> [Request; 2] {
    [
        Request::UpdatePlaybackProgress {
            handle: spoolframe_protocol::PlaybackHandle::from("h"),
            sequence: 1,
            position_ms: 0,
        },
        Request::UpdateWatchProgress {
            id: media(),
            position_ms: 0,
        },
    ]
}

/// Reports twice a second go past a user's share of the operations
/// within minutes, and are all taken, and a start after them is too:
/// each one's sequence keeps it from applying twice, so it needs no
/// outcome for its operation's whole 15 minutes.
#[test]
fn reports_past_a_share_are_taken_and_a_start_still_is() {
    for report in progress_reports() {
        let budgets = Budgets::default();
        let cache = new(budgets.clone());
        let (share, _) = budgets.share(Pool::SignedIn);
        let mut now = 1;
        for n in 0..2 * share {
            now = 1 + n as u64 * 500;
            let op = Operation {
                id: format!("report-{n}").into(),
                instance: "process-1".into(),
                expires_at_ms: now + OPERATION_WINDOW_MS,
            };
            let invocation = cache
                .begin(
                    of("peer", "a"),
                    "process-1",
                    named(&op),
                    [1; 32],
                    class(&report),
                    now,
                )
                .unwrap_or_else(|refusal| panic!("report {n} refused: {refusal:?}"));
            cache.finish(
                invocation.execute.unwrap(),
                completion(Response::Ok(Reply::Done).into()),
                now,
            );
        }
        let start = Operation {
            id: "start".into(),
            instance: "process-1".into(),
            expires_at_ms: now + OPERATION_WINDOW_MS,
        };
        assert!(
            cache
                .begin(
                    of("peer", "a"),
                    "process-1",
                    named(&start),
                    [2; 32],
                    class(&change_subtitle()),
                    now,
                )
                .is_ok(),
            "the playback was refused"
        );
    }
}

/// A retry after a lost reply gets the report's `Done` for 30 s: run
/// again, it would be `StaleProgress`.
#[test]
fn a_report_s_outcome_is_replayed_for_30_s_then_dropped() {
    for report in progress_reports() {
        let cache = new(Budgets::default());
        let mut op = operation();
        op.expires_at_ms = 1 + OPERATION_WINDOW_MS;
        let invocation = cache
            .begin(
                of("peer", "a"),
                "process-1",
                named(&op),
                [1; 32],
                class(&report),
                1,
            )
            .unwrap();
        cache.finish(
            invocation.execute.unwrap(),
            completion(Response::Ok(Reply::Done).into()),
            1,
        );
        let replayed = |now| {
            let found = cache.lookup(pool(&report), "peer", "process-1", named(&op), [1; 32], now);
            found.unwrap().map(|i| i.outcome.borrow().clone())
        };
        assert_eq!(
            (replayed(1 + 29_000), replayed(1 + 31_000)),
            (Some(Some(Response::Ok(Reply::Done).into())), None)
        );
    }
}

/// A refused report holds nothing: its retry runs again.
#[test]
fn a_refused_report_is_not_kept() {
    let [report, _] = progress_reports();
    let cache = new(Budgets::default());
    let op = operation();
    let invocation = cache
        .begin(
            of("peer", "a"),
            "process-1",
            named(&op),
            [1; 32],
            class(&report),
            1,
        )
        .unwrap();
    cache.finish(
        invocation.execute.unwrap(),
        completion(Response::Err(Error::StaleProgress).into()),
        1,
    );
    let found = cache
        .lookup(pool(&report), "peer", "process-1", named(&op), [1; 32], 2)
        .unwrap();
    assert!(found.is_none());
}

/// Any other mutation's outcome stays as long as its operation.
#[test]
fn only_progress_is_kept_briefly() {
    let mark = Request::MarkWatched { id: media() };
    assert_eq!(class(&mark).kept_ms, None);
}

/// A position saved with no playback is a playback's last report: its
/// outcome is kept briefly too.
#[test]
fn a_saved_position_is_kept_briefly_as_progress() {
    let save = Request::SavePosition {
        id: media(),
        position_ms: 1,
        ago_ms: None,
    };
    assert_eq!(class(&save).kept_ms, Some(KEPT_BRIEFLY_MS));
}
