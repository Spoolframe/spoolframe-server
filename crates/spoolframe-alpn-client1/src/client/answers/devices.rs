//! Other devices' answers: their sign-ins approved or denied, ties, and
//! invites.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Devices`] one, in `cx`.
    pub(in crate::client) async fn answer_devices(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx { caller, .. } = cx;
        match request {
            Request::LookupDeviceSignIn { code } => self
                .session()
                .look_up_device_sign_in(&caller, &code)
                .await
                .map(Reply::DeviceSignInRequest)
                .map_err(session_error),
            Request::ApproveDeviceSignIn { code, remember } => self
                .session()
                .approve_device_sign_in(&caller, &code, remember)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // As ApproveDeviceSignIn, for a TV the phone reached itself:
            // approved in advance, the session made when the TV redeems it.
            Request::OfferDeviceSignIn {
                device,
                device_name,
                platform,
                remember,
            } => self
                .session()
                .offer_device_sign_in(&caller, &device, device_name, platform, remember)
                .await
                .map(|offered| Reply::DeviceSignInOffered {
                    request: offered.request,
                    expires_in_ms: offered.expires_in.as_millis() as u64,
                })
                .map_err(session_error),
            Request::DenyDeviceSignIn { code } => self
                .session()
                .deny_device_sign_in(&caller, &code)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // P7-04: each needs a recent sign-in, as every change to how
            // the account is reached does.
            Request::TieBegin => self
                .session()
                .tie_begin(&caller)
                .await
                .map(|begun| Reply::TieChallenge {
                    nonce: begun.nonce,
                    server: spoolframe_protocol::EndpointKey::from_bytes(begun.server),
                    expires_in_secs: begun.lasts.as_secs(),
                })
                .map_err(session_error),
            Request::TieFinish {
                user: portable,
                proof,
            } => self
                .session()
                .tie_finish(&caller, portable, &proof)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            Request::Untie { user: portable } => self
                .session()
                .untie(&caller, portable)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // PX-47: a user leaves this server, after a recent sign-in.
            Request::LeaveServer => self
                .session()
                .leave_server(&caller)
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            // PX-44: the web UI's invite pages, for an admin in an app.
            Request::CreateInvite(create) => self
                .session()
                .create_invite(&caller, &create)
                .await
                .map(Reply::InviteCreated)
                .map_err(session_error),
            Request::ListInvites => self
                .session()
                .list_invites(&caller)
                .await
                .map(|invites| Reply::Invites { invites })
                .map_err(session_error),
            Request::RevokeInvite { id } => self
                .session()
                .revoke_invite(&caller, id.as_str())
                .await
                .map(|()| Reply::Done)
                .map_err(session_error),
            _ => not_answered_after_sign_in(),
        }
    }
}
