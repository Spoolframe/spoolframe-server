//! What a device asks before it has a session: the sign-ins, invites,
//! portable identities' records, pairing through this server, and a
//! paired server's play token. Each is a [`Stranger`]'s; the strangers'
//! sign-in budget is drawn by the handler before any of these.

use std::time::Duration;

use spoolframe_protocol::federation::{PlayTokenRedeemed, RedeemPlayToken};
use spoolframe_protocol::pairing::{PairingAnswer, PairingOffer, RelayCode};
use spoolframe_protocol::portable::{IdentityRecord, PortableIdentityState, UserDeviceCredential};
use spoolframe_protocol::{
    BeginInvitePasskey, FinishPasskeySignIn, InviteLookupOutcome, LoginPassword, LookupInvite,
    PasskeyRegistrationBegun, PasskeySignInBegun, PortableSignIn, PortableUserId, RedeemInvite,
    RedeemInviteWithPasskey, RedeemPortableInvite, SessionId, TrustedProfile,
};

use super::{SessionError, SessionService, SignedIn, binding_of, internal, not_opened, traced};
use crate::auth::Approval;
use crate::context::Stranger;
use crate::device_sign_in::{self, Outcome, Waiting};
use crate::passkeys::PasskeySignedIn;
use crate::store::sessions::SignedInWith;

/// A device sign-in begun (P3-07): what the device shows while it waits.
#[derive(Debug)]
pub struct DeviceSignInStarted {
    /// Where a browser approves it, when the server has a web UI's origin.
    pub web_url: Option<String>,
    /// What the device waits on.
    pub request: String,
    /// What the approver types.
    pub code: String,
    pub expires_in: Duration,
}

/// A device sign-in waited on.
#[derive(Debug)]
pub enum Awaited {
    /// Approved: the device's session.
    SignedIn(SignedIn),
    /// Not decided yet: ask again.
    Pending,
}

