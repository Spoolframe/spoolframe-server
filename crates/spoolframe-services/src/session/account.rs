//! A signed-in person's own account: who they are, their PIN, password
//! and passkeys, their devices and sessions, their Plex link, signing out
//! and leaving the server.

use spoolframe_admin_api::PlexSyncRun;
use spoolframe_protocol::{
    ChangePassword, DeviceInfo, EndpointKey, FinishPasskeyRegistration, FinishPasskeySignIn,
    PasskeyInfo, PasskeyRegistrationBegun, PasskeySignInBegun, PinProof, PinState, PlexLink,
    PlexSyncSummary, PortableTie, SessionInfo, UserSummary, WhoAmIReply, is_app_rp_id,
};

use super::{SessionError, SessionService, hashed, internal, local, recently_signed_in, traced};
use crate::auth::ProfileNews;
use crate::auth::{self, Auth, RECENT_SIGN_IN};
use crate::context::Caller;
use crate::plex_accounts::Link;
use crate::principal::Who;
use crate::store::passkeys::{PasskeyError, PasskeyRecord};
use crate::store::pins::PinError;
use crate::store::sessions::SessionUser;
use crate::store::trust::TrustError;
use crate::store::users::UserRecord;

impl SessionService<'_> {
    /// Who `caller` is, as their device shows it: asked while locked too,
    /// as a PIN pad sizes itself by it.
    pub async fn who_am_i(&self, caller: &Caller) -> Result<WhoAmIReply, SessionError> {
        traced("who_am_i", async move {
            let user = match &caller.who {
                Who::Local(user) => user,
                // P7-06: no PIN, no lock, no tie; the id is the
                // name a device keeps their session by.
                // Refused before it got here (`RemoteAsk`): a paired
                // server's token reaches no account.
                Who::Remote(_) => return Err(SessionError::Unauthenticated),
                Who::Portable(portable) => {
                    // A portable user is never an admin: it may
                    // always leave.
                    return Ok(WhoAmIReply {
                        user: UserSummary {
                            user_id: caller.principal().to_string().into(),
                            username: caller.who.username(),
                            display_name: portable.display_name.clone(),
                            role: spoolframe_types::Role::Consumer,
                            locked: false,
                            pin: None,
                            // A guest is no account: it has no ties,
                            // and its identity is its user id.
                            portable: Vec::new(),
                        },
                        can_leave: true,
                    });
                }
            };
            let store = self.store();
            let pin = store.pin_info(user.user).await?;
            let ties = store.ties_of(user.user).await?;
            // PX-47: what `LeaveServer` would answer, by its own check,
            // so an app greys out leaving for the last admin.
            let can_leave = store.can_leave(user.user).await.map_err(internal)?;
            Ok(WhoAmIReply {
                user: UserSummary {
                    user_id: format!("local:{}", user.user).into(),
                    username: user.username.clone(),
                    display_name: user.display_name.clone(),
                    role: user.role,
                    // As at admission: the handler reads its lock again
                    // once this returns, as it may have changed meanwhile.
                    locked: !caller.unlocked,
                    pin: pin.map(|p| PinState { digits: p.digits }),
                    portable: ties
                        .into_iter()
                        .map(|tie| PortableTie {
                            id: tie.portable,
                            tied_at: tie.tied_at,
                            last_used_at: tie.last_used_at,
                        })
                        .collect(),
                },
                can_leave,
            })
        })
        .await
    }

    /// Begin adding an app passkey to `caller`'s account.
    pub async fn begin_passkey_registration(
        &self,
        caller: &Caller,
    ) -> Result<PasskeyRegistrationBegun, SessionError> {
        traced("begin_passkey_registration", async move {
            let user = local(caller)?;
            // P3-03's rule, as for a passkey added in the web UI: a
            // session left signed in on a device does not add one.
            recently_signed_in(user, self.store().now())?;
            let account = account(&self.services.auth, user).await?;
            self.services
                .app_passkeys
                .begin_registration(
                    self.store(),
                    self.server(),
                    &hashed(caller),
                    &caller.device.to_string(),
                    &account,
                    &self.desk.name.get(),
                )
                .await
                .map_err(SessionError::Ceremony)
        })
        .await
    }

    /// Keep the app passkey `caller` made.
    pub async fn finish_passkey_registration(
        &self,
        caller: &Caller,
        made: &FinishPasskeyRegistration,
    ) -> Result<(), SessionError> {
        traced("finish_passkey_registration", async move {
            let user = local(caller)?;
            let account = account(&self.services.auth, user).await?;
            self.services
                .app_passkeys
                .finish_registration(
                    self.store(),
                    &hashed(caller),
                    &caller.device.to_string(),
                    &account,
                    made,
                )
                .await
                .map_err(SessionError::Ceremony)?;
            Ok(())
        })
        .await
    }

    /// Check `pin` as `caller`'s, as the lock screen does: what it
    /// unlocks is the handler's.
    pub async fn check_pin(&self, caller: &Caller, pin: &str) -> Result<(), SessionError> {
        traced("check_pin", check_pin(&self.services.auth, caller, pin)).await
    }

    /// Set `caller`'s PIN, with `proof` when it has one already.
    pub async fn set_pin(
        &self,
        caller: &Caller,
        pin: &str,
        proof: Option<PinProof>,
    ) -> Result<(), SessionError> {
        traced("set_pin", set_pin(&self.services.auth, caller, pin, proof)).await
    }

    /// Remove `caller`'s PIN, with `proof`.
    pub async fn clear_pin(&self, caller: &Caller, proof: PinProof) -> Result<(), SessionError> {
        traced("clear_pin", async move {
            let user = local(caller)?;
            let auth = &self.services.auth;
            check_pin_proof(auth, caller, user, proof).await?;
            let told = auth.profile_ticket(user.user);
            self.store().clear_pin(user.user).await?;
            told.tell(ProfileNews::PinChanged {
                user: user.user,
                required: false,
                device: None,
                except: Some(caller.origin),
            });
            tracing::info!(user = %user.username, "PIN cleared");
            Ok(())
        })
        .await
    }

    /// Whether `caller`'s device asks for their PIN, or `device`'s when
    /// named. `before_news` is told whether the device changed is the one
    /// asking, once the change is kept and before any other connection is
    /// told of it: the handler's lock update for this connection comes
    /// first, as it did before the service.
    pub async fn set_pin_required(
        &self,
        caller: &Caller,
        device: Option<String>,
        required: bool,
        before_news: impl FnOnce(bool) + Send,
    ) -> Result<(), SessionError> {
        traced(
            "set_pin_required",
            set_pin_required(&self.services.auth, caller, device, required, before_news),
        )
        .await
    }

    /// `caller`'s passkeys (P3-05), as the web UI's me.passkeys lists them.
    pub async fn list_passkeys(&self, caller: &Caller) -> Result<Vec<PasskeyInfo>, SessionError> {
        traced("list_passkeys", async move {
            let user = local(caller)?;
            Ok(self
                .store()
                .list_passkeys(user.user)
                .await?
                .into_iter()
                .map(|p| passkey_info(p, self.services.app_passkeys.rp_id()))
                .collect())
        })
        .await
    }

    /// Rename `caller`'s passkey `id`: only their own, the name's length.
    pub async fn rename_passkey(
        &self,
        caller: &Caller,
        id: &spoolframe_protocol::CredentialId,
        name: &str,
    ) -> Result<(), SessionError> {
        traced("rename_passkey", async move {
            let user = local(caller)?;
            self.store()
                .rename_passkey(user.user, id, name)
                .await
                .map_err(|error| passkey_error(error, id.as_str()))
        })
        .await
    }

    /// Remove `caller`'s passkey `id`, keeping the last way to sign in.
    pub async fn remove_passkey(
        &self,
        caller: &Caller,
        id: &spoolframe_protocol::CredentialId,
    ) -> Result<(), SessionError> {
        traced("remove_passkey", async move {
            let user = local(caller)?;
            // As the web UI asks: a device left signed in does not
            // take a way to sign in away.
            recently_signed_in(user, self.store().now())?;
            self.store()
                .remove_passkey(user.user, id)
                .await
                .map_err(|error| passkey_error(error, id.as_str()))?;
            tracing::info!(user = %user.user, "passkey removed by its user, in an app");
            Ok(())
        })
        .await
    }

    /// P3-07: the web UI's me.confirmPassword, for an app, counted under
    /// the same keys: `caller`'s session counts as signed in now.
    pub async fn confirm_password(
        &self,
        caller: &Caller,
        password: &str,
    ) -> Result<(), SessionError> {
        traced("confirm_password", async move {
            let user = local(caller)?;
            confirm_password(&self.services.auth, caller, user, password).await?;
            self.confirmed(caller, user, "password").await
        })
        .await
    }

    /// Change `caller`'s password from `change.current_password` (checked
    /// as a sign-in checks it, so a one-time one works here) to
    /// `change.new_password`. Every other session of theirs ends; this
    /// one may do anything again if a one-time password opened it.
    pub async fn change_password(
        &self,
        caller: &Caller,
        change: &ChangePassword,
    ) -> Result<(), SessionError> {
        traced("change_password", async move {
            let user = local(caller)?;
            confirm_password(&self.services.auth, caller, user, &change.current_password).await?;
            if change.new_password == change.current_password {
                return Err(SessionError::Invalid(
                    "choose a password other than the current one".into(),
                ));
            }
            let phc = auth::hash_password(&change.new_password)
                .await
                .map_err(|e| match e {
                    auth::PasswordError::TooShort => SessionError::Invalid(e.to_string()),
                    auth::PasswordError::Hash(_) => internal(e),
                })?;
            let revoked = self
                .store()
                .set_password(&user.username, &phc, Some(&hashed(caller)))
                .await
                .map_err(internal)?;
            tracing::info!(
                username = %user.username,
                revoked,
                after_reset = user.password_change_only,
                "password changed by its user on a device"
            );
            Ok(())
        })
        .await
    }

    /// P3-07: begin the web UI's me.confirmPasskey, for an app: `None`
    /// when `caller` has no app passkey to confirm with.
    pub async fn begin_confirm_passkey(
        &self,
        caller: &Caller,
    ) -> Result<PasskeySignInBegun, SessionError> {
        traced("begin_confirm_passkey", async move {
            let user = local(caller)?;
            let endpoint = caller.device.to_string();
            let auth = &self.services.auth;
            // Refused before a challenge is made that could only fail.
            if let Some(retry_after) =
                auth.attempt_limited(&crate::passkeys::limit_key(user.user), Some(&endpoint))
            {
                return Err(SessionError::SignIn(
                    crate::passkeys::SignInError::RateLimited { retry_after },
                ));
            }
            let begun = self
                .services
                .app_passkeys
                .begin_confirm(
                    self.store(),
                    self.server(),
                    &hashed(caller),
                    &endpoint,
                    user.user,
                )
                .await
                .map_err(SessionError::SignIn)?;
            begun.ok_or(SessionError::NotFound("app passkey".into()))
        })
        .await
    }

    /// P3-07: finish confirming with an app passkey: `caller`'s session
    /// counts as signed in now.
    pub async fn finish_confirm_passkey(
        &self,
        caller: &Caller,
        signed: &FinishPasskeySignIn,
    ) -> Result<(), SessionError> {
        traced("finish_confirm_passkey", async move {
            let user = local(caller)?;
            super::strangers::user_handle_given(signed)?;
            let signer = self
                .services
                .app_passkeys
                .finish_confirm(
                    &self.services.auth,
                    &hashed(caller),
                    &caller.device.to_string(),
                    signed,
                )
                .await
                .map_err(SessionError::SignIn)?;
            // The challenge listed only the user's own; this is the
            // web UI's check too, in case that ever changes.
            if signer.id != user.user {
                tracing::warn!(
                    user = %user.user,
                    passkey_of = %signer.id,
                    "a passkey of another user's was offered as a confirmation"
                );
                return Err(SessionError::InvalidCredentials);
            }
            self.confirmed(caller, user, "app passkey").await
        })
        .await
    }

    /// `caller`'s session proved who they are again, `how`: it counts as
    /// signed in now ([`RECENT_SIGN_IN`]). Only this session.
    async fn confirmed(
        &self,
        caller: &Caller,
        user: &SessionUser,
        how: &str,
    ) -> Result<(), SessionError> {
        self.store().confirm_session(&hashed(caller)).await?;
        tracing::info!(user = %user.username, how, "confirmed it is them, in an app");
        Ok(())
    }

    /// `caller`'s devices, the one asking marked.
    pub async fn list_devices(&self, caller: &Caller) -> Result<Vec<DeviceInfo>, SessionError> {
        traced("list_devices", async move {
            let user = local(caller)?;
            let this = EndpointKey::from_bytes(*caller.device.as_bytes());
            Ok(self
                .store()
                .user_devices(user.user)
                .await?
                .into_iter()
                .map(|d| DeviceInfo {
                    this_device: d.endpoint_id == this,
                    platform: d.platform(),
                    endpoint_id: d.endpoint_id,
                    name: d.name,
                    last_seen_at: spoolframe_types::serde_time::unix_seconds::from_wire(
                        d.last_seen_at,
                    ),
                    pin_required: d.pin_required,
                    trusted: d.trusted,
                    auto_login: d.auto_login,
                })
                .collect())
        })
        .await
    }

    /// `caller`'s Plex link (P3-12) and its sync, if any.
    pub async fn plex_link(&self, caller: &Caller) -> Result<Option<PlexLink>, SessionError> {
        traced("plex_link", async move {
            // A portable user links no Plex account here (P7-06).
            let Some(user) = caller.who.local() else {
                return Ok(None);
            };
            let Some(accounts) = &self.services.plex_accounts else {
                return Ok(None);
            };
            let link = accounts.link(user.user).await.map_err(internal)?;
            let sync = match (&self.services.plex_sync, &link) {
                (Some(sync), Some(_)) => sync.status(user.user),
                _ => (None, false),
            };
            Ok(plex_link(link, sync))
        })
        .await
    }

    /// End `caller`'s session. Forgets the device for the user too
    /// (P4-01): signing out is leaving it. A paired server's play ends
    /// with its session (P8-04).
    pub async fn logout(&self, caller: &Caller) -> Result<(), SessionError> {
        traced("logout", async move {
            let auth = &self.services.auth;
            if let Who::Remote(_) = &caller.who {
                // Its connection carries the pair's other plays, and
                // keeps nothing of the session, so a connection kept for
                // many plays does not grow with them.
                auth.remote_sessions().end(caller.session.expose());
                self.services.playbacks.end_session(&caller.session);
                return Ok(());
            }
            auth.logout(caller.session.expose()).await.map_err(internal)
        })
        .await
    }

    /// Trust, or stop trusting, `caller`'s device or `device` (P4-01), and
    /// whether it signs in with no PIN.
    pub async fn set_device_trust(
        &self,
        caller: &Caller,
        device: Option<String>,
        trusted: bool,
        auto_login: bool,
    ) -> Result<(), SessionError> {
        traced("set_device_trust", async move {
            let user = local(caller)?;
            let this = EndpointKey::from_bytes(*caller.device.as_bytes());
            // The text decides whether it is this device, before anything
            // else, as it always did: read into a key only where the store
            // looks it up.
            let own = device.as_deref().is_none_or(|d| d == this.to_string());
            // A client trusts only itself: another device is trusted
            // from the web UI (P4-01).
            if trusted && !own {
                return Err(SessionError::Invalid(
                    "trust another device from the web UI".into(),
                ));
            }
            // Trust, and auto-login (which turns the PIN off), are as
            // strong as a sign-in: a session left signed in does not
            // grant them, nor end another device's sessions. Stopping
            // trust on this very device only takes away.
            if trusted || !own {
                recently_signed_in(user, self.store().now())?;
            }
            let device = match device.as_deref().map(stored_device) {
                None => this,
                Some(Some(device)) => device,
                // The store refused auto-login without trust before it
                // looked for the device.
                Some(None) if auto_login && !trusted => {
                    return Err(SessionError::Invalid(
                        "auto-login needs the device to be trusted".into(),
                    ));
                }
                Some(None) => return Err(no_device(device.as_deref().unwrap_or_default())),
            };
            let revoked = self
                .store()
                .set_device_trust(user.user, &device, trusted, auto_login)
                .await
                .map_err(|e| match e {
                    TrustError::NoSuchDevice => SessionError::NotFound(format!("device {device}")),
                    TrustError::AutoLoginUntrusted => {
                        SessionError::Invalid("auto-login needs the device to be trusted".into())
                    }
                    TrustError::Store(e) => e.into(),
                })?;
            tracing::info!(
                user = %user.username,
                %device,
                trusted,
                auto_login,
                revoked,
                "device trust changed in an app"
            );
            Ok(())
        })
        .await
    }

    /// Forget `device` for `caller`, ending its sessions (P4-03).
    pub async fn forget_device(&self, caller: &Caller, device: &str) -> Result<(), SessionError> {
        traced("forget_device", async move {
            let user = local(caller)?;
            // This device leaves by signing out; deleting it here would
            // end this session with no `LoggedOut` to say so.
            if device == caller.device.to_string() {
                return Err(SessionError::Invalid(
                    "sign out to leave this device".into(),
                ));
            }
            // It ends sessions elsewhere and takes away trust: a
            // session left signed in does not (P4-03).
            recently_signed_in(user, self.store().now())?;
            let device = stored_device(device).ok_or_else(|| no_device(device))?;
            let told = self.services.auth.profile_ticket(user.user);
            let deleted = self
                .store()
                .delete_device(user.user, &device)
                .await
                .map_err(|e| match e {
                    PinError::NoSuchDevice => SessionError::NotFound(format!("device {device}")),
                    e @ (PinError::NoPin | PinError::Store(_)) => internal(e),
                })?;
            told.tell(ProfileNews::Removed {
                user: user.user,
                device: Some(device.to_string()),
                except: None,
            });
            tracing::info!(
                user = %user.username,
                %device,
                deleted,
                "device deleted in an app"
            );
            Ok(())
        })
        .await
    }

    /// `caller`'s live sessions, theirs marked.
    pub async fn list_sessions(&self, caller: &Caller) -> Result<Vec<SessionInfo>, SessionError> {
        traced("list_sessions", async move {
            let user = local(caller)?;
            let current = hashed(caller);
            Ok(self
                .store()
                .list_sessions(user.user)
                .await?
                .into_iter()
                .map(|s| SessionInfo {
                    current: s.token_hash == current,
                    platform: s.platform(),
                    device_name: s.device_name,
                    created_at: s.created_at,
                    last_used_at: s.last_used_at,
                })
                .collect())
        })
        .await
    }

    /// PX-47: `caller` leaves this server, after a recent sign-in.
    pub async fn leave_server(&self, caller: &Caller) -> Result<(), SessionError> {
        traced("leave_server", async move {
            let now = self.store().now();
            match &caller.who {
                Who::Local(user) => {
                    recently_signed_in(user, now)?;
                    let told = self.services.auth.profile_ticket(user.user);
                    let ended = self
                        .store()
                        .leave_local(user.user)
                        .await
                        .map_err(|e| match e {
                            crate::store::users::UserError::LastAdmin(_)
                            | crate::store::users::UserError::LastPasswordAdmin(_) => {
                                SessionError::LastAdmin
                            }
                            e => internal(e),
                        })?;
                    told.tell(ProfileNews::Removed {
                        user: user.user,
                        device: None,
                        except: Some(caller.origin),
                    });
                    tracing::info!(
                        user = %user.username,
                        sessions_ended = ended,
                        "user left the server, in an app; an admin can restore them"
                    );
                }
                // Refused before it got here (`RemoteAsk`): a paired
                // server's token reaches no account.
                Who::Remote(_) => return Err(SessionError::Unauthenticated),
                Who::Portable(portable) => {
                    // Its credential, presented again, is a portable
                    // user's recent sign-in: a session opened lately.
                    if now - portable.authenticated_at > RECENT_SIGN_IN.as_secs() as i64 {
                        return Err(SessionError::RecentSignInRequired);
                    }
                    self.store().leave_portable(portable.user).await?;
                    tracing::info!(
                        portable = %portable.user.fingerprint(),
                        "portable user left the server, in an app: grant revoked, data deleted"
                    );
                }
            }
            Ok(())
        })
        .await
    }
}

