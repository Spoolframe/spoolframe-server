//! A signed-in request served: its caller built, the gates every request
//! passes, and the dispatch to the answer.

use super::*;

/// The class a client downloads for (PX-38), if its platform has
/// downloads; else `Unsupported`, saying which.
pub(super) fn downloads_offered(
    hello: &spoolframe_protocol::Hello,
) -> Result<crate::downloads::DeviceClass, Error> {
    spoolframe_services::download::offered(hello.platform).map_err(download_service_error)
}

impl ClientProtocol {
    /// Federation for `who`'s requests on a connection that said `hello`:
    /// only when the Hello named the experimental feature, and only for
    /// this server's own accounts. A portable account is a guest here, and
    /// a paired server vouches for no guest (P8-04): shown its libraries,
    /// it could browse what it can never play. It sees this server as if
    /// it had no pairs. A paired server's token's session keeps what the
    /// Hello gives it; its token limits it to its one item.
    pub(super) fn federation_for(
        &self,
        hello: &Hello,
        who: &Who,
    ) -> Option<&Arc<crate::federation::Federation>> {
        match who {
            Who::Portable(_) => None,
            Who::Local(_) | Who::Remote(_) => self.federation_named(hello),
        }
    }

    /// A request of `who`'s in `session`, checked, as services take it
    /// (RFC-016 §3.2): built once per request, after its session is
    /// authenticated and its locks allow it; `unlocked`, as that check
    /// found its profile.
    pub(super) fn caller(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &Hello,
        (session, who): (&SessionId, &Who),
        unlocked: bool,
    ) -> context::Caller {
        context::Caller {
            who: who.clone(),
            session: session.clone(),
            device: connection.remote_id(),
            origin: state.id,
            unlocked,
            client: client_info(hello),
            negotiated: context::Negotiated {
                federated: self.federation_for(hello, who).is_some(),
                meta_libraries: self.features.has(state.id, Feature::MetaLibraries),
                capabilities: state.capabilities.get().cloned().flatten(),
            },
            hidden: Arc::new(self.services.sharing.hidden_from(&who.actor())),
        }
    }

    /// Whether paired server session `session`'s item, of `remote`, is
    /// still in the library its token was for (F8-04): a PMS moves an
    /// item between its sections without the catalog being replaced,
    /// which is all that ends sessions at once. Asked of this server's
    /// federation, whatever the client's hello names (C8-03): the feature
    /// decides what a client is shown, not what a session may do. Moved,
    /// the session ends; unplaced now, the request is refused, as a
    /// redemption is.
    pub(super) async fn still_placed(
        &self,
        session: &SessionId,
        remote: &crate::remote_sessions::RemoteSessionUser,
    ) -> Result<(), Error> {
        // Only a federation opens such a session: with none, it does
        // nothing.
        let federation = self
            .services
            .federation
            .as_ref()
            .ok_or(Error::Unauthenticated)?;
        match federation
            .shared_in(&remote.peer, &remote.item, &remote.library)
            .await
        {
            Some(true) => Ok(()),
            Some(false) => {
                self.services
                    .auth
                    .end_remote_session(session.expose(), "its item left its library");
                Err(Error::Unauthenticated)
            }
            None => Err(Error::Unavailable {
                message: "the item cannot be looked up now".into(),
            }),
        }
    }

