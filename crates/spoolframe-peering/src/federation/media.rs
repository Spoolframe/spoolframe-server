//! The side a library is shared with (SB) on the media path (P8-04): where
//! a paired server is, for the device to dial, and a token for the device
//! that reached it.
//!
//! The device decides direct or proxy, not this server: what SB's route to
//! SA says nothing of the device's. So SB tells where SA is, from its own
//! record of the pair, and whether SB holds a connection to it now, or
//! made one now (FD-118); the device dials SA with a short budget, and
//! asks for a token only once it reached SA. With SA offline to SB, no
//! assertion can reach SA either: the grant is refused.

use spoolframe_protocol::federation::RemoteHints;
use spoolframe_types::MediaId;

use super::{AssertError, Federation};
use crate::store::federation::PeerRecord;

/// A paired server's item, routed: the live pair it is from, with the item
/// as this server names it (`fed:`) and as that server does. Made only by
/// [`Federation::remote_peer`], from the item alone, so an assertion can
/// never name one pair and another pair's item.
///
/// It is read, but nothing outside this module builds one:
///
/// ```
/// fn read(routed: &spoolframe_peering::federation::RemoteItem) -> &spoolframe_types::MediaId {
///     let _: &spoolframe_kernel::store::federation::PeerRecord = routed.peer();
///     routed.remote()
/// }
/// ```
///
/// ```compile_fail
/// fn forge(
///     peer: spoolframe_kernel::store::federation::PeerRecord,
///     item: spoolframe_types::MediaId,
/// ) -> spoolframe_peering::federation::RemoteItem {
///     spoolframe_peering::federation::RemoteItem {
///         peer,
///         item: item.clone(),
///         remote: item,
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct RemoteItem {
    peer: PeerRecord,
    item: MediaId,
    remote: MediaId,
}

impl RemoteItem {
    /// The live pair the item is from.
    pub fn peer(&self) -> &PeerRecord {
        &self.peer
    }

    /// The item by this server's `fed:` id.
    pub fn item(&self) -> &MediaId {
        &self.item
    }

    /// The item by its own server's id.
    pub fn remote(&self) -> &MediaId {
        &self.remote
    }
}

impl Federation {
    /// `item` (a `fed:` id) routed to the live pair it is from.
    pub async fn remote_peer(&self, item: &MediaId) -> Result<RemoteItem, AssertError> {
        let (origin, remote) = item
            .remote()
            .ok_or_else(|| AssertError::NotFederated(item.clone()))?;
        let peer = self
            .live_peer_by_server_id(&origin)
            .await?
            .ok_or_else(|| AssertError::NotPaired(origin.clone()))?;
        Ok(RemoteItem {
            peer,
            item: item.clone(),
            remote,
        })
    }

    /// Where `peer`, a live pair, may be dialled, for a play or a
    /// download of its item: online if this server holds a link to it.
    /// With none, the pair is dialled first, and waited for at most
    /// [`PLAY_DIAL_WAIT`](super::PLAY_DIAL_WAIT) (FD-118); one not reached
    /// lately is offline at once.
    pub async fn remote_hints(&self, peer: &PeerRecord) -> RemoteHints {
        let online = self.link_for_play(peer).await.is_some();
        RemoteHints {
            server_id: peer.server_id.clone(),
            endpoint_id: peer.endpoint_id,
            addrs: peer.addrs.clone(),
            // A device dials these: none on a host that is not public
            // (M8-07), a pair's kept before that check among them.
            relays: peer
                .relays
                .iter()
                .filter(|r| self.relay_hosts.allow(r))
                .cloned()
                .collect(),
            online,
        }
    }
}