/// `pin` as `caller`'s, checked as at the lock screen and counted with
/// it, from their device.
pub(super) async fn check_pin(auth: &Auth, caller: &Caller, pin: &str) -> Result<(), SessionError> {
    let user = local(caller)?;
    auth.check_pin(
        user.user,
        &spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes()),
        pin,
    )
    .await
    .map_err(SessionError::Pin)
}

/// Set `caller`'s PIN. Changing it needs `proof` (the current PIN or the
/// password), and the first PIN a recent sign-in, as the web UI's pinSet
/// (A-14): an unlocked session left on a TV must not let whoever holds the
/// remote take the PIN over, nor put one on the account its owner then has
/// to prove to change. Where it is asked for needs only the session (a
/// locked one never gets here, and a PIN is never a way to sign in).
pub(super) async fn set_pin(
    auth: &Auth,
    caller: &Caller,
    pin: &str,
    proof: Option<PinProof>,
) -> Result<(), SessionError> {
    let user = local(caller)?;
    let Some(digits) = auth::pin_digits(pin) else {
        return Err(SessionError::Invalid("a PIN is 4 to 8 digits".into()));
    };
    let store = auth.store();
    match proof {
        Some(proof) => check_pin_proof(auth, caller, user, proof).await?,
        None => {
            recently_signed_in(user, store.now())?;
            if store.pin_info(user.user).await?.is_some() {
                return Err(SessionError::Invalid(
                    "enter the current PIN or the password to change it".into(),
                ));
            }
        }
    }
    let phc = auth::hash_pin(pin).await.map_err(internal)?;
    let told = auth.profile_ticket(user.user);
    store.set_pin(user.user, &phc, digits).await?;
    told.tell(ProfileNews::PinChanged {
        user: user.user,
        required: true,
        device: None,
        except: Some(caller.origin),
    });
    tracing::info!(user = %user.username, "PIN set");
    Ok(())
}

