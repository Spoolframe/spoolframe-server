//! Sessions and the ways into them (RFC-016 §3.9): the sign-ins, invites
//! and pairing a device makes before it has a session ([`Stranger`]), and
//! what a signed-in person does with their account ([`Caller`]): who they
//! are, their PIN, passwords and passkeys, devices and sessions, another
//! device's sign-in, ties to a portable identity, leaving, an admin's
//! invites and a paired server's pairing, shares and grants.
//!
//! What stays the handler's: a session's authentication and the profile
//! locks (`Locks`; a service sees only [`Caller::unlocked`]), the
//! strangers' sign-in budget, the connection told it is signed in, and
//! who a connection acts as. A PIN is checked here; what it unlocks is
//! the handler's.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use iroh::EndpointId;
use spoolframe_catalog::CatalogError;

use crate::announce::{ServerName, Told};
use crate::auth::{LoginError, RECENT_SIGN_IN, SessionToken, UnlockError};
use crate::context::{Caller, Stranger};
use crate::passkeys::{CeremonyError, SignInError};
use crate::services::Services;
use crate::store::StoreError;
use crate::store::passkeys::PasskeyError;
use crate::store::sessions::{SessionBinding, SessionUser};

mod account;
mod approvals;
mod pairs;
mod strangers;
#[cfg(test)]
mod tests;

pub use approvals::{Offered, TieChallenge};
pub use strangers::{Awaited, DeviceSignInStarted};

/// Why a session's request, or a stranger's, was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// No session, or none that may ask this.
    #[error("unauthenticated")]
    Unauthenticated,
    /// What was offered proves no one.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The request is not one the server can act on; why, for the client.
    #[error("{0}")]
    Invalid(String),
    /// Nothing by that name for who asks; what was looked for.
    #[error("not found: {0}")]
    NotFound(String),
    /// What this server or this caller does not do; which, for the client.
    #[error("{0}")]
    Unsupported(String),
    /// Something the request needs cannot be had now; why, for the client.
    #[error("{0}")]
    Unavailable(String),
    /// Too soon, or too many: when to ask again.
    #[error("rate limited")]
    RateLimited(Duration),
    /// The request is not for a portable account (P7-06).
    #[error("not for portable users")]
    NotForPortableUsers,
    /// Only an admin may.
    #[error("an admin is required")]
    AdminRequired,
    /// The session's sign-in is too old for this (P3-03).
    #[error("a recent sign-in is required")]
    RecentSignInRequired,
    /// The account has no password to confirm.
    #[error("no password")]
    NoPassword,
    /// The last admin may not leave.
    #[error("the last admin")]
    LastAdmin,
    /// The portable identity is tied to another account (P7-04).
    #[error("portable identity tied elsewhere")]
    PortableIdTaken,
    /// No tie challenge begun, or it is over.
    #[error("tie challenge expired")]
    TieChallengeExpired,
    /// The device's sign-in was denied on another device.
    #[error("device sign-in denied")]
    DeviceSignInDenied,
    /// The device's sign-in ran out before it was approved.
    #[error("device sign-in expired")]
    DeviceSignInExpired,
    /// A PIN that did not pass.
    #[error(transparent)]
    Pin(UnlockError),
    /// A password that did not pass.
    #[error(transparent)]
    Login(LoginError),
    /// An app passkey that signed no one in.
    #[error(transparent)]
    SignIn(SignInError),
    /// An app passkey that was not kept.
    #[error(transparent)]
    Ceremony(CeremonyError),
    /// A passkey `id` not renamed or removed.
    #[error("passkey {id}: {error}")]
    Passkey { error: PasskeyError, id: String },
    /// An invite that made no account, or was no invite.
    #[error(transparent)]
    Redeem(crate::invites::RedeemError),
    /// A pairing request this server holds, refused (P7-08).
    #[error(transparent)]
    Relay(crate::pairing_relay::RelayError),
    /// An invite not made (PX-44).
    #[error(transparent)]
    CreateInvite(crate::invites::CreateError),
    /// A pair not made (P8-01).
    #[error(transparent)]
    Pair(crate::federation::PairError),
    /// A paired server's item given no hints (P8-04).
    #[error(transparent)]
    Assert(crate::federation::AssertError),
    /// Libraries not shared with a paired server (P8-03).
    #[error(transparent)]
    Share(crate::federation::ShareError),
    /// A paired server's item given no token (P8-07).
    #[error(transparent)]
    Proxy(crate::federation::ProxyError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Failed here, not refused: the cause, for the log.
    #[error("{0}")]
    Internal(String),
}

