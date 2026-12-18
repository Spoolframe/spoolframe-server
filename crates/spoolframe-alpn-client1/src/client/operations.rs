//! client/1's side of retry deduplication: what each request is to its
//! operation ([`class`]), and what each reply took and did
//! ([`completion`]). The pools' rules are the services' own
//! ([`crate::operations`]); this says how client/1's requests and replies
//! meet them.

use spoolframe_protocol::rpc::{OPERATION_WINDOW_MS, Operation, RpcReply};
use spoolframe_protocol::{Error, Reply, Request, Response};
use spoolframe_services::operations::{
    Budgets, Class, Completion, KEPT_BRIEFLY_MS, MAX_OUTCOME, OperationId, Operations, Refusal,
    WINDOW_MS,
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

impl super::classify::Reserve {
    /// The bytes it reserves.
    pub(crate) const fn bytes(self) -> usize {
        match self {
            Self::Small => SMALL_REPLY,
            Self::Ceremony => CEREMONY_REPLY,
            Self::Outcome => MAX_OUTCOME,
        }
    }
}

/// client/1's operations, counted against `budgets`.
pub(crate) fn new(budgets: Budgets) -> ClientOperations {
    Operations::new("spoolframe/client/1", budgets)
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

/// What `request` is to its operation.
pub(crate) fn class(request: &Request) -> Class {
    let class = super::classify::of(request);
    Class {
        pool: class.pool,
        reserve: class.reserve.bytes(),
        kept_ms: (class.keep == super::classify::Keep::Briefly).then_some(KEPT_BRIEFLY_MS),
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
        id: operation.id.as_str(),
        instance: operation.instance.as_str(),
        expires_at_ms: operation.expires_at_ms,
    }
}

#[cfg(test)]
mod tests;
