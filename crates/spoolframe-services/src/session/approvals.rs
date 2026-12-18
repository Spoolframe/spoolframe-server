//! What a signed-in person approves for another way in: another device's
//! sign-in by its code or by an offer (P3-07), and a tie to a portable
//! identity (P7-04). Each needs a recent sign-in where it adds a way in.

use std::time::Duration;

use iroh::EndpointId;
use spoolframe_protocol::{DeviceSignInRequest, PortableUserId, TieProof};
use spoolframe_types::Platform;

use super::{SessionError, SessionService, hashed, internal, local, recently_signed_in, traced};
use crate::auth::{Approval, Guess};
use crate::context::Caller;
use crate::device_sign_in::{self, ClaimError, Grant, Waiting};
use crate::store::sessions::SessionUser;

/// A tie challenge begun (P7-04): the nonce to sign, and how long it is
/// good for.
#[derive(Debug)]
pub struct TieChallenge {
    pub nonce: [u8; 32],
    /// This server's endpoint id, which the proof names.
    pub server: [u8; 32],
    pub lasts: Duration,
}

/// A device sign-in offered (P3-07, phone sign-in): what the TV redeems.
#[derive(Debug)]
pub struct Offered {
    pub request: String,
    pub expires_in: Duration,
}

impl SessionService<'_> {
    /// The device sign-in waiting under `code`, as its approver is shown it.
    pub async fn look_up_device_sign_in(
        &self,
        caller: &Caller,
        code: &str,
    ) -> Result<DeviceSignInRequest, SessionError> {
        traced("look_up_device_sign_in", async move {
            let user = local(caller)?;
            let auth = &self.services.auth;
            let (code, guess) = self.sign_in_code(caller, user, code)?;
            let waiting = auth.sign_ins().lookup(&code);
            if waiting.is_some() {
                auth.guessed_right(guess);
            }
            match waiting {
                Some(waiting) => Ok(DeviceSignInRequest {
                    device_name: waiting.device_name,
                    client_name: waiting.client_name,
                    platform: waiting.platform,
                    requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(
                        waiting.requested_at,
                    ),
                    remember: waiting.remember,
                    requested_from: waiting.address.map(device_sign_in::device_address),
                }),
                None => Err(wrong_sign_in_code()),
            }
        })
        .await
    }

    /// Approve the device sign-in waiting under `code` as `caller`.
    pub async fn approve_device_sign_in(
        &self,
        caller: &Caller,
        code: &str,
        remember: bool,
    ) -> Result<(), SessionError> {
        traced("approve_device_sign_in", async move {
            let user = local(caller)?;
            let auth = &self.services.auth;
            recently_signed_in(user, auth.store().now())?;
            let (code, guess) = self.sign_in_code(caller, user, code)?;
            let approver = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
            let claim = auth.sign_ins().claim(&code, Some(&approver));
            if !matches!(claim, Err(ClaimError::Unknown)) {
                auth.guessed_right(guess);
            }
            let claim = match claim {
                Ok(claim) => claim,
                Err(ClaimError::Unknown) => return Err(wrong_sign_in_code()),
                Err(ClaimError::SameDevice) => {
                    return Err(SessionError::Invalid(
                        "approve this device's sign-in on another device".into(),
                    ));
                }
            };
            match auth
                .approve_device(user.user, &claim, remember, user.signed_in_with)
                .await
            {
                Ok(Approval::SignedIn) => {
                    tracing::info!(
                        user = %user.username,
                        device = %claim.endpoint,
                        remembered = claim.remember && remember,
                        "device sign-in approved"
                    );
                    Ok(())
                }
                // The right code, run out while it was approved: not
                // a guess, so not counted as one.
                Ok(Approval::Expired) => Err(SessionError::NotFound("sign-in code".into())),
                Err(e) => Err(internal(e)),
            }
        })
        .await
    }

    /// As [`Self::approve_device_sign_in`], for a TV the phone reached
    /// itself: approved in advance, the session made when the TV redeems
    /// it.
    pub async fn offer_device_sign_in(
        &self,
        caller: &Caller,
        device: &str,
        mut device_name: String,
        platform: Platform,
        remember: bool,
    ) -> Result<Offered, SessionError> {
        traced("offer_device_sign_in", async move {
            let user = local(caller)?;
            let auth = &self.services.auth;
            recently_signed_in(user, auth.store().now())?;
            let device = device
                .parse::<EndpointId>()
                .map_err(|_| SessionError::Invalid("device is not an endpoint id".into()))?;
            if device == caller.device {
                return Err(SessionError::Invalid(
                    "sign this device in on another device".into(),
                ));
            }
            spoolframe_protocol::cut(&mut device_name);
            let offered = auth.sign_ins().offer(
                Waiting {
                    endpoint: spoolframe_protocol::EndpointKey::from_bytes(*device.as_bytes()),
                    device_name: Some(device_name).filter(|n| !n.is_empty()),
                    client_name: String::new(),
                    platform,
                    requested_at: auth.store().now(),
                    remember,
                    address: None,
                },
                Grant {
                    user: user.user,
                    remember,
                    signed_in_with: user.signed_in_with,
                    offered_by: hashed(caller),
                },
            );
            match offered.map_err(internal)? {
                Some(request) => {
                    tracing::info!(
                        user = %user.username,
                        %device,
                        remember,
                        "device sign-in offered"
                    );
                    Ok(Offered {
                        request,
                        expires_in: auth.sign_ins().lifetime(),
                    })
                }
                None => Err(SessionError::RateLimited(device_sign_in::LIFETIME)),
            }
        })
        .await
    }

    /// Deny the device sign-in waiting under `code`.
    pub async fn deny_device_sign_in(
        &self,
        caller: &Caller,
        code: &str,
    ) -> Result<(), SessionError> {
        traced("deny_device_sign_in", async move {
            let user = local(caller)?;
            let auth = &self.services.auth;
            let (code, guess) = self.sign_in_code(caller, user, code)?;
            if auth.sign_ins().deny(&code) {
                auth.guessed_right(guess);
                tracing::info!(user = %user.username, "device sign-in denied");
                Ok(())
            } else {
                Err(wrong_sign_in_code())
            }
        })
        .await
    }

    /// `typed` as a device sign-in code and the guess it is, if `user` on
    /// `caller`'s device may try one now. Codes are short, so guessing
    /// them is limited as passwords are: the guess is counted as wrong
    /// before it is checked (A-13), and only
    /// [`crate::auth::Auth::guessed_right`] takes it back. A malformed
    /// code is a wrong one. The limit's keys are apart from passwords and
    /// PINs.
    fn sign_in_code(
        &self,
        caller: &Caller,
        user: &SessionUser,
        typed: &str,
    ) -> Result<(String, Guess), SessionError> {
        let guess = self
            .services
            .auth
            .guess(
                format!("devcode:{}", user.user),
                Some(format!("devcode@{}", caller.device)),
            )
            .map_err(SessionError::RateLimited)?;
        let code =
            spoolframe_protocol::device_sign_in::normalize(typed).ok_or_else(wrong_sign_in_code)?;
        Ok((code, guess))
    }

    /// Begin tying `caller`'s account to a portable identity (P7-04). A
    /// tied account ties more (P7-09): no refusal here.
    pub async fn tie_begin(&self, caller: &Caller) -> Result<TieChallenge, SessionError> {
        traced("tie_begin", async move {
            let user = local(caller)?;
            recently_signed_in(user, self.store().now())?;
            let (nonce, lasts) = self
                .desk
                .ties
                .begin(&hashed(caller), user.user)
                .map_err(|e| match e {
                    crate::ties::ChallengeError::Full => {
                        SessionError::RateLimited(crate::ties::TIE_CHALLENGE_LIFETIME)
                    }
                    e @ crate::ties::ChallengeError::NoRandomness(_) => internal(e),
                })?;
            Ok(TieChallenge {
                nonce,
                server: *self.server(),
                lasts,
            })
        })
        .await
    }

    /// Tie `caller`'s account to `portable` (P7-04), with `proof` over the
    /// challenge their session began. The challenge is used up first,
    /// whatever follows: a proof gets one try.
    pub async fn tie_finish(
        &self,
        caller: &Caller,
        portable: PortableUserId,
        proof: &TieProof,
    ) -> Result<(), SessionError> {
        traced("tie_finish", async move {
            let user = local(caller)?;
            let store = self.store();
            recently_signed_in(user, store.now())?;
            let Some(nonce) = self.desk.ties.take(&hashed(caller), user.user) else {
                return Err(SessionError::TieChallengeExpired);
            };
            let now = store.clock().unix_secs();
            if let Err(e) = crate::ties::check_tie(
                store,
                proof,
                portable,
                &spoolframe_protocol::EndpointKey::from_bytes(*self.server()),
                &nonce,
                &user.username,
                now,
            )
            .await
            {
                if let crate::ties::TieCheckError::Store(e) = e {
                    return Err(e.into());
                }
                // The refusal itself is logged as every one is; why, here.
                tracing::debug!(
                    user = %user.username,
                    portable = %portable.fingerprint(),
                    error = %e,
                    "a tie proof did not hold"
                );
                return Err(SessionError::InvalidCredentials);
            }
            let tied = store
                .tie(user.user, portable, proof.kind())
                .await
                .map_err(|e| match e {
                    crate::store::ties::TieError::PortableIdTaken => SessionError::PortableIdTaken,
                    crate::store::ties::TieError::Store(e) => e.into(),
                })?;
            // Known here now: a key identity's genesis is kept (P7-08).
            if let Some(genesis) = proof.genesis()
                && let Err(e) = store.accept_genesis(genesis, now).await
            {
                tracing::warn!(error = %e, "a tied identity's genesis not kept");
            }
            match tied {
                crate::store::ties::Tied::New => tracing::info!(
                    user = %user.username,
                    portable = %portable.fingerprint(),
                    proof = proof.kind(),
                    "portable identity tied, in an app"
                ),
                // P7-09: tied here already, a no-op; not a second tie line.
                crate::store::ties::Tied::Already => tracing::debug!(
                    user = %user.username,
                    portable = %portable.fingerprint(),
                    "portable identity tied again, in an app: nothing changed"
                ),
            }
            Ok(())
        })
        .await
    }

    /// Untie `portable` from `caller`'s account. Only this tie: the
    /// account's others, and its sessions, those opened with this
    /// identity's credential too, stay (P7-09: "the account's rows and
    /// sessions as they were").
    pub async fn untie(
        &self,
        caller: &Caller,
        portable: PortableUserId,
    ) -> Result<(), SessionError> {
        traced("untie", async move {
            let user = local(caller)?;
            recently_signed_in(user, self.store().now())?;
            if self.store().untie(user.user, portable).await? {
                tracing::info!(
                    user = %user.username,
                    portable = %portable.fingerprint(),
                    "portable identity untied by its user, in an app"
                );
                Ok(())
            } else {
                Err(SessionError::NotFound("portable identity tie".into()))
            }
        })
        .await
    }
}

fn wrong_sign_in_code() -> SessionError {
    SessionError::NotFound("sign-in code".into())
}