impl SessionService<'_> {
    /// A password login from `stranger`'s endpoint. The session is bound
    /// to that endpoint (P1-12 checks it on every request), and the
    /// endpoint is the source the failure limit counts.
    pub async fn login_password(
        &self,
        stranger: &Stranger,
        login: &LoginPassword,
    ) -> Result<SignedIn, SessionError> {
        traced("login_password", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let done = self
                .services
                .auth
                .login_password(
                    &login.username,
                    &login.password,
                    binding_of(stranger),
                    Some(&endpoint_id.to_string()),
                    login.remember,
                )
                .await
                .map_err(SessionError::Login)?;
            tracing::info!(
                endpoint = %endpoint_id,
                user = ?done.user,
                remembered = done.remembered,
                password_change_required = done.password_change_required,
                "logged in"
            );
            Ok(SignedIn {
                password_change_required: done.password_change_required,
                ..SignedIn::account(done.token, done.remembered)
            })
        })
        .await
    }

    /// Begin a device sign-in (P3-07) another device approves.
    pub async fn begin_device_sign_in(
        &self,
        stranger: &Stranger,
        remember: bool,
    ) -> Result<DeviceSignInStarted, SessionError> {
        traced("begin_device_sign_in", async move {
            let auth = &self.services.auth;
            let started = auth.sign_ins().begin(Waiting {
                endpoint: spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes()),
                device_name: stranger.client.device_name.clone(),
                client_name: stranger.client.client_name.clone(),
                platform: stranger.client.platform,
                requested_at: auth.store().now(),
                remember,
                // P6-03: the device's address, of the path as the
                // planner reads it; none through a relay.
                address: stranger.address,
            });
            let started = started
                .map_err(internal)?
                .ok_or(SessionError::RateLimited(device_sign_in::LIFETIME))?;
            Ok(DeviceSignInStarted {
                web_url: self.services.public_url.as_deref().map(|origin| {
                    spoolframe_protocol::device_sign_in::web_link(origin, &started.code)
                }),
                request: started.request,
                code: started.code,
                expires_in: started.expires_in,
            })
        })
        .await
    }

    /// Wait on `stranger`'s device sign-in `request`: approved, still
    /// pending, denied or run out.
    pub async fn await_device_sign_in(
        &self,
        stranger: &Stranger,
        request: &str,
    ) -> Result<Awaited, SessionError> {
        traced("await_device_sign_in", async move {
            let auth = &self.services.auth;
            let endpoint =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let outcome = auth
                .sign_ins()
                .wait(request, &endpoint, device_sign_in::AWAIT)
                .await;
            // A phone's offer is redeemed first, made now as its
            // approval; the wait after finds it decided.
            let offered = matches!(outcome, Outcome::Offered(_));
            let outcome = match outcome {
                Outcome::Offered(redeeming) => match auth.redeem_offer(&redeeming).await {
                    Ok(Approval::SignedIn) => {
                        auth.sign_ins()
                            .wait(request, &endpoint, device_sign_in::AWAIT)
                            .await
                    }
                    Ok(Approval::Expired) => Outcome::Expired,
                    Err(e) => return Err(internal(e)),
                },
                outcome => outcome,
            };
            match outcome {
                Outcome::Approved(handover) => {
                    tracing::info!(
                        %endpoint,
                        remembered = handover.remembered,
                        offered,
                        "device signed in by approval"
                    );
                    Ok(Awaited::SignedIn(SignedIn::account(
                        handover.token,
                        handover.remembered,
                    )))
                }
                // Another wait of this device's took the offer.
                Outcome::Offered(_) | Outcome::Pending => Ok(Awaited::Pending),
                Outcome::Denied => Err(SessionError::DeviceSignInDenied),
                Outcome::Expired => Err(SessionError::DeviceSignInExpired),
            }
        })
        .await
    }

    /// Begin a sign-in with an app passkey (P3-19), of `username`'s
    /// passkeys when named.
    pub async fn begin_passkey_sign_in(
        &self,
        stranger: &Stranger,
        username: Option<&str>,
    ) -> Result<PasskeySignInBegun, SessionError> {
        traced("begin_passkey_sign_in", async move {
            // Held per endpoint, and endpoints are free: strangers'
            // beginnings share their sign-in budget (PX-10), drawn before.
            self.services
                .app_passkeys
                .begin_sign_in(
                    self.store(),
                    self.server(),
                    &stranger.device.to_string(),
                    username,
                )
                .await
                .map_err(SessionError::SignIn)
        })
        .await
    }

    /// A sign-in with an app passkey (P3-19) from `stranger`'s endpoint: a
    /// session bound to it, as [`Self::login_password`] opens.
    pub async fn finish_passkey_sign_in(
        &self,
        stranger: &Stranger,
        signed: &FinishPasskeySignIn,
        remember: bool,
    ) -> Result<SignedIn, SessionError> {
        traced("finish_passkey_sign_in", async move {
            user_handle_given(signed)?;
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let auth = &self.services.auth;
            let binding = binding_of(stranger);
            // The session is opened with the passkey's use, in one
            // transaction: a passkey removed, or a user disabled, while
            // it was checked leaves none.
            let PasskeySignedIn { user, token } = self
                .services
                .app_passkeys
                .finish_sign_in(auth, &endpoint_id.to_string(), signed, &binding)
                .await
                .map_err(SessionError::SignIn)?;
            let remembered = auth
                .remembered(&token, &binding, user.id, remember)
                .await
                .map_err(internal)?;
            tracing::info!(
                endpoint = %endpoint_id,
                user = %user.id,
                remembered,
                "logged in with an app passkey"
            );
            Ok(SignedIn::account(token, remembered))
        })
        .await
    }

    /// The profiles `stranger`'s device is trusted for (P4-01): the
    /// device's key is the proof, and nothing is guessed.
    pub async fn trusted_profiles(
        &self,
        stranger: &Stranger,
    ) -> Result<Vec<TrustedProfile>, SessionError> {
        traced("trusted_profiles", async move {
            let profiles = self
                .services
                .auth
                .trusted_profiles(&spoolframe_protocol::EndpointKey::from_bytes(
                    *stranger.device.as_bytes(),
                ))
                .await
                .map_err(internal)?;
            Ok(profiles
                .into_iter()
                .map(|p| TrustedProfile {
                    user_id: format!("local:{}", p.user).into(),
                    username: p.username,
                    display_name: p.display_name,
                    pin_required: p.pin_required,
                    pin_digits: p.pin_digits,
                    auto_login: p.auto_login,
                })
                .collect())
        })
        .await
    }

    /// A trusted device's resume of `user_id` (P4-01): a session bound to
    /// `stranger`'s endpoint, as a sign-in opens, or `Unauthenticated` for
    /// every reason it is not trusted for them.
    pub async fn resume_profile(
        &self,
        stranger: &Stranger,
        user_id: &str,
    ) -> Result<SignedIn, SessionError> {
        traced("resume_profile", async move {
            let endpoint_id = spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let Some(user) = user_id
                .strip_prefix("local:")
                .and_then(|id| id.parse::<crate::store::users::LocalUserId>().ok())
            else {
                return Err(SessionError::Unauthenticated);
            };
            match self.services.auth.resume(user, &binding_of(stranger)).await {
                Ok(Some(token)) => {
                    tracing::info!(endpoint = %endpoint_id, user = %user, "resumed on a trusted device");
                    Ok(SignedIn::account(token, true))
                }
                Ok(None) => {
                    tracing::info!(endpoint = %endpoint_id, user = %user, "a resume was refused");
                    Err(SessionError::Unauthenticated)
                }
                Err(e) => Err(internal(e)),
            }
        })
        .await
    }

    /// Begin a portable sign-in (P7-06): the nonce `stranger`'s device key
    /// signs over, and how long it is good for.
    pub async fn begin_portable_sign_in(
        &self,
        stranger: &Stranger,
    ) -> Result<([u8; 32], Duration), SessionError> {
        traced("begin_portable_sign_in", async move {
            let lifetime = crate::portable::SIGN_IN_NONCE_LIFETIME;
            match self
                .desk
                .portable_sign_ins
                .begin(&stranger.device.to_string())
            {
                Ok(Some(nonce)) => Ok((nonce, lifetime)),
                Ok(None) => Err(SessionError::RateLimited(lifetime)),
                Err(e) => Err(internal(e)),
            }
        })
        .await
    }

    /// A sign-in with a portable user's device credential (P7-06, §58)
    /// from `stranger`'s endpoint: the credential and its device's proof
    /// over the nonce this endpoint began, then the session
    /// [`Self::open_portable`] resolves.
    ///
    /// Counted as a wrong guess before anything is checked, and taken back
    /// only once a session is open (A-13): no grant here is as wrong as a
    /// forged credential. Every refusal is `InvalidCredentials`; why is
    /// logged here.
    pub async fn finish_portable_sign_in(
        &self,
        stranger: &Stranger,
        sign_in: &PortableSignIn,
    ) -> Result<SignedIn, SessionError> {
        traced("finish_portable_sign_in", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let auth = &self.services.auth;
            let guess = self.portable_guess(&endpoint_id.to_string())?;
            let credential = self
                .check_portable(&endpoint_id.to_string(), sign_in)
                .await?;
            // Kept only for someone this server knows: a stranger's states
            // would fill its disk.
            if self.known_here(credential.user).await? {
                self.keep_states(&credential, &sign_in.states).await?;
            }
            let signed = self.open_portable(stranger, &credential).await?;
            auth.guessed_right(guess);
            Ok(signed)
        })
        .await
    }

    /// Redeem a `portable-account` invite (P7-05) as the portable user
    /// its sign-in proves, then sign them in as
    /// [`Self::finish_portable_sign_in`] does. The credential is checked
    /// first, and counted as a wrong guess until it holds; the code is
    /// counted as `RedeemInvite` counts it. An identity tied to an account
    /// here needs no grant: it signs in as the account, and the invite
    /// keeps its use.
    pub async fn redeem_portable_invite(
        &self,
        stranger: &Stranger,
        redeem: &RedeemPortableInvite,
    ) -> Result<SignedIn, SessionError> {
        traced("redeem_portable_invite", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let auth = &self.services.auth;
            let guess = self.portable_guess(&endpoint_id.to_string())?;
            let credential = self
                .check_portable(&endpoint_id.to_string(), &redeem.sign_in)
                .await?;
            let user = credential.user;
            // The credential held: whatever the code makes of it, it was no
            // guess at one.
            auth.guessed_right(guess);
            let tied = self.store().tied_account(user).await?.is_some();
            // Access it had already: tied to an account, or granted before.
            let mut already_granted = tied;
            if !tied {
                let redeemed = crate::invites::redeem_portable(
                    auth,
                    &endpoint_id.to_string(),
                    &redeem.code,
                    user,
                    redeem.sign_in.display_name.as_deref(),
                )
                .await
                .map_err(SessionError::Redeem)?;
                tracing::info!(
                    endpoint = %endpoint_id,
                    portable = %user.fingerprint(),
                    granted = matches!(redeemed, crate::store::invites::PortableRedeemed::Granted),
                    "a portable identity redeemed an invite"
                );
                already_granted = matches!(
                    redeemed,
                    crate::store::invites::PortableRedeemed::AlreadyGranted
                );
            }
            // Known here now: its states are worth keeping.
            self.keep_states(&credential, &redeem.sign_in.states)
                .await?;
            let signed = self.open_portable(stranger, &credential).await?;
            Ok(SignedIn {
                already_granted,
                ..signed
            })
        })
        .await
    }

    /// A portable sign-in's guess, on its endpoint's own failure count: a
    /// sign-in and an invite redemption share it.
    fn portable_guess(&self, endpoint_id: &str) -> Result<crate::auth::Guess, SessionError> {
        self.services
            .auth
            .guess(
                format!("portable@{endpoint_id}"),
                Some(endpoint_id.to_owned()),
            )
            .map_err(SessionError::RateLimited)
    }

    /// The credential `sign_in` proves from `endpoint_id`, with the nonce
    /// that endpoint began, used up whatever follows. Its own signature
    /// and dates first; then the device's proof; then whether any state
    /// it carries (its identity's, verified, held in memory only) or any
    /// seen here revokes its key. Nothing is written: [`Self::keep_states`]
    /// keeps the states once the identity is known here.
    async fn check_portable(
        &self,
        endpoint_id: &str,
        sign_in: &PortableSignIn,
    ) -> Result<UserDeviceCredential, SessionError> {
        let credential = &sign_in.credential;
        let refused = |why: &dyn std::fmt::Display| {
            tracing::debug!(
                endpoint = %endpoint_id,
                portable = %credential.user.fingerprint(),
                %why,
                "a portable sign-in did not hold"
            );
            SessionError::InvalidCredentials
        };
        let Some(nonce) = self.desk.portable_sign_ins.take(endpoint_id) else {
            return Err(refused(&"no sign-in begun, or it is over"));
        };
        if sign_in.states.len() > spoolframe_protocol::messages::MAX_SIGN_IN_STATES {
            return Err(refused(&"too many identity states"));
        }
        let now = self.store().clock().unix_secs();
        credential.verify(now).map_err(|e| refused(&e))?;
        for state in &sign_in.states {
            if state.user != credential.user {
                return Err(refused(&"an identity state of another identity"));
            }
            state.verify().map_err(|e| refused(&e))?;
            let revokes = state.revoked.iter().any(|entry| {
                entry.key == credential.device_key
                    && !spoolframe_protocol::portable::revocation_lapsed(entry.revoked_at, now)
            });
            if revokes {
                return Err(refused(&"a state it carries revokes its key"));
            }
        }
        match crate::portable::check_presentation(
            self.store(),
            credential,
            &sign_in.states,
            &spoolframe_protocol::EndpointKey::from_bytes(*self.server()),
            &nonce,
            &sign_in.proof,
            now,
        )
        .await
        {
            Ok(_) => Ok(credential.clone()),
            Err(crate::portable::PresentationError::Store(e)) => Err(e.into()),
            Err(e) => Err(refused(&e)),
        }
    }

    /// What this server keeps of `user` (P7-08): its genesis and newest
    /// state, for a device recovering it. Only an identity known here has
    /// one kept; any other is `NotFound`, the same whether or not a stray
    /// row exists.
    pub async fn identity_record(
        &self,
        user: PortableUserId,
    ) -> Result<IdentityRecord, SessionError> {
        traced("identity_record", self.identity_record_of(user)).await
    }

    async fn identity_record_of(
        &self,
        user: PortableUserId,
    ) -> Result<IdentityRecord, SessionError> {
        if !self.known_here(user).await? {
            return Err(SessionError::NotFound("portable identity".into()));
        }
        let store = self.store();
        Ok(IdentityRecord {
            user,
            genesis: store.identity_genesis(user).await?,
            state: store.identity_state(user).await?,
        })
    }

    /// What this server keeps of the identity whose genesis handle is
    /// `handle` (P7-08), as [`Self::identity_record`]: the handle a
    /// security key gives back, for a fresh install with nothing else. A
    /// genesis kept here with that handle names the identity; else, for a
    /// key added to a phrase identity, the handle is the identity's id
    /// (a phrase identity keeps no genesis here). Either way only an
    /// identity known here answers, and a miss is `NotFound`.
    pub async fn identity_record_by_handle(
        &self,
        handle: &[u8; spoolframe_protocol::portable::HANDLE_LEN],
    ) -> Result<IdentityRecord, SessionError> {
        traced("identity_record_by_handle", async move {
            let store = self.store();
            let user = match store.identity_by_handle(handle).await? {
                Some(user) => user,
                None => {
                    let user = PortableUserId::from_bytes(*handle)
                        .map_err(|e| SessionError::Invalid(e.to_string()))?;
                    if store.identity_genesis(user).await?.is_some() {
                        // A key identity whose id happens to be this
                        // handle: not the identity the handle names.
                        return Err(SessionError::NotFound("portable identity".into()));
                    }
                    user
                }
            };
            self.identity_record_of(user).await
        })
        .await
    }

    /// Whether `user` is someone this server knows: tied to an account
    /// here, or with a live grant.
    async fn known_here(&self, user: PortableUserId) -> Result<bool, SessionError> {
        let store = self.store();
        Ok(store.tied_account(user).await?.is_some() || store.grant_of(user).await?.is_some())
    }

    /// Take in `states`, already checked by [`Self::check_portable`]: a
    /// revocation one brings ends the sessions of the key it names (§48).
    async fn keep_states(
        &self,
        credential: &UserDeviceCredential,
        states: &[PortableIdentityState],
    ) -> Result<(), SessionError> {
        let store = self.store();
        let now = store.clock().unix_secs();
        // The genesis first (P7-08): a key identity's states are checked
        // against its roots.
        if let Some(genesis) = credential.genesis.as_deref() {
            match store.accept_genesis(genesis, now).await {
                Ok(_) => {}
                Err(crate::store::portable::IdentityStateError::Store(e)) => {
                    return Err(e.into());
                }
                Err(e) => tracing::debug!(error = %e, "a genesis not kept"),
            }
        }
        for state in states {
            match store.accept_identity_state(state, now).await {
                Ok(_) => {}
                Err(crate::store::portable::IdentityStateError::Store(e)) => {
                    return Err(e.into());
                }
                // Checked before: only a revision past the database's
                // range gets here, and the sign-in stands without it.
                Err(e) => tracing::debug!(error = %e, "an identity state not kept"),
            }
        }
        Ok(())
    }

    /// A session for the portable user `credential` names on `stranger`'s
    /// endpoint, local-first (§58): the account tied to them here if there
    /// is one (and it is not disabled), else their own if they have a live
    /// grant here, else `InvalidCredentials`. Either ends when the
    /// credential does, or its key is revoked; the account's counts as
    /// signed in long ago.
    async fn open_portable(
        &self,
        stranger: &Stranger,
        credential: &UserDeviceCredential,
    ) -> Result<SignedIn, SessionError> {
        let endpoint_id = spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
        let store = self.store();
        let auth = &self.services.auth;
        let user = credential.user;
        let binding_of_credential = crate::store::grants::CredentialBinding::of(credential);
        let local = store.tied_account(user).await?;
        let token = if let Some(local) = local {
            let account = store.user_by_id(local).await.map_err(internal)?;
            if account.is_none_or(|a| a.disabled_at.is_some()) {
                tracing::debug!(
                    endpoint = %endpoint_id,
                    portable = %user.fingerprint(),
                    "a portable sign-in for a disabled account"
                );
                return Err(SessionError::InvalidCredentials);
            }
            let token = auth
                .open_credential_session(local, &binding_of(stranger), &binding_of_credential)
                .await
                .map_err(not_opened)?;
            tracing::info!(
                endpoint = %endpoint_id,
                user = %local,
                portable = %user.fingerprint(),
                "logged in with a tied portable credential"
            );
            // P7-09: the tie's last use, which the account's list of ties
            // shows. The session stands without it.
            if let Err(e) = store.tie_used(local, user).await {
                tracing::warn!(error = %e, "a tie's last use not kept");
            }
            token
        } else if store.grant_of(user).await?.is_some() {
            let token = auth
                .open_portable_session(
                    &binding_of_credential,
                    &endpoint_id,
                    stranger.client.device_name.as_deref(),
                    stranger.client.platform,
                )
                .await
                .map_err(not_opened)?;
            tracing::info!(
                endpoint = %endpoint_id,
                portable = %user.fingerprint(),
                "a portable user signed in"
            );
            token
        } else {
            tracing::debug!(
                endpoint = %endpoint_id,
                portable = %user.fingerprint(),
                "a portable sign-in with neither a tie nor a grant here"
            );
            return Err(SessionError::InvalidCredentials);
        };
        Ok(SignedIn {
            guest: local.is_none(),
            ..SignedIn::account(token, false)
        })
    }

    /// Hold `offer` (P7-08) for a root terminal to fetch by its code.
    pub async fn offer_pairing(
        &self,
        stranger: &Stranger,
        offer: PairingOffer,
    ) -> Result<(), SessionError> {
        traced("offer_pairing", async move {
            self.desk
                .pairing_relay
                .offer(&stranger.device.to_string(), offer)
                .map_err(SessionError::Relay)
        })
        .await
    }

    /// The pairing request held under `code`.
    pub async fn fetch_pairing(&self, code: &RelayCode) -> Result<PairingOffer, SessionError> {
        traced("fetch_pairing", async move {
            self.desk
                .pairing_relay
                .fetch(code)
                .map_err(SessionError::Relay)
        })
        .await
    }

    /// The root terminal's `answer` to the request under `code`.
    pub async fn answer_pairing(
        &self,
        code: &RelayCode,
        answer: PairingAnswer,
    ) -> Result<(), SessionError> {
        traced("answer_pairing", async move {
            self.desk
                .pairing_relay
                .answer(code, answer)
                .map_err(SessionError::Relay)
        })
        .await
    }

    /// The answer to `stranger`'s request under `code`, if one came.
    pub async fn collect_pairing(
        &self,
        stranger: &Stranger,
        code: &RelayCode,
    ) -> Result<Option<PairingAnswer>, SessionError> {
        traced("collect_pairing", async move {
            self.desk
                .pairing_relay
                .collect(&stranger.device.to_string(), code)
                .map_err(SessionError::Relay)
        })
        .await
    }

    /// Make an account with an invite (P6-01) from `stranger`'s endpoint,
    /// and a session bound to it, as [`Self::login_password`] opens: the
    /// endpoint is also what its wrong codes are counted as.
    pub async fn redeem_invite(
        &self,
        stranger: &Stranger,
        redeem: &RedeemInvite,
    ) -> Result<SignedIn, SessionError> {
        traced("redeem_invite", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let auth = &self.services.auth;
            let (user, role) = crate::invites::redeem(auth, &endpoint_id.to_string(), redeem)
                .await
                .map_err(SessionError::Redeem)?;
            let token = auth
                // The redemption chose the account's password.
                .open_session(user, &binding_of(stranger), Some(SignedInWith::Password))
                .await
                .map_err(not_opened)?;
            tracing::info!(
                endpoint = %endpoint_id,
                %user,
                %role,
                "an account was made with an invite"
            );
            Ok(SignedIn::account(token, false))
        })
        .await
    }

    /// Begin making an account with an invite and an app passkey
    /// (feature `spoolframe:october-2026`) on `stranger`'s endpoint: the
    /// code and username checked as a redemption checks them, then the
    /// ceremony.
    pub async fn begin_invite_passkey(
        &self,
        stranger: &Stranger,
        begin: &BeginInvitePasskey,
    ) -> Result<PasskeyRegistrationBegun, SessionError> {
        traced("begin_invite_passkey", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let (hash, username) = crate::invites::begin_with_passkey(
                &self.services.auth,
                &endpoint_id.to_string(),
                begin,
            )
            .await
            .map_err(SessionError::Redeem)?;
            self.services
                .app_passkeys
                .begin_invite_registration(
                    self.server(),
                    &endpoint_id.to_string(),
                    hash,
                    username,
                    begin.display_name.clone(),
                    &self.desk.name.get(),
                )
                .map_err(SessionError::SignIn)
        })
        .await
    }

    /// Make the account `stranger`'s endpoint began with an invite and a
    /// passkey, and sign it in: a session bound to the endpoint, as
    /// [`Self::redeem_invite`] opens. The invite is checked again first,
    /// so one revoked, expired or used up meanwhile says so.
    pub async fn redeem_invite_with_passkey(
        &self,
        stranger: &Stranger,
        redeem: &RedeemInviteWithPasskey,
    ) -> Result<SignedIn, SessionError> {
        traced("redeem_invite_with_passkey", async move {
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let auth = &self.services.auth;
            let hash = crate::invites::usable_code(
                auth,
                &endpoint_id.to_string(),
                &redeem.code,
                crate::store::invites::InviteKind::CreateUser,
            )
            .await
            .map_err(SessionError::Redeem)?;
            let made = self
                .services
                .app_passkeys
                .finish_invite_registration(&endpoint_id.to_string(), &hash, &redeem.finish)
                .map_err(SessionError::Ceremony)?;
            let (user, role) = crate::invites::redeem_with_passkey(auth.store(), &made)
                .await
                .map_err(SessionError::Redeem)?;
            let binding = binding_of(stranger);
            let token = auth
                .open_session(user, &binding, Some(SignedInWith::Passkey))
                .await
                .map_err(not_opened)?;
            let remembered = auth
                .remembered(&token, &binding, user, redeem.remember)
                .await
                .map_err(internal)?;
            tracing::info!(
                endpoint = %endpoint_id,
                %user,
                %role,
                remembered,
                "an account was made with an invite and an app passkey"
            );
            Ok(SignedIn::account(token, remembered))
        })
        .await
    }

    /// What invite code `lookup` is, from `stranger`'s endpoint: the
    /// endpoint its wrong codes are counted as, with its redemptions'.
    pub async fn look_up_invite(
        &self,
        stranger: &Stranger,
        lookup: &LookupInvite,
    ) -> Result<InviteLookupOutcome, SessionError> {
        traced("look_up_invite", async move {
            let found = crate::invites::look_up(
                &self.services.auth,
                &stranger.device.to_string(),
                &lookup.code,
            )
            .await
            .map_err(SessionError::Redeem)?;
            let key = spoolframe_protocol::fingerprint::fingerprint(self.server());
            Ok(lookup_outcome(found, key))
        })
        .await
    }

    /// Redeem a paired server's play token from `stranger`'s endpoint
    /// (P8-04): a session for its one item. A wrong token is counted as a
    /// stranger's wrong guess, by endpoint, beside the strangers' budget it
    /// was drawn from; every failure is told as `Unauthenticated`.
    pub async fn redeem_play_token(
        &self,
        stranger: &Stranger,
        redeem: &RedeemPlayToken,
    ) -> Result<PlayTokenRedeemed, SessionError> {
        traced("redeem_play_token", async move {
            let federation = self.federation(stranger.federated, "redeem_play_token")?;
            let auth = &self.services.auth;
            let endpoint_id =
                spoolframe_protocol::EndpointKey::from_bytes(*stranger.device.as_bytes());
            let guess = auth
                .guess(
                    format!("play-token@{endpoint_id}"),
                    Some(endpoint_id.clone().to_string()),
                )
                .map_err(SessionError::RateLimited)?;
            match federation
                .redeem_play_token(&redeem.token, &endpoint_id)
                .await
            {
                Ok((session, user)) => {
                    auth.guessed_right(guess);
                    Ok(PlayTokenRedeemed {
                        session: SessionId::from(session.expose()),
                        item: user.item,
                        scope: user.scope,
                    })
                }
                Err(crate::federation::PlayTokenError::Invalid) => {
                    Err(SessionError::Unauthenticated)
                }
                // The token is the endpoint's own, and works when it can.
                Err(crate::federation::PlayTokenError::Unavailable) => {
                    auth.guessed_right(guess);
                    Err(SessionError::Unavailable(
                        "the item cannot be looked up now".into(),
                    ))
                }
                Err(crate::federation::PlayTokenError::Busy) => {
                    auth.guessed_right(guess);
                    Err(SessionError::Unavailable(
                        "as many of the paired server's plays are open as may be".into(),
                    ))
                }
                Err(crate::federation::PlayTokenError::Store(e)) => Err(e.into()),
            }
        })
        .await
    }
}

