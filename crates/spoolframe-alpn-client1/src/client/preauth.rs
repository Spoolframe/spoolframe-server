//! What client/1 answers before a session, and how a request's session is
//! checked: the Hello, the sign-ins and their budget, and the
//! authentication of each request.

use super::*;

impl ClientProtocol {
    /// A device with no session yet, as the session service takes it
    /// (RFC-016 §3.2): built only by the arms that call it.
    pub(super) fn stranger(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &Hello,
    ) -> context::Stranger {
        context::Stranger {
            device: connection.remote_id(),
            // P6-03: the device's address, of the path as the planner
            // reads it; none through a relay.
            address: state.path().remote_ip(),
            client: client_info(hello),
            federated: self.federation_named(hello).is_some(),
        }
    }

    /// A Hello: the device's own words kept for the connection, its
    /// events stream opened, and this server's info as the answer.
    pub(super) async fn hello(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: spoolframe_protocol::Hello,
    ) -> Response {
        // Kept, and shown to approvers: each string is bounded
        // (PX-10, finding 17).
        let hello = hello.within_bounds();
        if hello.protocol_version != spoolframe_protocol::PROTOCOL_VERSION {
            return Response::Err(wrong_revision(hello.protocol_version));
        }
        tracing::debug!(?hello, "hello");
        let platform = hello.platform;
        if state.hello.set(hello).is_ok() {
            if let Some(hello) = state.hello.get() {
                let _ = state
                    .capabilities
                    .set(hello.capabilities.clone().map(Arc::new));
            }
            // A device signed in before platforms were kept gets
            // one now; a failure costs only the label.
            let endpoint =
                spoolframe_protocol::EndpointKey::from_bytes(*connection.remote_id().as_bytes());
            let mut profile_events = false;
            if let Some(hello) = state.hello.get() {
                self.services.connected.hello(
                    connection.stable_id(),
                    ConnectedDevice {
                        endpoint: endpoint.clone().to_string(),
                        device_name: hello.device_name.clone(),
                        client_name: hello.client_name.clone(),
                        client_version: hello.client_version.clone(),
                        platform: hello.platform,
                        capabilities: hello.capabilities.clone(),
                    },
                );
                if stops_when_replaced(hello.features) {
                    self.connections.stops_when_replaced(connection.stable_id());
                }
                let agreed = hello.features & features();
                self.features.note(state.id, agreed);
                profile_events = agreed.contains(Feature::October2026);
                // As for the events stream: closed meanwhile, the
                // accept loop's closed() may have come first.
                if connection.close_reason().is_some() {
                    self.services.connected.closed(connection.stable_id());
                }
            }
            // Its older connections, if it has any, are given up: closed,
            // so iroh selects a path for this one. Their playbacks are
            // kept for this one as after a drop (`end_playbacks_unless_back`).
            let replaced = self.connections.replace_older(connection.stable_id());
            if replaced > 0 {
                tracing::info!(
                    endpoint = %connection.remote_id().fmt_short(),
                    replaced,
                    "closed the device's older connections for its newer one"
                );
            }
            if let Err(e) = self.store().note_device_platform(&endpoint, platform).await {
                tracing::warn!(error = %e, %endpoint, "cannot keep the device's platform");
            }
            // Only a connection that may be told it was signed out waits,
            // at its sign-out, for its events to arrive (`Peer::sign_out`):
            // any other is closed at once, as it always was, and a paired
            // server's play connection is not held open to be asked on
            // while it closes.
            let peer = profile_events.then_some(&*state.peer);
            self.open_events(connection, state.id, peer).await;
            // A device that kept a session is signed in already.
            self.addresses.tell(state.id);
        }
        // The features this connection's Hello asked for that are on: from
        // the Hello kept, the first (PX-49).
        let experimental = state.hello.get().map_or_else(Vec::new, |hello| {
            spoolframe_protocol::experimental::turned_on(
                &hello.experimental,
                &self.experimental_on(),
            )
        });
        // And the regular ones it named that this server has.
        let features = self.features.get(state.id).unwrap_or_default();
        Ok::<_, Error>(Reply::ServerInfo(ServerInfo {
            name: self.name.get(),
            experimental,
            features,
            ..(*self.info).clone()
        }))
        .into()
    }