impl crate::traced::Outcome for SessionError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Unauthenticated => "unauthenticated",
            Self::InvalidCredentials => "invalid_credentials",
            Self::Invalid(_) => "invalid",
            Self::NotFound(_) => "not_found",
            Self::Unsupported(_) => "unsupported",
            Self::Unavailable(_) => "unavailable",
            Self::RateLimited(_) => "rate_limited",
            Self::NotForPortableUsers => "not_for_portable_users",
            Self::AdminRequired => "admin_required",
            Self::RecentSignInRequired => "recent_sign_in_required",
            Self::NoPassword => "no_password",
            Self::LastAdmin => "last_admin",
            Self::PortableIdTaken => "portable_id_taken",
            Self::TieChallengeExpired => "tie_challenge_expired",
            Self::DeviceSignInDenied => "device_sign_in_denied",
            Self::DeviceSignInExpired => "device_sign_in_expired",
            Self::Pin(_) => "pin",
            Self::Login(_) => "login",
            Self::SignIn(_) => "sign_in",
            Self::Ceremony(_) => "ceremony",
            Self::Passkey { .. } => "passkey",
            Self::Redeem(_) => "redeem",
            Self::Relay(_) => "relay",
            Self::CreateInvite(_) => "create_invite",
            Self::Pair(_) => "pair",
            Self::Assert(_) => "assert",
            Self::Share(_) => "share",
            Self::Proxy(_) => "proxy",
            Self::Catalog(_) => "catalog",
            Self::Store(_) => "store",
            Self::Internal(_) => "internal",
        }
    }
}

/// [`SessionError::Internal`], from what failed.
fn internal(e: impl std::fmt::Display) -> SessionError {
    SessionError::Internal(e.to_string())
}

/// A session not opened: [`SessionError::InvalidCredentials`] when what
/// the sign-in rested on went while it was checked (the account disabled,
/// a tie or a grant taken away), as the check itself refuses it.
fn not_opened(e: crate::store::sessions::NewSessionError) -> SessionError {
    match e {
        crate::store::sessions::NewSessionError::Withdrawn => SessionError::InvalidCredentials,
        crate::store::sessions::NewSessionError::Store(e) => internal(e),
    }
}

/// What the session service keeps beside [`Services`]: this server as a
/// device meets it (its endpoint id, name and addresses), and the
/// ceremonies begun on it and not yet finished. Every handler on the
/// endpoint shares one: a tie begun on one protocol finishes on another.
pub struct Desk {
    /// This server's endpoint id, which app passkey challenges, ties and
    /// portable sign-ins are made with (PX-10).
    pub id: EndpointId,
    /// What the server is called, as it is now (P3-10).
    pub name: ServerName,
    /// The addresses an invite's link names (PX-12).
    pub told: Told,
    /// Tie challenges begun and not yet answered (P7-04).
    ties: crate::ties::TieChallenges,
    /// Portable sign-ins begun and not yet finished (P7-06).
    portable_sign_ins: crate::portable::SignInNonces,
    /// Pairing requests held for root terminals with no camera (P7-08).
    pairing_relay: crate::pairing_relay::PairingRelay,
}

impl Desk {
    /// Nothing begun yet; ceremonies expire by `clock`, the store's.
    pub fn new(id: EndpointId, name: ServerName, told: Told, clock: &crate::clock::Clock) -> Self {
        Self {
            id,
            name,
            told,
            ties: crate::ties::TieChallenges::new(clock.clone()),
            portable_sign_ins: crate::portable::SignInNonces::new(clock.clone()),
            pairing_relay: crate::pairing_relay::PairingRelay::new(clock.clone()),
        }
    }
}