/// [`SessionService::set_pin_required`]: `before_news` runs between the
/// store's change and the news of it.
pub(super) async fn set_pin_required(
    auth: &Auth,
    caller: &Caller,
    device: Option<String>,
    required: bool,
    before_news: impl FnOnce(bool),
) -> Result<(), SessionError> {
    let user = local(caller)?;
    let store = auth.store();
    if !required {
        recently_signed_in(user, store.now())?;
    }
    let this = EndpointKey::from_bytes(*caller.device.as_bytes());
    let device = match device {
        None => this,
        Some(text) => stored_device(&text).ok_or_else(|| no_device(&text))?,
    };
    let told = auth.profile_ticket(user.user);
    store
        .set_pin_required(user.user, &device, required)
        .await
        .map_err(|e| match e {
            PinError::NoPin => SessionError::Invalid("set a PIN first".into()),
            PinError::NoSuchDevice => SessionError::NotFound(format!("device {device}")),
            PinError::Store(e) => e.into(),
        })?;
    before_news(device == this);
    // That device's connections, but this one: it knows.
    told.tell(ProfileNews::PinChanged {
        user: user.user,
        required,
        device: Some(device.to_string()),
        except: Some(caller.origin),
    });
    tracing::info!(user = %user.username, %device, required, "PIN requirement changed");
    Ok(())
}