/// `Invalid` for a user handle of no bytes: no handle is `None` (P3-19),
/// and the SDK sends it so. Refused before the ceremony, so it uses up no
/// challenge and counts as no failed sign-in: it is a client's bug, not a
/// guess.
pub(super) fn user_handle_given(signed: &FinishPasskeySignIn) -> Result<(), SessionError> {
    if signed.user_handle.as_ref().is_some_and(Vec::is_empty) {
        return Err(SessionError::Invalid(
            "a passkey with no user handle sends none, not empty bytes".into(),
        ));
    }
    Ok(())
}

/// What a lookup found, for the client; a `federation` invite's with
/// `fingerprint`, this server's key's (P8-01).
fn lookup_outcome(
    found: crate::store::invites::InviteLookup,
    fingerprint: String,
) -> InviteLookupOutcome {
    use crate::store::invites::InviteLookup as Found;
    match found {
        Found::NoMatch => InviteLookupOutcome::NoMatch,
        Found::Revoked => InviteLookupOutcome::Revoked,
        Found::Expired { at } => InviteLookupOutcome::Expired { at },
        Found::Exhausted => InviteLookupOutcome::Used,
        Found::Usable {
            kind,
            role,
            expires_at,
            inviter,
        } => InviteLookupOutcome::Valid {
            kind: kind.into(),
            role,
            expires_at,
            inviter,
            fingerprint: kind.pairs_server().then_some(fingerprint),
        },
    }
}