    /// A request in a checked session, served the catalog without the
    /// sources hidden from its person (P9-12, [`crate::catalog::scope`]):
    /// the catalog's requests by their service, which enters that scope
    /// from the caller, and the rest in the scope entered here.
    #[expect(
        clippy::too_many_arguments,
        reason = "the call sites name each part; a struct would only repeat them"
    )]
    pub(super) async fn serve(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &spoolframe_protocol::Hello,
        (session, who): (SessionId, Who),
        unlocked: bool,
        request: Request,
        expected_revision: Option<u64>,
    ) -> Result<Reply, Error> {
        // What services take (RFC-016 §3.2), with the sources hidden from
        // its person.
        let caller = self.caller(connection, state, hello, (&session, &who), unlocked);
        // RFC-007: an item the connection is told of when it changes in
        // Plex, once it was served: one refused (a library hidden from
        // its person) is not, or its changes would tell what it is.
        let item = match &request {
            Request::Item { id } => Some(id.clone()),
            _ => None,
        };
        // So is an item whose subtitle timings a request asks after: only
        // once it was served, or a refused one is told of its timings.
        let heard = subtitle_heard(&request).cloned();
        // The catalog's and a playback's services enter the scope
        // themselves, from the caller; the requests not yet extracted are
        // served in it here.
        let scope =
            (classify::of(&request).scope == classify::Scope::Here).then(|| caller.hidden.clone());
        // Boxed: the requests' future is large, and the scope holds it.
        let serving = Box::pin(self.serve_scoped(
            Cx {
                connection,
                state,
                hello,
                caller,
                session,
                who,
                expected_revision,
            },
            request,
        ));
        let served = match scope {
            Some(hidden) => crate::catalog::scope::within_shared(hidden, serving).await,
            None => serving.await,
        };
        // Noted with its library, as the read just made placed it: no
        // request now, and telling of it later needs none either. One
        // not placed is not noted.
        if let (Some(id), Ok(Reply::Item { .. })) = (&item, &served)
            && self.features.has(state.id, Feature::CatalogChanges)
            && let Some(library) = self
                .services
                .live
                .as_ref()
                .and_then(|live| live.composite())
                .and_then(|composite| composite.known_library_of(id))
        {
            self.item_listeners.note(state.id, id, library);
        }
        if let (Some(id), Ok(_)) = (&heard, &served) {
            self.subtitle_listeners.note(state.id, id, ());
        }
        served
    }

    pub(super) async fn serve_scoped(&self, cx: Cx<'_>, request: Request) -> Result<Reply, Error> {
        let Cx {
            connection,
            state,
            hello,
            caller,
            session,
            who,
            expected_revision,
        } = cx;
        // Experimental (P8-02): a paired server's libraries, items and
        // `fed:` ids only for a client that named the feature, and only for
        // this server's own accounts; a portable account, or a client that
        // did not name it, sees this server as if it had no pairs.
        let federation = self.federation_for(hello, &who);
        // One boundary for every request (L1): a client that did not name
        // the feature, or a portable account, never reaches a paired server's item, library or
        // image by its id either, whatever the request.
        if federation.is_none() && spoolframe_protocol::federation::names_federated(&request) {
            return Err(Error::NotFound {
                what: "a paired server's item".into(),
            });
        }
        // P9-12: a meta library is only for a client that named the
        // feature; to any other, a `meta:` id names nothing.
        if !self.features.has(state.id, Feature::MetaLibraries)
            && spoolframe_protocol::meta_libraries::names_meta(&request)
        {
            return Err(Error::NotFound {
                what: "a meta library".into(),
            });
        }
        // A paired server's token's session (P8-04, P8-07) reaches its one
        // item's playback, or its download, and nothing else; and what it
        // asks of the item by its id, it asks only while the item is in
        // the library its token was for (F8-04): every such request, a
        // subtitle timing's change as much as a start (X8-03), so one
        // added later is held the same. A playback or download it holds
        // already is checked where each is served.
        if let Who::Remote(remote) = &who {
            match remote_ask(&request).and_then(|ask| crate::remote_sessions::allows(remote, &ask))
            {
                None => return Err(Error::Unauthenticated),
                // In the person's scope whatever the request: a catalog
                // request's is entered only by its service.
                Some(Reach::Item) => {
                    crate::catalog::scope::within_shared(
                        caller.hidden.clone(),
                        self.still_placed(&session, remote),
                    )
                    .await?
                }
                Some(Reach::Held) => {}
            }
        }
        // Every connection is told of the changes to the playlists each
        // user it acts as sees, and of their downloads and likes (the
        // subtitle timings: once served, in `serve`).
        self.playlist_listeners.note(state.id);
        self.download_listeners.note(state.id);
        let class = classify::of(&request);
        let needs_downloads = match class.downloads {
            classify::DownloadsGate::Offered => true,
            classify::DownloadsGate::OfferedUnlessRemote => !matches!(who, Who::Remote(_)),
            classify::DownloadsGate::None | classify::DownloadsGate::OwnItemsOffered => false,
        };
        if needs_downloads {
            downloads_offered(hello)?;
        }
        if let Some(id) = addon_item(&request) {
            downloads_offered(hello)?;
            if id.remote().is_some() {
                return Err(Error::Unsupported {
                    request: "download add-ons of a paired server's item".into(),
                });
            }
        }
        if federation.is_some() {
            self.federation_listeners.note(state.id);
        }
        if federation.is_none() && class.rows == classify::Rows::Federated {
            return Err(Error::Unsupported {
                request: format!(
                    "a paired server's rows or progress without {}",
                    spoolframe_protocol::experimental::FEDERATION
                ),
            });
        }
        // A request about a playback says which in its span, and links to
        // the playback's start.
        if let Some(handle) = playback_of(&request)
            && let Some(trace) = self.services.playbacks.traced(handle)
        {
            trace.mark(&tracing::Span::current());
        }
        let cx = Cx {
            connection,
            state,
            hello,
            caller,
            session,
            who,
            expected_revision,
        };
        match class.service {
            classify::Service::Account => self.answer_account(cx, request).await,
            classify::Service::Catalog => self.answer_catalog(cx, request).await,
            classify::Service::Vod => self.answer_vod(cx, request).await,
            classify::Service::Federation => self.answer_federation(cx, request).await,
            classify::Service::Devices => self.answer_devices(cx, request).await,
            classify::Service::Downloads => self.answer_downloads(cx, request).await,
            // Answered before the session check, or not known here.
            classify::Service::PreAuth => answers::not_answered_after_sign_in(),
        }
    }
}