    /// `wire`: the request as [`Self::answer`] decoded it. `known`: the
    /// session the request names, already authenticated by
    /// [`Self::answer`] for its operation, used instead of a second look
    /// up when it is the one the request names.
    pub(super) async fn answer_once(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        wire: RpcRequest,
        name: &str,
        known: Option<(SessionId, Who)>,
    ) -> Response {
        let envelope = wire.envelope;
        let request = match envelope.request {
            Request::Hello(hello) => return self.hello(connection, state, hello).await,
            request => request,
        };
        let Some(hello) = state.hello.get() else {
            return Response::Err(Error::HandshakeRequired);
        };
        // A feature's request is answered only where both named it; to
        // any other connection it is one this server does not know.
        if let Some(feature) = request.feature()
            && !self.features.has(state.id, feature)
        {
            return Response::Err(Error::Unsupported {
                request: name.to_owned(),
            });
        }
        // The sign-ins a stranger makes, and what is guessed only at that
        // rate, draw on the strangers' sign-in budget first (PX-10).
        if classify::of(&request).budget == classify::Budget::Strangers
            && let Err(e) = self.stranger_attempt(state)
        {
            return Response::Err(e);
        }
        let reply = match request {
            Request::ReadSubtitle { .. } | Request::ReadSubtitleSegment { .. } => {
                Err(Error::Unsupported {
                    request: "subtitle bytes require a resource stream".into(),
                })
            }
            Request::Unknown => Err(Error::Unsupported {
                request: name.to_owned(),
            }),
            Request::AuthMethods => Ok(Reply::AuthMethods {
                methods: self.info.auth_methods.clone(),
            }),
            Request::Ping => Ok(Reply::Pong),
            Request::LoginPassword(login) => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self.session().login_password(&stranger, &login).await;
                self.logged_in(connection, signed).await
            }
            Request::BeginDeviceSignIn { remember } => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .begin_device_sign_in(&stranger, remember)
                    .await
                    .map(|started| Reply::DeviceSignInStarted {
                        web_url: started.web_url,
                        request: started.request,
                        code: started.code,
                        expires_in_ms: started.expires_in.as_millis() as u64,
                    })
                    .map_err(session_error)
            }
            Request::AwaitDeviceSignIn { request } => {
                let stranger = self.stranger(connection, state, hello);
                match self
                    .session()
                    .await_device_sign_in(&stranger, &request)
                    .await
                {
                    Ok(session::Awaited::Pending) => Ok(Reply::DeviceSignInPending),
                    Ok(session::Awaited::SignedIn(signed)) => {
                        self.logged_in(connection, Ok(signed)).await
                    }
                    Err(e) => Err(session_error(e)),
                }
            }
            Request::BeginPasskeySignIn { username } => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .begin_passkey_sign_in(&stranger, username.as_deref())
                    .await
                    .map(Reply::PasskeySignInBegun)
                    .map_err(session_error)
            }
            Request::FinishPasskeySignIn { signed, remember } => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self
                    .session()
                    .finish_passkey_sign_in(&stranger, &signed, remember)
                    .await;
                self.logged_in(connection, signed).await
            }
            // P4-01. Neither draws on the strangers' sign-in budget: the
            // device's key is the proof, and nothing is guessed here.
            Request::TrustedProfiles => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .trusted_profiles(&stranger)
                    .await
                    .map(|profiles| Reply::TrustedProfiles { profiles })
                    .map_err(session_error)
            }
            Request::ResumeProfile { user_id } => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self
                    .session()
                    .resume_profile(&stranger, user_id.as_str())
                    .await;
                self.logged_in(connection, signed).await
            }
            // P7-06: a sign-in a stranger makes, on the same budget.
            Request::BeginPortableSignIn => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .begin_portable_sign_in(&stranger)
                    .await
                    .map(|(nonce, lasts)| Reply::PortableSignInBegun {
                        nonce,
                        expires_in_secs: lasts.as_secs(),
                    })
                    .map_err(session_error)
            }
            Request::FinishPortableSignIn(sign_in) => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self
                    .session()
                    .finish_portable_sign_in(&stranger, &sign_in)
                    .await;
                self.logged_in(connection, signed).await
            }
            // P7-05: a sign-in a stranger makes, on the same budget.
            Request::RedeemPortableInvite(redeem) => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self
                    .session()
                    .redeem_portable_invite(&stranger, &redeem)
                    .await;
                self.logged_in(connection, signed).await
            }
            // P7-08: public data, on the strangers' budget.
            Request::IdentityRecord { user } => self
                .session()
                .identity_record(user)
                .await
                .map(Reply::IdentityRecord)
                .map_err(session_error),
            Request::IdentityRecordByHandle { handle } => self
                .session()
                .identity_record_by_handle(&handle)
                .await
                .map(Reply::IdentityRecord)
                .map_err(session_error),
            // P7-08: pairing through this server, the code guessed only at
            // the strangers' rate. Collecting is the offering device's
            // own, every few seconds, and off the budget.
            Request::OfferPairing(offer) => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .offer_pairing(&stranger, offer)
                    .await
                    .map(|()| Reply::Done)
                    .map_err(session_error)
            }
            Request::FetchPairing { code } => self
                .session()
                .fetch_pairing(&code)
                .await
                .map(Reply::PairingOffered)
                .map_err(session_error),
            Request::AnswerPairing { code, answer } => self
                .session()
                .answer_pairing(&code, answer)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::CollectPairing { code } => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .collect_pairing(&stranger, &code)
                    .await
                    .map(|answer| Reply::PairingAnswered { answer })
                    .map_err(session_error)
            }
            // P6-01: a sign-in a stranger makes, on the same budget.
            Request::RedeemInvite(redeem) => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self.session().redeem_invite(&stranger, &redeem).await;
                self.logged_in(connection, signed).await
            }
            // An account with a passkey, on the same budget.
            Request::BeginInvitePasskey(begin) => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .begin_invite_passkey(&stranger, &begin)
                    .await
                    .map(Reply::PasskeyRegistrationBegun)
                    .map_err(session_error)
            }
            Request::RedeemInviteWithPasskey(redeem) => {
                let stranger = self.stranger(connection, state, hello);
                let signed = self
                    .session()
                    .redeem_invite_with_passkey(&stranger, &redeem)
                    .await;
                self.logged_in(connection, signed).await
            }
            // A guess at a code, as a redemption is, on the same budget.
            Request::LookupInvite(lookup) => {
                let stranger = self.stranger(connection, state, hello);
                self.session()
                    .look_up_invite(&stranger, &lookup)
                    .await
                    .map(|outcome| Reply::InviteLookup { outcome })
                    .map_err(session_error)
            }
            // P8-04: a paired server's play token, on the same budget.
            Request::RedeemPlayToken(redeem) => {
                let stranger = self.stranger(connection, state, hello);
                match self.session().redeem_play_token(&stranger, &redeem).await {
                    Ok(redeemed) => {
                        // The normal limits for its reads, but held to the
                        // remote sessions' caps and budget as every
                        // connection let in by a pair's session is (Z8-01),
                        // never a session of this server's own; its
                        // sign-ins stay on the strangers' budget.
                        self.remote_signed_in(connection);
                        Ok(Reply::PlayTokenRedeemed(redeemed))
                    }
                    Err(e) => Err(session_error(e)),
                }
            }
            // Everything else needs a session that is live on this
            // endpoint. Each request names its own, so one connection can
            // serve several users at once (§15).
            request => match match known {
                Some(known) if Some(&known.0) == envelope.session.as_ref() => Ok(known),
                _ => {
                    self.authenticate_or_remote(connection, state, envelope.session)
                        .await
                }
            } {
                Ok((session, who)) => {
                    // Locked, only these two (P2-08).
                    let exempt = matches!(
                        request,
                        Request::ActivateProfile | Request::WhoAmI | Request::UnlockProfile { .. }
                    );
                    // Opened with a one-time password: only choosing a new
                    // one, or leaving.
                    let after_reset = matches!(
                        request,
                        Request::ChangePassword(_) | Request::Logout | Request::WhoAmI
                    );
                    // The services see only whether the profile is
                    // unlocked, as this check found it (RFC-016 §3.9).
                    let unlocked = !state.locks.lock().locked(&session);
                    let allowed = if who.password_change_only() && !after_reset {
                        Err(Error::PasswordChangeRequired)
                    } else if exempt || who.password_change_only() || unlocked {
                        Ok(())
                    } else {
                        Err(Error::ProfileLocked)
                    };
                    match allowed {
                        Ok(()) => {
                            self.serve(
                                connection,
                                state,
                                hello,
                                (session, who),
                                unlocked,
                                request,
                                wire.expected_revision,
                            )
                            .await
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            },
        };
        reply.into()
    }

    /// [`Self::authenticate`], refusing a session a one-time password
    /// opened (`PasswordChangeRequired`): what reads artwork and downloads
    /// use, as requests other than choosing a new password do.
    pub(super) async fn authenticate_unrestricted(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        session: Option<SessionId>,
    ) -> Result<(SessionId, Who), Error> {
        let (session, who) = self.authenticate(connection, state, session).await?;
        unrestricted(session, who)
    }

    /// [`Self::authenticate_unrestricted`], a play token's session (P8-04)
    /// included: a playback's own reads, which only the session that
    /// started it may make.
    pub(super) async fn authenticate_unrestricted_or_remote(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        session: Option<SessionId>,
    ) -> Result<(SessionId, Who), Error> {
        let (session, who) = self
            .authenticate_or_remote(connection, state, session)
            .await?;
        unrestricted(session, who)
    }

    /// The user of `session`, if it is live and bound to this connection's
    /// endpoint, and not a play token's (P8-04): a new way in is closed to
    /// such a session unless it says otherwise
    /// ([`Self::authenticate_or_remote`]). Every failure is the same
    /// `Unauthenticated`.
    pub(super) async fn authenticate(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        session: Option<SessionId>,
    ) -> Result<(SessionId, Who), Error> {
        match self
            .authenticate_or_remote(connection, state, session)
            .await?
        {
            (_, Who::Remote(_)) => Err(Error::Unauthenticated),
            local => Ok(local),
        }
    }

    /// [`Self::authenticate`], a play token's session included: for the
    /// requests `serve` holds such a session to ([`remote_ask`]). Whether
    /// its device asks for the user's PIN is noted for the connection's
    /// locks.
    pub(super) async fn authenticate_or_remote(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        session: Option<SessionId>,
    ) -> Result<(SessionId, Who), Error> {
        let session = session.ok_or(Error::Unauthenticated)?;
        let endpoint =
            spoolframe_protocol::EndpointKey::from_bytes(*connection.remote_id().as_bytes());
        match self
            .services
            .auth
            .endpoint_who(session.expose(), &endpoint)
            .await
        {
            Ok(Some(who)) => {
                if matches!(who, Who::Local(_)) {
                    state.peer.note_local();
                }
                state.peer.note_signed_in(Some(&who.log_name()));
                let mut locks = state.locks.lock();
                locks.learn(&session, who.pin_required());
                // Who the connection acts as, for every feature's events;
                // not a session opened only to choose a new password.
                // Noted under the locks, so a switch of profiles beside
                // it is never undone by it.
                if !who.password_change_only() {
                    self.registry.note_user(
                        state.id,
                        &session,
                        who.principal(),
                        locks.locked(&session),
                    );
                }
                drop(locks);
                Ok((session, who))
            }
            Ok(None) => Err(Error::Unauthenticated),
            Err(e) => Err(internal(e)),
        }
    }

    /// Log that the request in `frame` was refused with `error`, if that
    /// is a refusal (finding 46) and the log is not full for this device
    /// ([`crate::refusals`]). The frame is read again, and whose session
    /// it named looked up, only then: a flood costs a counter each.
    pub(super) async fn refused(&self, connection: &Connection, frame: Frame<'_>, error: &Error) {
        // A working invite code with a username taken or not acceptable is
        // a refused redemption too (P6-07, glm E-8); elsewhere those
        // answers are a form's, not refusals.
        let redeeming = matches!(frame, Frame::Rpc(_, "redeem_invite"));
        let kind = match error {
            Error::UsernameTaken | Error::InvalidInput { .. } if redeeming => Kind::SignInFailed,
            Error::Unauthenticated => Kind::Unauthenticated,
            Error::ProfileLocked => Kind::ProfileLocked,
            Error::RecentSignInRequired => Kind::RecentSignInRequired,
            Error::RateLimited { .. } => Kind::RateLimited,
            Error::InvalidCredentials
            | Error::InviteInvalid
            | Error::InviteExpired
            | Error::InviteExhausted => Kind::SignInFailed,
            _ => return,
        };
        let source = connection.remote_id().fmt_short().to_string();
        let auth = &self.services.auth;
        if !auth.refusals().admit(&source, kind, Channel::Quic) {
            return;
        }
        let asked = Asked::of(frame);
        let owner = match &asked.session {
            Some(session) => auth.session_owner(session.expose()).await.ok().flatten(),
            None => None,
        };
        let endpoint =
            spoolframe_protocol::EndpointKey::from_bytes(*connection.remote_id().as_bytes());
        let (kind, reason) = match kind {
            Kind::Unauthenticated => match (&asked.session, &owner) {
                (None, _) if asked.resume => (kind, "device not trusted for that user"),
                (None, _) => (Kind::NoSession, "no session"),
                (Some(_), None) => (kind, "no such session"),
                (Some(_), Some(owner)) if !owner.live => (kind, "session ended"),
                (Some(_), Some(owner)) => match &owner.endpoint_id {
                    None => (kind, "a web session's token"),
                    Some(bound) if *bound != endpoint => (kind, "session bound to another device"),
                    // Live and this device's: what it was refused is a
                    // playback another session started (PB).
                    Some(_) => (kind, "playback is another session's"),
                },
            },
            Kind::SignInFailed if asked.invite => match error {
                Error::InviteExpired => (kind, "invite expired"),
                Error::InviteExhausted => (kind, "invite used up"),
                Error::UsernameTaken => (kind, "username taken"),
                // Its message may quote what was typed: not logged.
                Error::InvalidInput { .. } => (kind, "username or password not acceptable"),
                _ => (kind, "wrong or revoked invite code"),
            },
            Kind::SignInFailed => match (&asked.username, asked.credential) {
                (Some(username), _) => (kind, auth.why_password_refused(username).await),
                (None, Some(credential)) => (kind, credential),
                (None, None) => (kind, "invalid credentials"),
            },
            Kind::ProfileLocked => (kind, "profile locked"),
            Kind::RecentSignInRequired => (kind, "sign-in too old for this change"),
            Kind::RateLimited => (kind, "rate-limited"),
            // Not among the protocol's errors above.
            Kind::NoSession | Kind::Forbidden | Kind::HelloRefused => return,
        };
        refusals::log(&refusals::Refusal {
            kind,
            channel: Channel::Quic,
            request: asked.request,
            source,
            user: asked.username.or(owner.map(|owner| owner.username)),
            reason: reason.to_owned(),
        });
    }

    /// Log that a `Hello` (`frame`, if it could be read whole) was refused
    /// with `error`, unless this device's was logged within the hour
    /// ([`refusals::Refusals::hellos`]). The frame is read again, and the
    /// device looked up, only then.
    pub(super) async fn hello_refused(
        &self,
        connection: &Connection,
        frame: Option<&[u8]>,
        error: &Error,
    ) {
        let source = connection.remote_id().fmt_short().to_string();
        if !self
            .services
            .auth
            .refused_hellos()
            .admit(&source, Kind::HelloRefused, Channel::Quic)
        {
            return;
        }
        let said = frame.map(SaidHello::of).unwrap_or_default();
        let reason = match error {
            Error::Unsupported { .. } => "unsupported protocol revision".to_owned(),
            Error::Malformed { message } => format!("malformed: {}", refusals::bounded(message)),
            other => refusals::bounded(&other.to_string()),
        };
        let device = match self
            .store()
            .device_name(&spoolframe_protocol::EndpointKey::from_bytes(
                *connection.remote_id().as_bytes(),
            ))
            .await
        {
            Ok(device) => device.map(|name| refusals::bounded(&name)),
            Err(e) => {
                tracing::debug!(error = %e, "cannot look the device's name up");
                None
            }
        };
        refusals::log_hello(&refusals::HelloRefusal {
            source,
            device,
            client_protocol: said.protocol_version,
            client: said.client(),
            server_protocol: spoolframe_protocol::PROTOCOL_VERSION,
            server_version: self.info.server_version.clone(),
            reason,
        });
    }

    /// A playback's end as clients see it, counted (P3-14).
    pub(super) fn count_error(&self, error: &Error) {
        let metrics = &self.services.metrics;
        match error {
            Error::PlaybackExpired => metrics.playback_expired.inc(),
            Error::PlaybackFailed { .. } => metrics.playback_failed.inc(),
            _ => {}
        }
    }

    /// A sign-in attempt on `state`'s connection, if it may make one now:
    /// a device that is not signed in draws on the bucket all such devices
    /// share (PX-10); a signed-in one (adding a user) does not. One signed
    /// out is a stranger again while its connection drains (G-14).
    pub(super) fn stranger_attempt(&self, state: &ConnectionState) -> Result<(), Error> {
        if state.peer.signed_in_locally() {
            return Ok(());
        }
        self.services.auth.stranger_attempt().map_err(rate_limited)
    }

    /// A sign-in's answer: done, the connection told it is signed in (as
    /// an account's, or a portable guest's), and the reply that hands the
    /// device its session; else its refusal.
    pub(super) async fn logged_in(
        &self,
        connection: &Connection,
        signed: Result<session::SignedIn, SessionError>,
    ) -> Result<Reply, Error> {
        let signed = signed.map_err(session_error)?;
        if signed.guest {
            self.guest_signed_in(connection);
        } else {
            self.signed_in(connection, signed.token.expose()).await;
        }
        Ok(Reply::LoggedIn {
            session: SessionId::from(signed.token.expose()),
            remembered: signed.remembered,
            password_change_required: signed.password_change_required,
            already_granted: signed.already_granted,
        })
    }

    /// `connection`'s device signed in: each of its connections gets the
    /// normal limits and is told the server's addresses.
    pub(super) async fn signed_in(&self, connection: &Connection, session: &str) {
        // Whose session it is, for the log when the connection closes.
        let user = match self.services.auth.session_owner(session).await {
            Ok(owner) => owner.map(|owner| owner.username),
            Err(e) => {
                tracing::debug!(error = %e, "cannot look up whose session it is");
                None
            }
        };
        for id in self
            .connections
            .signed_in(&connection.remote_id(), user.as_deref(), true)
        {
            self.addresses.tell_stable(id);
        }
    }

    /// `connection`'s device signed in as a portable guest (P7-06): the
    /// normal limits and the server's addresses, as after a sign-in, but
    /// its sign-ins stay on the strangers' budget.
    pub(super) fn guest_signed_in(&self, connection: &Connection) {
        for id in self
            .connections
            .signed_in(&connection.remote_id(), None, false)
        {
            self.addresses.tell_stable(id);
        }
    }

    /// `connection`'s device redeemed a paired server's token: its
    /// connections are held as the pairs' sessions' (Z8-01), and those
    /// raised are told the server's addresses.
    pub(super) fn remote_signed_in(&self, connection: &Connection) {
        let endpoint = connection.remote_id();
        let pairs = self.services.auth.remote_sessions().endpoint_pairs(
            &spoolframe_protocol::EndpointKey::from_bytes(*endpoint.as_bytes()),
        );
        for id in self.connections.remote_signed_in(&endpoint, &pairs) {
            self.addresses.tell_stable(id);
        }
    }
}
