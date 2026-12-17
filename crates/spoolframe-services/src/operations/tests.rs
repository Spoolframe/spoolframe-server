//! The pools' rules, with an outcome of the tests' own: what a request is
//! and what its outcome did, client/1 says in its own tests
//! (`spoolframe-server`'s `client::operations`).

use super::*;

/// What client/1 reserves for a reply that is `Done`, a session, a code
/// or an error: a `MarkWatched`'s, a login's, a device's wait's.
const SMALL: usize = 16 << 10;

/// The operation a request names, owned, as a test changes it.
struct Op {
    id: String,
    instance: String,
    expires_at_ms: u64,
}

impl Op {
    fn named(&self) -> OperationId<'_> {
        OperationId {
            id: &self.id,
            instance: &self.instance,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

fn operation() -> Op {
    Op {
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

/// One protocol's operations over pools of their own.
fn operations() -> Operations<&'static str> {
    Operations::new("test/1", Budgets::default())
}

/// A signed-in request reserving `reserve`.
fn signed_in(reserve: usize) -> Class {
    Class {
        pool: Pool::SignedIn,
        reserve,
        kept_ms: None,
    }
}

/// An anonymous sign-in reserving `reserve`.
fn sign_in(reserve: usize) -> Class {
    Class {
        pool: Pool::SignIn,
        reserve,
        kept_ms: None,
    }
}

/// An outcome that changed something, small.
fn done(outcome: &'static str) -> Completion<&'static str> {
    Completion {
        outcome,
        accounted: SMALL,
        changed_nothing: false,
    }
}

/// Independent review M-3 (finding 49): eight users, each holding a
/// user's share, filled the pool, and every other user's mutations
/// were refused.
#[test]
fn eight_users_full_shares_leave_room_for_a_ninth_s_mark_watched() {
    let cache = operations();
    let mut op = operation();
    let mut pending = Vec::new();
    for i in 0..OWNER_SHARE {
        let (endpoint, user) = (format!("endpoint-{i}"), format!("user-{i}"));
        // Until the user's share, or the pool, refuses more.
        for j in 0.. {
            op.id = format!("{endpoint}-{j}");
            match cache.begin(
                of(&endpoint, &user),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(MAX_OUTCOME),
                1,
            ) {
                Ok(invocation) => pending.push(invocation),
                Err(_) => break,
            }
        }
    }
    op.id = "watched".into();
    assert!(
        cache
            .begin(
                of("endpoint-9", "user-9"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1
            )
            .is_ok(),
        "a ninth user's MarkWatched was refused"
    );
}

#[test]
fn one_user_s_pending_mutations_leave_room_for_another_s_mark_watched() {
    let cache = operations();
    let mut op = operation();
    // User A's subtitle changes, queued behind one handle's lock.
    let mut pending = Vec::new();
    for i in 0..64 {
        op.id = format!("a-{i}");
        pending.push(cache.begin(
            of("endpoint-a", "a"),
            "process-1",
            op.named(),
            [1; 32],
            signed_in(MAX_OUTCOME),
            1,
        ));
    }
    op.id = "b-watched".into();
    assert!(
        cache
            .begin(
                of("endpoint-b", "b"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1
            )
            .is_ok(),
        "user B's MarkWatched was refused"
    );
}

#[test]
fn a_user_on_many_devices_holds_only_a_user_s_share() {
    let cache = operations();
    let mut op = operation();
    let mut admitted = 0;
    for i in 0..64 {
        op.id = format!("a-{i}");
        let endpoint = format!("device-{i}");
        if cache
            .begin(
                of(&endpoint, "a"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(MAX_OUTCOME),
                1,
            )
            .is_ok()
        {
            admitted += 1;
        }
    }
    assert_eq!(admitted, MAX_BYTES / OWNER_SHARE / MAX_OUTCOME);
    op.id = "b".into();
    assert!(
        cache
            .begin(
                of("endpoint-b", "b"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(MAX_OUTCOME),
                1
            )
            .is_ok()
    );
}

#[test]
fn eight_pending_device_sign_ins_leave_room_for_a_login() {
    let anonymous = operations();
    let mut op = operation();
    let mut pending = Vec::new();
    for i in 0..8 {
        op.id = format!("await-{i}");
        let endpoint = format!("tv-{i}");
        pending.push(anonymous.begin(
            at(&endpoint),
            "process-1",
            op.named(),
            [1; 32],
            sign_in(SMALL),
            1,
        ));
    }
    op.id = "login".into();
    assert!(
        anonymous
            .begin(
                at("phone"),
                "process-1",
                op.named(),
                [1; 32],
                sign_in(SMALL),
                1
            )
            .is_ok(),
        "a new LoginPassword was refused"
    );
}

#[test]
fn a_finished_anonymous_outcome_is_replayed_briefly_then_dropped() {
    let anonymous = operations();
    let mut op = operation();
    op.expires_at_ms = 1 + WINDOW_MS;
    let invocation = anonymous
        .begin(
            at("peer"),
            "process-1",
            op.named(),
            [1; 32],
            sign_in(SMALL),
            1,
        )
        .unwrap();
    anonymous.finish(invocation.execute.unwrap(), done("logged in"), 1);
    let replayed = |now| {
        anonymous
            .lookup(Pool::SignIn, "peer", "process-1", op.named(), [1; 32], now)
            .unwrap()
            .is_some()
    };
    assert!(replayed(1 + 29_000), "not replayed within 30 s");
    assert!(!replayed(1 + 31_000), "still held after 30 s");
}

#[test]
fn a_signed_in_outcome_is_kept_until_its_operation_expires() {
    let cache = operations();
    let mut op = operation();
    op.expires_at_ms = 1 + WINDOW_MS;
    let invocation = cache
        .begin(
            of("peer", "a"),
            "process-1",
            op.named(),
            [1; 32],
            signed_in(SMALL),
            1,
        )
        .unwrap();
    cache.finish(invocation.execute.unwrap(), done("done"), 1);
    assert!(
        cache
            .lookup(
                Pool::SignedIn,
                "peer",
                "process-1",
                op.named(),
                [1; 32],
                WINDOW_MS
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn anonymous_capacity_is_isolated_and_replays_still_work_when_full() {
    let cache = operations();
    let mut op = operation();
    // Completed sign-ins still count against the anonymous endpoint
    // quota; refusals do not (finding 48).
    for i in 0..cache.budgets.share(Pool::SignIn).0 {
        op.id = i.to_string();
        let invocation = cache
            .begin(
                at("peer"),
                "process-1",
                op.named(),
                [1; 32],
                sign_in(SMALL),
                1,
            )
            .unwrap();
        cache.finish(invocation.execute.unwrap(), done("logged in"), 1);
    }
    op.id = "overflow".into();
    assert!(matches!(
        cache.begin(
            at("peer"),
            "process-1",
            op.named(),
            [1; 32],
            sign_in(SMALL),
            1
        ),
        Err(Refusal::Full)
    ));
    assert!(
        cache
            .begin(
                of("peer", "a"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1
            )
            .is_ok()
    );
    op.id = "0".into();
    assert!(
        cache
            .lookup(Pool::SignIn, "peer", "process-1", op.named(), [1; 32], 1)
            .unwrap()
            .unwrap()
            .execute
            .is_none()
    );
    assert!(matches!(
        cache.lookup(Pool::SignIn, "peer", "process-1", op.named(), [2; 32], 1),
        Err(Refusal::Conflict)
    ));
    // Independent endpoints can fill only the anonymous pool.
    let mut pending = Vec::new();
    for i in 0..64 {
        let endpoint = format!("other-{i}");
        pending.push(cache.begin(
            at(&endpoint),
            "process-1",
            op.named(),
            [1; 32],
            sign_in(MAX_OUTCOME),
            1,
        ));
    }
    assert!(pending.iter().any(Result::is_err));
    assert!(
        cache
            .begin(
                of("legitimate", "b"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1
            )
            .is_ok()
    );
}

#[tokio::test]
async fn simultaneous_duplicates_share_the_pending_and_completed_outcome() {
    let cache = operations();
    let op = operation();
    let owner = of("endpoint", "a");
    let first = cache
        .begin(owner, "process-1", op.named(), [1; 32], signed_in(SMALL), 1)
        .unwrap();
    let mut duplicate = cache
        .begin(owner, "process-1", op.named(), [1; 32], signed_in(SMALL), 2)
        .unwrap();
    assert!(duplicate.execute.is_none());
    cache.finish(first.execute.unwrap(), done("done"), 2);
    duplicate.outcome.changed().await.unwrap();
    assert_eq!(*duplicate.outcome.borrow(), Some("done"));
    let replay = cache
        .begin(owner, "process-1", op.named(), [1; 32], signed_in(SMALL), 3)
        .unwrap();
    assert!(replay.execute.is_none());
    assert_eq!(*replay.outcome.borrow(), Some("done"));
}

#[test]
fn an_id_cannot_change_payload_or_outlive_its_process_and_expiry() {
    let cache = operations();
    let op = operation();
    let owner = of("endpoint", "a");
    let _pending = cache
        .begin(owner, "process-1", op.named(), [1; 32], signed_in(SMALL), 1)
        .unwrap();
    assert!(matches!(
        cache.begin(owner, "process-1", op.named(), [2; 32], signed_in(SMALL), 1),
        Err(Refusal::Conflict)
    ));
    assert!(matches!(
        cache.begin(owner, "process-2", op.named(), [1; 32], signed_in(SMALL), 1),
        Err(Refusal::Restarted)
    ));
    assert!(matches!(
        cache.begin(
            owner,
            "process-1",
            op.named(),
            [1; 32],
            signed_in(SMALL),
            op.expires_at_ms
        ),
        Err(Refusal::Expired)
    ));
    assert!(
        cache
            .begin(
                of("another-endpoint", "a"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1
            )
            .unwrap()
            .execute
            .is_some()
    );
}

#[test]
fn admission_never_evicts_an_unexpired_invocation() {
    let cache = operations();
    let mut op = operation();
    let mut pending = Vec::new();
    // Seven users on seven devices at their shares, and eight more with
    // one each in the room kept for users holding nothing, fill the
    // pool between them.
    let per_owner = MAX_BYTES / OWNER_SHARE / MAX_OUTCOME;
    let owners: Vec<_> = (0..OWNER_SHARE - 1 + per_owner)
        .map(|i| (format!("endpoint-{i}"), format!("user-{i}")))
        .collect();
    for (n, (endpoint, user)) in owners.iter().enumerate() {
        let each = if n < OWNER_SHARE - 1 { per_owner } else { 1 };
        for i in 0..each {
            op.id = format!("{endpoint}-{i}");
            pending.push(
                cache
                    .begin(
                        of(endpoint, user),
                        "process-1",
                        op.named(),
                        [1; 32],
                        signed_in(MAX_OUTCOME),
                        1,
                    )
                    .unwrap(),
            );
        }
    }
    op.id = "overflow".into();
    assert!(matches!(
        cache.begin(
            of("endpoint-new", "user-new"),
            "process-1",
            op.named(),
            [1; 32],
            signed_in(SMALL),
            1
        ),
        Err(Refusal::Full)
    ));
    op.id = "endpoint-0-0".into();
    assert!(
        cache
            .begin(
                of("endpoint-0", "user-0"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(MAX_OUTCOME),
                1
            )
            .unwrap()
            .execute
            .is_none()
    );
    op.id = "fresh".into();
    op.expires_at_ms += WINDOW_MS;
    assert!(
        cache
            .begin(
                of("endpoint-new", "user-new"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                10_001
            )
            .unwrap()
            .execute
            .is_some()
    );
}

/// The pools are shared by every protocol (RFC-016 §3.7): an endpoint
/// that filled its share of one through one protocol has no room left in
/// it through another, though that one holds nothing of its own.
#[test]
fn two_protocols_count_against_one_endpoint_s_share() {
    let budgets = Budgets::default();
    let first = Operations::<&'static str>::new("first/1", budgets.clone());
    let second = Operations::<u32>::new("second/1", budgets.clone());
    let mut op = operation();
    let mut pending = Vec::new();
    for i in 0..budgets.share(Pool::SignIn).0 {
        op.id = format!("first-{i}");
        pending.push(
            first
                .begin(
                    at("peer"),
                    "process-1",
                    op.named(),
                    [1; 32],
                    sign_in(SMALL),
                    1,
                )
                .unwrap(),
        );
    }
    op.id = "second".into();
    assert_eq!(
        second
            .begin(
                at("peer"),
                "process-1",
                op.named(),
                [1; 32],
                sign_in(SMALL),
                1
            )
            .err(),
        Some(Refusal::Full),
        "the second protocol had a share of its own"
    );
}

/// An outcome goes with its charge, whichever protocol's call drops it: a
/// protocol that kept outcomes and then went idle holds none past their
/// expiry once another protocol's call has pruned the pool, so the pools'
/// limits bound the replies every protocol keeps.
#[test]
fn another_protocol_s_prune_frees_an_idle_protocol_s_outcomes() {
    let budgets = Budgets::default();
    let idle = Operations::<Arc<()>>::new("idle/1", budgets.clone());
    let busy = Operations::<u32>::new("busy/1", budgets.clone());
    let reply = Arc::new(());
    let mut op = operation();
    for i in 0..4 {
        op.id = format!("idle-{i}");
        let begun = idle
            .begin(
                at("peer"),
                "process-1",
                op.named(),
                [1; 32],
                signed_in(SMALL),
                1,
            )
            .unwrap();
        idle.finish(
            begun.execute.unwrap(),
            Completion {
                outcome: reply.clone(),
                accounted: SMALL,
                changed_nothing: false,
            },
            1,
        );
    }
    assert_eq!(Arc::strong_count(&reply), 5, "each outcome kept once");
    op.id = "busy".into();
    op.expires_at_ms += 10_000;
    busy.lookup(
        Pool::SignedIn,
        "peer",
        "process-1",
        op.named(),
        [1; 32],
        10_000,
    )
    .unwrap();
    assert_eq!(
        (Arc::strong_count(&reply), budgets.held(Pool::SignedIn)),
        (1, (0, 0)),
        "the idle protocol kept outcomes whose charges had gone"
    );
}
