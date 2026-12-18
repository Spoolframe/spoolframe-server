//! An admin's invites (PX-44), and a paired server's pairing, shares,
//! hints and grants (P8-01, P8-03, P8-04, P8-07): the ways another person
//! or server is let in.

use spoolframe_protocol::federation::{
    PairServer, PeerServer, RemoteGranted, RemoteHints, ShareLibraries,
};
use spoolframe_protocol::invite_admin::{
    CreateInvite, InviteCreated, InviteCreator, InviteSummary,
};
use spoolframe_types::{LibraryId, MediaId};

use super::{SessionError, SessionService, admin, internal, recently_signed_in, traced};
use crate::context::Caller;

impl SessionService<'_> {
    /// How the device may reach a paired server's item itself (P8-04):
    /// only for an item this server serves the caller now.
    pub async fn remote_hints(
        &self,
        caller: &Caller,
        id: &MediaId,
    ) -> Result<RemoteHints, SessionError> {
        // In the caller's scope, as the item is served them.
        let hints = traced("remote_hints", async move {
            let federation = self.federation(caller.negotiated.federated, "remote_hints")?;
            self.services.catalog.item(id).await?;
            let routed = federation
                .remote_peer(id)
                .await
                .map_err(SessionError::Assert)?;
            Ok(federation.remote_hints(routed.peer()).await)
        });
        crate::catalog::scope::within_shared(caller.hidden.clone(), hints).await
    }

    /// A token for `caller`'s device of a paired server's item: to play
    /// it (P8-04), or, with `download`, to read that one download (P8-07).
    pub async fn remote_grant(
        &self,
        caller: &Caller,
        id: &MediaId,
        download: Option<&spoolframe_protocol::DownloadId>,
    ) -> Result<RemoteGranted, SessionError> {
        // In the caller's scope, as the item is served them.
        let granted = traced("remote_grant", async move {
            let federation = self.federation(caller.negotiated.federated, "remote_grant")?;
            self.services.catalog.item(id).await?;
            match download {
                Some(download) => {
                    federation
                        .grant_download(&caller.who, id, download, caller.device)
                        .await
                }
                None => federation.grant_play(&caller.who, id, caller.device).await,
            }
            .map_err(SessionError::Proxy)
        });
        crate::catalog::scope::within_shared(caller.hidden.clone(), granted).await
    }

    /// Pair with the server `pair`'s link names (P8-01): an admin's, as
    /// creating an invite is.
    pub async fn pair_server(
        &self,
        caller: &Caller,
        pair: &PairServer,
    ) -> Result<PeerServer, SessionError> {
        traced("pair_server", async move {
            let federation = self.federation(caller.negotiated.federated, "pair_server")?;
            let user = admin(caller)?;
            recently_signed_in(user, self.store().now())?;
            let peer = federation
                .redeem_link(&pair.link, &user.username)
                .await
                .map_err(SessionError::Pair)?;
            Ok(PeerServer {
                fingerprint: peer.endpoint_id.fingerprint(),
                name: peer.display_name,
                server_id: peer.server_id,
                endpoint_id: peer.endpoint_id,
            })
        })
        .await
    }

    /// Share libraries with a paired server (P8-03), as pairing follows in
    /// the QR flow: the libraries shared.
    pub async fn share_libraries(
        &self,
        caller: &Caller,
        share: ShareLibraries,
    ) -> Result<Vec<LibraryId>, SessionError> {
        traced("share_libraries", async move {
            let federation = self.federation(caller.negotiated.federated, "share_libraries")?;
            let user = admin(caller)?;
            recently_signed_in(user, self.store().now())?;
            let share = share.within_bounds();
            // `ShareLibraries` keeps its id as text: one that is not a
            // server id is no pair's, `NotFound` as it always was.
            let peer = federation
                .live_peer_named(&share.server_id)
                .await
                .map_err(internal)?
                .ok_or_else(|| {
                    SessionError::NotFound(format!("paired server {}", share.server_id))
                })?;
            let grants = federation
                .share(&peer.id, &share.libraries, &user.username)
                .await
                .map_err(SessionError::Share)?;
            Ok(grants.into_iter().map(|g| g.library).collect())
        })
        .await
    }

    /// PX-44: the web UI's invite pages, for an admin in an app. The role
    /// first, so a consumer is told `AdminRequired`, not asked to confirm;
    /// then the same recent confirmation the web UI's `recent_admin` asks
    /// for creating and revoking.
    pub async fn create_invite(
        &self,
        caller: &Caller,
        create: &CreateInvite,
    ) -> Result<InviteCreated, SessionError> {
        traced("create_invite", async move {
            let user = admin(caller)?;
            recently_signed_in(user, self.store().now())?;
            let origin = crate::store::invites::InviteOrigin::Device {
                endpoint_id: spoolframe_protocol::EndpointKey::from_bytes(
                    *caller.device.as_bytes(),
                ),
                name: caller.client.device_name.clone(),
                platform: caller.client.platform,
            };
            let request = crate::invites::InviteRequest {
                kind: create.kind.try_into().map_err(|()| {
                    SessionError::Invalid("use create-user, portable-account or federation".into())
                })?,
                note: create.note.as_deref(),
                uses: create.uses,
                expires_secs: create.expires_in_secs,
                role: create.role,
            };
            // P8-01: a `federation` one only for a client that named the
            // experimental feature, on a server that has it on.
            let created = crate::invites::create(
                self.store(),
                request,
                &user.username,
                &origin,
                caller.negotiated.federated,
            )
            .await
            .map_err(SessionError::CreateInvite)?;
            let server = crate::invites::server_link(
                spoolframe_kernel::identity::endpoint_key(&self.desk.id),
                self.desk.name.get(),
                Some(self.desk.told.clone()),
            )
            .await;
            let invite = created.invite(server);
            Ok(InviteCreated {
                code: created.code.shown(),
                link: invite.link(),
                share_link: invite.share_link(),
                invite: invite_summary(created.record),
            })
        })
        .await
    }

    /// The live invites, for an admin.
    pub async fn list_invites(&self, caller: &Caller) -> Result<Vec<InviteSummary>, SessionError> {
        traced("list_invites", async move {
            admin(caller)?;
            let invites = self.store().live_invites().await?;
            Ok(invites.into_iter().map(invite_summary).collect())
        })
        .await
    }

    /// Revoke live invite `id`, for an admin who signed in lately.
    pub async fn revoke_invite(&self, caller: &Caller, id: &str) -> Result<(), SessionError> {
        traced("revoke_invite", async move {
            let user = admin(caller)?;
            recently_signed_in(user, self.store().now())?;
            match self
                .store()
                .revoke_invite(&spoolframe_protocol::InviteId::from(id))
                .await
            {
                Ok(()) => {
                    tracing::info!(%id, by = %user.username, "invite revoked, in an app");
                    Ok(())
                }
                Err(crate::store::invites::InviteError::NoSuchInvite(_)) => {
                    Err(SessionError::NotFound("live invite".into()))
                }
                Err(e) => Err(internal(e)),
            }
        })
        .await
    }
}

/// An invite as the apps list it (PX-44): who made it by their display
/// name, and where.
fn invite_summary(record: crate::store::invites::InviteRecord) -> InviteSummary {
    use crate::store::invites::InviteOrigin as Origin;
    use spoolframe_protocol::invite_admin::InviteOrigin;
    let created_from = match record.origin {
        Origin::Web => InviteOrigin::WebAdmin,
        Origin::Cli => InviteOrigin::Cli,
        Origin::Device {
            endpoint_id,
            name,
            platform,
        } => InviteOrigin::Device {
            endpoint_id,
            name,
            platform,
        },
    };
    // The CLI signs in as no one: its invites say so in `created_by`.
    let created_by = match created_from {
        InviteOrigin::Cli => InviteCreator {
            username: None,
            display_name: record.created_by,
        },
        _ => InviteCreator {
            display_name: record
                .created_by_display_name
                .unwrap_or_else(|| record.created_by.clone()),
            username: Some(record.created_by),
        },
    };
    InviteSummary {
        id: record.id,
        kind: record.kind.into(),
        note: record.note,
        role: record.role,
        uses: record.uses,
        uses_left: record.uses_left,
        expires_at: record.expires_at,
        created_at: record.created_at,
        created_by,
        created_from,
    }
}
