//! The account's own answers: its profile, PIN, passkeys, password, devices
//! and sessions.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Account`] one, in `cx`.
    pub(in crate::client) async fn answer_account(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx {
            connection,
            state,
            hello,
            caller,
            session,
            who,
            ..
        } = cx;
        match request {
            Request::ActivateProfile => {
                let mut locks = state.locks.lock();
                locks.activate(&session);
                self.note_locks(state.id, &locks);
                Ok(Reply::Done)
            }
            Request::WhoAmI => self
                .session()
                .who_am_i(&caller)
                .await
                .map(|mut reply| {
                    // The lock as it is once the account is read, as
                    // before the service: not as it was at admission.
                    if let Who::Local(_) = &who {
                        reply.user.locked = state.locks.lock().locked(&session);
                    }
                    Reply::WhoAmI(reply)
                })
                .map_err(session_error),
            Request::BeginPasskeyRegistration => self
                .session()
                .begin_passkey_registration(&caller)
                .await
                .map(Reply::PasskeyRegistrationBegun)
                .map_err(session_error),
            Request::FinishPasskeyRegistration(made) => self
                .session()
                .finish_passkey_registration(&caller, &made)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // The PIN is checked by the service; what it unlocks is this
            // connection's, and only if no switch of profiles came between.
            Request::UnlockProfile { pin } => {
                let generation = state.locks.lock().generation;
                self.session()
                    .check_pin(&caller, &pin)
                    .await
                    .map_err(session_error)?;
                let mut locks = state.locks.lock();
                if locks.generation != generation
                    || locks
                        .active
                        .as_ref()
                        .is_some_and(|active| *active != session)
                {
                    return Err(Error::ProfileLocked);
                }
                locks.unlock(&session);
                self.note_locks(state.id, &locks);
                Ok(Reply::Done)
            }
            Request::SetPin { pin, proof } => self
                .session()
                .set_pin(&caller, &pin, proof)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::ClearPin { proof } => self
                .session()
                .clear_pin(&caller, proof)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // The web UI's me.passkeys, me.passkeyRename and
            // me.passkeyRemove (P3-05), with the same store calls and so
            // the same rules.
            Request::ListPasskeys => self
                .session()
                .list_passkeys(&caller)
                .await
                .map(|passkeys| Reply::Passkeys { passkeys })
                .map_err(session_error),
            Request::RenamePasskey { id, name } => self
                .session()
                .rename_passkey(&caller, &id, &name)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::RemovePasskey { id } => self
                .session()
                .remove_passkey(&caller, &id)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // P3-07: the web UI's me.confirmPassword and me.confirmPasskey,
            // for an app. The PIN is no proof here: it guards switching
            // profiles on a shared device, and is weaker than a sign-in. A
            // locked session never gets here.
            Request::ConfirmPassword(confirm) => self
                .session()
                .confirm_password(&caller, &confirm.password)
                .await
                .map(|()| Reply::Confirmed)
                .map_err(session_error),
            Request::ChangePassword(change) => self
                .session()
                .change_password(&caller, &change)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::BeginConfirmPasskey => self
                .session()
                .begin_confirm_passkey(&caller)
                .await
                .map(Reply::PasskeySignInBegun)
                .map_err(session_error),
            Request::FinishConfirmPasskey(signed) => self
                .session()
                .finish_confirm_passkey(&caller, &signed)
                .await
                .map(|()| Reply::Confirmed)
                .map_err(session_error),
            Request::ListDevices => self
                .session()
                .list_devices(&caller)
                .await
                .map(|devices| Reply::Devices { devices })
                .map_err(session_error),
            Request::GetPlexLink => self
                .session()
                .plex_link(&caller)
                .await
                .map(|link| Reply::PlexLink { link })
                .map_err(session_error),
            Request::SetPinRequired { device, required } => {
                let generation = state.locks.lock().generation;
                // Before the other connections are told, as it was before
                // the service.
                let kept_here = |this_device: bool| {
                    if required && this_device {
                        // Who turns it on here is not locked out mid-use:
                        // this connection stays unlocked; the next one asks.
                        let mut locks = state.locks.lock();
                        locks.learn(&session, true);
                        if locks.generation == generation
                            && locks
                                .active
                                .as_ref()
                                .is_none_or(|active| *active == session)
                        {
                            locks.unlock(&session);
                        }
                        self.note_locks(state.id, &locks);
                    }
                };
                self.session()
                    .set_pin_required(&caller, device, required, kept_here)
                    .await
                    .map_err(session_error)?;
                Ok(Reply::Done)
            }
            // Forgets the device for the user too (P4-01): signing out is
            // leaving it.
            Request::Logout => {
                self.session()
                    .logout(&caller)
                    .await
                    .map_err(session_error)?;
                if let Who::Remote(_) = &who {
                    state.locks.lock().forget(&session);
                }
                // Told of the user's playlists, downloads and likes no
                // more, at once.
                self.users.forget(session.expose());
                Ok(Reply::LoggedOut)
            }
            Request::SetDeviceTrust {
                device,
                trusted,
                auto_login,
            } => self
                .session()
                .set_device_trust(&caller, device, trusted, auto_login)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::ForgetDevice { device } => self
                .session()
                .forget_device(&caller, &device)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::ListSessions => self
                .session()
                .list_sessions(&caller)
                .await
                .map(|sessions| Reply::Sessions { sessions })
                .map_err(session_error),
            Request::SendDiagnostics { report } => {
                self.keep_diagnostics(connection, hello, &session, &who, report)
                    .await
            }
            _ => not_answered_after_sign_in(),
        }
    }

    /// Which of the sessions `locks` knows are locked on `connection`,
    /// for what its people are told: a profile switched away from is
    /// told nothing until its PIN is entered again. Called with the
    /// locks held, so two changes beside each other are noted in order.
    pub(in crate::client) fn note_locks(&self, id: ConnectionId, locks: &Locks) {
        for session in locks.needs_pin.keys() {
            self.registry
                .set_locked(id, session.expose(), locks.locked(session));
        }
    }

    /// Keep an app's diagnostics for the admins (`SendDiagnostics`): a
    /// part over its limit is refused whole, and a session sends one a
    /// minute.
    pub(in crate::client) async fn keep_diagnostics(
        &self,
        connection: &Connection,
        hello: &spoolframe_protocol::Hello,
        session: &SessionId,
        who: &Who,
        report: spoolframe_protocol::diagnostics::DiagnosticsReport,
    ) -> Result<Reply, Error> {
        use crate::store::diagnostics::Sender;
        if let Some(message) = report.refusal() {
            return Err(Error::InvalidInput { message });
        }
        let user_name = match who {
            Who::Local(user) => user.username.clone(),
            Who::Portable(user) => user.display_name.clone(),
            // A paired server's token reaches its item and nothing else.
            Who::Remote(_) => return Err(Error::Unauthenticated),
        };
        let sender = Sender {
            principal: who.principal(),
            user_name,
            endpoint_id: spoolframe_protocol::EndpointKey::from_bytes(
                *connection.remote_id().as_bytes(),
            ),
            device_name: hello.device_name.clone(),
            session_hash: crate::auth::SessionToken::from(session.expose().to_owned()).hash(),
        };
        match self
            .services
            .auth
            .store()
            .keep_diagnostics(&sender, &report)
            .await
            .map_err(internal)?
        {
            Ok(id) => {
                tracing::info!(
                    %id,
                    user = %sender.principal,
                    device = %sender.endpoint_id,
                    model = %report.device_model,
                    app = %format_args!("{} {}", report.app_name, report.app_version),
                    log_bytes = report.log.len(),
                    "diagnostics received"
                );
                Ok(Reply::DiagnosticsSent { id: id.into() })
            }
            Err(retry_after) => Err(Error::RateLimited {
                retry_after_ms: retry_after.as_millis() as u64,
            }),
        }
    }

    /// A device's last connection closed: end its playbacks, and their
    /// encodes, unless it is back within the grace. A killed app's encode
    /// would otherwise hold a slot until it idles out.
    pub(in crate::client) fn end_playbacks_unless_back(&self, endpoint: EndpointId) {
        let connections = self.connections.clone();
        let playbacks = self.services.playbacks.clone();
        let http_playback = self.http_playback.clone();
        tokio::spawn(async move {
            tokio::time::sleep(playbacks.disconnect_grace()).await;
            if connections.has_endpoint(&endpoint) {
                return;
            }
            // A playback a player fetches over HTTP plays on without its
            // device: a locked phone that AirPlays (PX-49).
            playbacks.end_device_but(
                &spoolframe_protocol::EndpointKey::from_bytes(*endpoint.as_bytes()),
                |handle| {
                    http_playback
                        .as_ref()
                        .is_some_and(|http| http.holds(handle))
                },
            );
        });
    }
}
