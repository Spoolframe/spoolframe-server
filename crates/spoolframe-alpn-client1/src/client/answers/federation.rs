//! The paired servers' answers (P8): hints, grants, pairing and shares.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Federation`] one, in `cx`.
    pub(in crate::client) async fn answer_federation(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx { caller, .. } = cx;
        match request {
            // Experimental (P8-04): a paired server's item, played from
            // there by the device when it reaches it.
            Request::RemoteHints { id } => self
                .session()
                .remote_hints(&caller, &id)
                .await
                .map(Reply::RemoteHints)
                .map_err(session_error),
            // P8-07: with a download, a download token for this device, of
            // that one download.
            Request::RemoteGrant { id, download } => self
                .session()
                .remote_grant(&caller, &id, download.as_ref())
                .await
                .map(Reply::RemoteGranted)
                .map_err(session_error),
            // Experimental (P8-01): only when this connection's Hello named
            // it and the server has it on; an admin's, as CreateInvite is.
            Request::PairServer(pair) => self
                .session()
                .pair_server(&caller, &pair)
                .await
                .map(|server| Reply::ServerPaired { server })
                .map_err(session_error),
            // Experimental (P8-03): as PairServer, which it follows in the
            // QR flow.
            Request::ShareLibraries(share) => self
                .session()
                .share_libraries(&caller, share)
                .await
                .map(|libraries| Reply::LibrariesShared { libraries })
                .map_err(session_error),
            _ => not_answered_after_sign_in(),
        }
    }
}

/// Follow a playback played from a paired server through this one
/// (P8-04): that server's events for it reach the device under this
/// server's handle. Once that server ends its playback (an admin's stop,
/// its idle sweep, a grant revoked), or its connection closes, the
/// playback ends here too, and the device is told. A play does not move
/// to another way of playing mid-play.
pub(in crate::client) async fn follow_remote(
    remote: std::sync::Weak<dyn crate::playback::RemoteOrigin>,
    handle: PlaybackHandle,
    playbacks: Arc<Playbacks>,
    streams: crate::events::EventStreams,
    device: ConnectionId,
) {
    use crate::playback::OriginEvent;
    use spoolframe_protocol::Event;
    let Some(mut events) = remote.upgrade().map(|r| r.events()) else {
        return;
    };
    let (stopped, error) = loop {
        match events.next().await {
            None => return,
            Some(OriginEvent::Share { max_bitrate }) => streams.send(
                device,
                Event::PlaybackShare {
                    handle: handle.clone(),
                    max_bitrate,
                },
            ),
            Some(OriginEvent::Ended { stopped, why }) => break (stopped, why),
        }
    };
    // Ended there while the playback is still here: not by its end here.
    if remote.upgrade().is_none() {
        return;
    }
    tracing::info!(handle = %handle.as_str(), %error, "the paired server a playback plays from ended it; it ends");
    let why = crate::playback::EndReason::Failed(spoolframe_services::vod::ORIGIN_GONE.into());
    // Stopped there is stopped here: the device does not start it again.
    if stopped {
        playbacks.end_stopped(&handle, why);
    } else {
        playbacks.end(&handle, why);
    }
    streams.send(
        device,
        Event::PlaybackEnded {
            error: playback_refusal(playbacks.gone(handle.as_str())),
            handle,
        },
    );
}