/// The device an app names by `text`, where the store looks it up. The
/// store holds each device's key as lowercase hex and matched the app's
/// text against that, so only that spelling names a device: other text,
/// a key or not, names none, and gets [`no_device`], as the store
/// answered it.
fn stored_device(text: &str) -> Option<EndpointKey> {
    text.parse::<EndpointKey>()
        .ok()
        .filter(|key| key.to_string() == text)
}

/// The store's answer for a device the user does not have.
fn no_device(text: &str) -> SessionError {
    SessionError::NotFound(format!("device {text}"))
}

/// `proof` that `user` may change or remove their PIN. The PIN is
/// checked as at the lock screen and counted with it, but unlocks
/// nothing (the lock stays as it is); the password as at sign-in.
async fn check_pin_proof(
    auth: &Auth,
    caller: &Caller,
    user: &SessionUser,
    proof: PinProof,
) -> Result<(), SessionError> {
    match proof {
        PinProof::Pin { pin } => auth
            .check_pin(
                user.user,
                &spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes()),
                &pin,
            )
            .await
            .map_err(SessionError::Pin),
        PinProof::Password { password } => confirm_password(auth, caller, user, &password).await,
    }
}

/// `password` is `user`'s account password, checked and limited as a
/// sign-in from `caller`'s device is: a wrong one is a failed login for
/// their username from there, and nothing else (no session is revoked, no
/// PIN counted). A user with no password (passkeys or SSO only) gets
/// `NoPassword` before anything is counted: their session already says
/// who they are, so that tells no one anything.
async fn confirm_password(
    auth: &Auth,
    caller: &Caller,
    user: &SessionUser,
    password: &str,
) -> Result<(), SessionError> {
    let account = account(auth, user).await?;
    if !account.has_password {
        return Err(SessionError::NoPassword);
    }
    let checked = auth
        .check_password(
            &account.username,
            password,
            Some(&caller.device.to_string()),
        )
        .await
        .map_err(SessionError::Login)?;
    // The username is the session user's own; a rename between the two
    // lookups is not a way to pass with another user's password.
    if checked.id != user.user {
        return Err(SessionError::InvalidCredentials);
    }
    Ok(())
}

