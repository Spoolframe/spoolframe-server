//! client/1's side of retry deduplication: what each request is to its
//! operation ([`class`]), and what each reply took and did
//! ([`completion`]). The pools' rules are the services' own
//! ([`crate::operations`]); this says how client/1's requests and replies
//! meet them.

use spoolframe_protocol::rpc::{OPERATION_WINDOW_MS, Operation, RpcReply};
use spoolframe_protocol::{Error, Reply, Request, Response};
use spoolframe_services::operations::{
    Budgets, Class, Completion, KEPT_BRIEFLY_MS, MAX_OUTCOME, OperationId, Operations, Pool,
    Refusal, WINDOW_MS,
};

/// client/1's operations: their outcome is the whole reply, playback
/// revision included.
pub(crate) type ClientOperations = Operations<RpcReply>;

/// The largest outcome kept is one frame.
const _: () = assert!(MAX_OUTCOME == spoolframe_protocol::codec::MAX_FRAME as usize);
/// An operation's window is the one client/1's clients are told.
const _: () = assert!(WINDOW_MS == OPERATION_WINDOW_MS);

/// What a reply that is `Done`, a session, a code or an error takes:
/// a few hundred bytes, with room for an error's message.
const SMALL_REPLY: usize = 16 << 10;

/// What a passkey ceremony's options take: a challenge, and the ids of
/// the user's credentials (about 100 bytes each).
const CEREMONY_REPLY: usize = 64 << 10;

/// client/1's operations, counted against `budgets`.
pub(crate) fn new(budgets: Budgets) -> ClientOperations {
    Operations::new("spoolframe/client/1", budgets)
}

/// How long `request`'s outcome is kept, if less than its pool's: a
/// progress report's is kept briefly. A player sends them all the time,
/// and a report held to its expiry counts against everything else its
/// user does; the next one says the same and more, and its sequence keeps
/// one from applying twice, so only a retry after a lost reply needs it.
fn kept_ms(request: &Request) -> Option<u64> {
    matches!(
        request,
        Request::UpdatePlaybackProgress { .. }
            | Request::UpdateWatchProgress { .. }
            | Request::SavePosition { .. }
    )
    .then_some(KEPT_BRIEFLY_MS)
}

/// Whether the `reply` to a request kept briefly left nothing that a retry
/// could not do again: a refusal or failure, or a device's wait still pending.
/// A retry after a lost reply is then answered by running it again, which
/// refuses, fails or waits again; a wrong password is counted again, which
/// errs on the safe side. Kept, such outcomes let strangers hold the
/// anonymous pool with requests that cost them nothing (finding 48).
fn changed_nothing(reply: &RpcReply) -> bool {
    matches!(
        reply.response,
        Response::Err(_) | Response::Ok(Reply::DeviceSignInPending)
    )
}

/// What the outcome of `request` may take, reserved while it runs.
/// Playback replies carry a plan and its tracks, and may be a whole frame.
fn reservation(request: &Request) -> usize {
    match request {
        Request::StartPlayback { .. }
        | Request::ChangeSubtitle { .. }
        | Request::ChangeAudio { .. }
        | Request::ChangeQuality { .. }
        | Request::SeekPlayback { .. } => MAX_OUTCOME,
        Request::BeginPasskeySignIn { .. }
        | Request::BeginPasskeyRegistration
        | Request::BeginInvitePasskey(_)
        | Request::BeginConfirmPasskey => CEREMONY_REPLY,
        _ => SMALL_REPLY,
    }
}

/// Whether `request` draws on the strangers' sign-in budget (PX-10; P6-01,
/// P7-05, P7-06, P7-08): the sign-ins a stranger makes, and the public
/// identity data and pairing codes guessed only at that rate. They are
/// also the anonymous sign-in pool's ([`pool`]); one list for both.
pub(crate) fn on_strangers_budget(request: &Request) -> bool {
    matches!(
        request,
        Request::LoginPassword(_)
            | Request::BeginPasskeySignIn { .. }
            | Request::FinishPasskeySignIn { .. }
            | Request::RedeemInvite(_)
            | Request::BeginInvitePasskey(_)
            | Request::RedeemInviteWithPasskey(_)
            | Request::LookupInvite(_)
            | Request::BeginPortableSignIn
            | Request::FinishPortableSignIn(_)
            | Request::RedeemPortableInvite(_)
            | Request::IdentityRecord { .. }
            | Request::IdentityRecordByHandle { .. }
            | Request::OfferPairing(_)
            | Request::FetchPairing { .. }
            | Request::AnswerPairing { .. }
            // P8-04: a play token, guessed only at that rate.
            | Request::RedeemPlayToken(_)
    )
}

/// The pool `request`'s operation is held in:
///
/// - sign-ins a stranger makes only with a token from the bucket all
///   strangers share ([`on_strangers_budget`]), which the bucket's rate
///   keeps from filling theirs, in [`Pool::SignIn`];
/// - requests that draw on no rate limit (`BeginDeviceSignIn`,
///   `AwaitDeviceSignIn`, `ResumeProfile`, `CollectPairing`), held by what
///   they wait on: a device's few pending sign-ins, each waited on once
///   at a time ([`spoolframe_session::device_sign_in::DeviceSignIns::wait`]),
///   and a trusted device's resume, in [`Pool::Device`];
/// - any other, made with a session, in [`Pool::SignedIn`].
fn pool(request: &Request) -> Pool {
    if on_strangers_budget(request) {
        return Pool::SignIn;
    }
    match request {
        Request::BeginDeviceSignIn { .. }
        | Request::AwaitDeviceSignIn { .. }
        | Request::ResumeProfile { .. }
        // P7-08: the offering device's own, polled, off the budget.
        | Request::CollectPairing { .. } => Pool::Device,
        _ => Pool::SignedIn,
    }
}

/// What `request` is to its operation.
pub(crate) fn class(request: &Request) -> Class {
    Class {
        pool: pool(request),
        reserve: reservation(request),
        kept_ms: kept_ms(request),
    }
}

/// The outcome `reply` makes: itself at its encoded size, or, over a
/// frame, `ReplyTooLarge` accounted as a small reply.
pub(crate) fn completion(reply: RpcReply) -> Completion<RpcReply> {
    let size =
        spoolframe_protocol::codec::encode_limited(&reply, MAX_OUTCOME).map(|bytes| bytes.len());
    let (outcome, accounted) = match size {
        Ok(size) if size <= MAX_OUTCOME => (reply, size),
        _ => (
            Response::Err(Error::ReplyTooLarge {
                bytes: size.unwrap_or(MAX_OUTCOME + 1) as u64,
            })
            .into(),
            SMALL_REPLY,
        ),
    };
    Completion {
        changed_nothing: changed_nothing(&outcome),
        outcome,
        accounted,
    }
}

/// The error client/1 answers `refusal` with.
pub(crate) fn refused(refusal: Refusal) -> Error {
    match refusal {
        Refusal::Conflict => Error::OperationConflict,
        Refusal::Restarted => Error::ServerRestarted,
        Refusal::Expired => Error::OperationExpired,
        Refusal::Invalid => Error::InvalidInput {
            message: "invalid operation ID or expiry".into(),
        },
        Refusal::Full => Error::RateLimited {
            retry_after_ms: 1000,
        },
    }
}

/// The operation `operation` names.
pub(crate) fn named(operation: &Operation) -> OperationId<'_> {
    OperationId {
        id: &operation.id,
        instance: &operation.instance,
        expires_at_ms: operation.expires_at_ms,
    }
}

#[cfg(test)]
mod tests;