impl std::fmt::Debug for Desk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Desk")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// A sign-in done: the session the device is handed, which the handler
/// tells the connection of.
#[derive(Debug)]
pub struct SignedIn {
    pub token: SessionToken,
    pub remembered: bool,
    /// A one-time password opened it: only choosing a new one, or leaving.
    pub password_change_required: bool,
    /// A portable invite's (P7-05): access the identity had already.
    pub already_granted: bool,
    /// A portable user's own session (P7-06), no account's: its device's
    /// sign-ins stay on the strangers' budget.
    pub guest: bool,
}

impl SignedIn {
    /// An account's session, as most sign-ins open.
    fn account(token: SessionToken, remembered: bool) -> Self {
        Self {
            token,
            remembered,
            password_change_required: false,
            already_granted: false,
            guest: false,
        }
    }
}

/// Sessions and the ways into them, as the use cases serve them.
pub struct SessionService<'a> {
    services: &'a Services,
    desk: &'a Desk,
}

impl Services {
    /// Sessions and the ways into them, with what `desk` keeps of them.
    pub fn session<'a>(&'a self, desk: &'a Desk) -> SessionService<'a> {
        SessionService {
            services: self,
            desk,
        }
    }
}

/// `f`, the session service's `call`, in its span ([`crate::traced::call`],
/// which also boxes it).
fn traced<'a, T, F>(call: &'static str, f: F) -> impl Future<Output = Result<T, SessionError>> + 'a
where
    F: Future<Output = Result<T, SessionError>> + 'a,
{
    crate::traced::call("session", call, f)
}

impl SessionService<'_> {
    fn store(&self) -> &crate::store::Store {
        self.services.auth.store()
    }

    /// Federation (P8-01) for `request`, if it is on and was named
    /// (`federated`: a caller's [`Negotiated`](crate::context::Negotiated)
    /// or a stranger's); else `Unsupported`, saying which.
    fn federation(
        &self,
        federated: bool,
        request: &str,
    ) -> Result<&Arc<crate::federation::Federation>, SessionError> {
        self.services
            .federation
            .as_ref()
            .filter(|_| federated)
            .ok_or_else(|| {
                SessionError::Unsupported(format!(
                    "{request} without {}",
                    spoolframe_protocol::experimental::FEDERATION
                ))
            })
    }

    /// This server's endpoint id, as the ceremonies sign it.
    fn server(&self) -> &[u8; 32] {
        self.desk.id.as_bytes()
    }
}

/// The session's local account, for a request only an account here can
/// make; a portable user's session (P7-06) has none.
fn local(caller: &Caller) -> Result<&SessionUser, SessionError> {
    caller.who.local().ok_or(SessionError::NotForPortableUsers)
}

/// The session's local user, if an admin (PX-44).
fn admin(caller: &Caller) -> Result<&SessionUser, SessionError> {
    let user = local(caller)?;
    if user.role != spoolframe_types::Role::Admin {
        return Err(SessionError::AdminRequired);
    }
    Ok(user)
}

/// P3-03's rule for what adds or takes away a way to sign in: `user`'s
/// session proved who they are within [`RECENT_SIGN_IN`].
fn recently_signed_in(user: &SessionUser, now: i64) -> Result<(), SessionError> {
    let age = now - user.authenticated_at;
    if age > RECENT_SIGN_IN.as_secs() as i64 {
        return Err(SessionError::RecentSignInRequired);
    }
    Ok(())
}

/// The session's token hash: what ceremonies and the store know it by.
fn hashed(caller: &Caller) -> String {
    SessionToken::from(caller.session.expose().to_owned()).hash()
}

/// The session binding of `stranger`'s sign-in on its device, as its
/// client names it.
fn binding_of(stranger: &Stranger) -> SessionBinding {
    SessionBinding::Endpoint {
        endpoint_id: spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes()),
        device_name: stranger.client.device_name.clone(),
        platform: stranger.client.platform,
    }
}