/// The account of `user`, a session's.
async fn account(auth: &Auth, user: &SessionUser) -> Result<UserRecord, SessionError> {
    auth.store()
        .user_by_id(user.user)
        .await
        .map_err(internal)?
        .ok_or(SessionError::Unauthenticated)
}

/// A passkey not renamed or removed.
fn passkey_error(error: PasskeyError, id: &str) -> SessionError {
    SessionError::Passkey {
        error,
        id: id.to_owned(),
    }
}

/// A stored passkey as the apps see it. Only an app passkey made for this
/// server's relying party, `app_rp_id`, signs in in an app (PX-14): one
/// made for the relying party every server once shared is an app's that
/// does not. A web UI's is listed so its user sees every way they sign in.
fn passkey_info(p: PasskeyRecord, app_rp_id: &str) -> PasskeyInfo {
    PasskeyInfo {
        app: is_app_rp_id(&p.rp_id),
        usable_here: p.rp_id == app_rp_id,
        id: p.credential_id,
        name: p.name,
        created_at: spoolframe_types::serde_time::unix_seconds::from_wire(p.created_at),
        last_used_at: p
            .last_used_at
            .map(spoolframe_types::serde_time::unix_seconds::from_wire),
        rp_id: p.rp_id,
    }
}

/// A Plex link as a device is shown it: never its token.
pub(super) fn plex_link(
    link: Option<Link>,
    (last_run, syncing): (Option<PlexSyncRun>, bool),
) -> Option<PlexLink> {
    let shown = link?.shown();
    Some(PlexLink {
        username: shown.username,
        email: shown.email,
        by_config: shown.by_config,
        linked_at: shown
            .linked_at
            .map(spoolframe_types::serde_time::unix_seconds::from_wire),
        last_sync: last_run.map(|run| PlexSyncSummary {
            at: run.at,
            libraries: run.libraries,
            pulled: run.pulled,
            pushed: run.pushed,
            skipped: run.skipped,
            failed: run.failed,
        }),
        syncing,
    })
}
