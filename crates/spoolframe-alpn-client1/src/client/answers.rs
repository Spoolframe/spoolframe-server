//! client/1's answers to signed-in requests, one module per service
//! ([`super::classify::Service`]).

use super::*;

mod account;
mod catalog;
mod devices;
mod downloads;
mod federation;

use federation::follow_remote;
mod vod;

/// The answer to a request that reached the signed-in answers with none
/// there: the pre-auth requests (Hello, AuthMethods, the sign-ins,
/// pairing, RedeemPlayToken), and those this server does not know, are
/// answered before the session check. One added later and not answered
/// is refused, not a panic.
pub(super) fn not_answered_after_sign_in() -> Result<Reply, Error> {
    tracing::warn!("a request reached the signed-in answers with no answer there");
    Err(Error::Unsupported {
        request: "not answered after sign-in".into(),
    })
}
