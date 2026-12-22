//! Federation (P8-01): the `federation_*` methods,
//! over [`crate::federation::Federation`]. Experimental: without it
//! (`experimental.federation` off) each is `NOT_CONFIGURED`.

use jsonrpsee::Extensions;
use jsonrpsee::core::{RpcResult, async_trait};
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::json;
use spoolframe_admin_api::{
    ExpectedKey, FederationApiServer, GrantEntry, PairLookup, PeerDetail, PeerEntry, PeerKey,
    PlayDay, ReceivedLibrary, WithdrawnLibrary, error_code,
};
use spoolframe_federation::DialError;
use spoolframe_protocol::federation::{PairingRefused, server_name};
use spoolframe_protocol::fingerprint;

use super::{AdminApi, error, internal};
use crate::federation::{Federation, PairError, ReplicaError, ShareError};
use crate::store::federation::{MAX_HELD_KEYS, PeerError, PeerId, PeerRecord};
use crate::store::federation_grants::GrantRecord;

impl AdminApi {
    /// Federation, or why there is none. Gated on the server's switch
    /// alone: the admin API has no `Hello` to name experimental features
    /// in, and its callers are this server's own web UI and CLI, built
    /// with it. The client protocol also asks that the app named the
    /// feature (`federation_for`), as apps of other builds connect there.
    pub(super) fn federation(&self) -> RpcResult<&Federation> {
        self.federation.as_deref().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "federation is experimental and off: set experimental.federation and restart",
            )
        })
    }

    /// What changes a pair asks first, in this order: an admin signed in
    /// recently, federation on, and who the change is by, as a pair keeps
    /// it ([`AdminApi::maker`]).
    async fn pair_change(&self, ext: &Extensions) -> RpcResult<(&Federation, String)> {
        let caller = self.recent_admin(ext).await?;
        let federation = self.federation()?;
        let (by, _) = self.maker(ext, caller).await?;
        Ok((federation, by))
    }

    /// What changes only what this server shows of a pair asks first: an
    /// admin, signed in at any time, federation on, and who the change is
    /// by. No recent sign-in: it reaches no other server and opens
    /// nothing, as `peer_refresh`.
    async fn pair_setting(&self, ext: &Extensions) -> RpcResult<(&Federation, String)> {
        let caller = self.admin(ext).await?;
        let federation = self.federation()?;
        let (by, _) = self.maker(ext, caller).await?;
        Ok((federation, by))
    }

    async fn peer_entry(&self, federation: &Federation, peer: PeerRecord) -> RpcResult<PeerEntry> {
        let live = peer.live();
        let (held, expected) = if live {
            (
                federation.held_keys(&peer.id).await.map_err(internal)?,
                federation.expected_key(&peer.id).await.map_err(internal)?,
            )
        } else {
            (Vec::new(), None)
        };
        let waiting = held.iter().filter(|k| k.rejected_at.is_none()).count();
        let (here, there) = federation.play_counts(&peer.id).await.map_err(internal)?;
        Ok(PeerEntry {
            fingerprint: peer.endpoint_id.fingerprint(),
            connected: live && federation.connected(&peer.endpoint_id),
            last_sync: federation
                .last_sync(&peer.server_id)
                .await
                .map_err(internal)?,
            plays_here: here.plays,
            plays_there: there.plays,
            refused_here: here.refused,
            refused_there: there.refused,
            direct_here: here.direct(),
            proxied_here: here.proxied,
            proxied_there: there.proxied,
            held_keys: held
                .into_iter()
                .map(|key| PeerKey {
                    fingerprint: key.endpoint_id.fingerprint(),
                    endpoint_id: key.endpoint_id.to_string(),
                    first_seen: key.first_seen,
                    last_seen: key.last_seen,
                    rejected_at: key.rejected_at,
                })
                .collect(),
            held_keys_full: i64::try_from(waiting).unwrap_or(i64::MAX) >= MAX_HELD_KEYS,
            expected_key: expected.map(|e| ExpectedKey {
                fingerprint: e.fingerprint,
                expected_at: e.expected_at,
                expected_by: e.expected_by,
            }),
            name: peer.name().to_owned(),
            id: peer.id.into(),
            remote_name: peer.display_name,
            alias: peer.alias,
            home_row: peer.home_row,
            server_id: peer.server_id.into(),
            endpoint_id: peer.endpoint_id.into(),
            paired_by: peer.paired_by,
            invite_id: peer
                .invite_id
                .map(spoolframe_protocol::InviteId::into_string),
            paired_at: peer.paired_at,
            revoked_at: peer.revoked_at,
        })
    }
}

/// A pairing's refusal, as `PAIRING_REFUSED`'s `data.reason`.
fn refused(reason: &str, message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(
        error_code::PAIRING_REFUSED,
        message.into(),
        Some(json!({ "reason": reason })),
    )
}

fn pair_error(e: PairError) -> ErrorObjectOwned {
    let message = e.to_string();
    match e {
        PairError::NotALink | PairError::NoCode | PairError::WrongKind | PairError::Itself => {
            error(error_code::INVALID_INPUT, message)
        }
        PairError::Starting => error(error_code::NOT_CONFIGURED, message),
        PairError::AlreadyPaired => refused(PairingRefused::AlreadyPaired.name(), message),
        PairError::KeyHeld => refused(PairingRefused::KeyHeld.name(), message),
        PairError::Dial(DialError::Refused(PairingRefused::RateLimited { retry_after_secs })) => {
            ErrorObjectOwned::owned(
                error_code::RATE_LIMITED,
                message,
                Some(json!({ "retryAfterMs": retry_after_secs.saturating_mul(1000) })),
            )
        }
        PairError::Dial(DialError::Refused(reason)) => refused(reason.name(), message),
        PairError::Dial(_) | PairError::Unexpected(_) => error(error_code::UNAVAILABLE, message),
        PairError::Store(e) => internal(e),
    }
}

/// `typed` as a pair's alias: trimmed, `None` when blank. One that
/// [`server_name`] would change, as too long or with a control character,
/// is refused, not cut: the admin sees what they typed kept or refused.
fn alias(typed: Option<String>) -> RpcResult<Option<String>> {
    let Some(typed) = typed.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if server_name(typed.to_owned()) != typed {
        return Err(error(
            error_code::INVALID_INPUT,
            "a server's name here is at most 128 characters, none of them a line break or \
             other control character",
        ));
    }
    Ok(Some(typed.to_owned()))
}

fn grant_entry(grant: GrantRecord) -> GrantEntry {
    GrantEntry {
        peer: grant.peer.into(),
        library: grant.library.to_string(),
        granted_by: grant.granted_by,
        granted_at: grant.granted_at,
    }
}

pub(super) fn share_error(e: ShareError) -> ErrorObjectOwned {
    match e {
        ShareError::NoSuchPeer(_) => error(error_code::NO_SUCH_PEER, e.to_string()),
        ShareError::NoSuchLibrary(_) => error(error_code::INVALID_INPUT, e.to_string()),
        ShareError::Catalog(e) => error(error_code::UNAVAILABLE, e.to_string()),
        ShareError::Store(e) => internal(e),
    }
}

/// The live pair `id`, or `NO_SUCH_PEER`.
async fn live_peer(federation: &Federation, id: &PeerId) -> RpcResult<PeerRecord> {
    federation
        .peer(id)
        .await
        .map_err(internal)?
        .filter(PeerRecord::live)
        .ok_or_else(|| error(error_code::NO_SUCH_PEER, "no server paired by that id"))
}

fn replica_error(e: ReplicaError) -> ErrorObjectOwned {
    match e {
        ReplicaError::NoSuchPeer(_) => error(error_code::NO_SUCH_PEER, e.to_string()),
        ReplicaError::Dial(_)
        | ReplicaError::NotPaired(_)
        | ReplicaError::OtherServer(_)
        | ReplicaError::Moved
        | ReplicaError::TooLarge { .. }
        | ReplicaError::TooSlow(_) => error(error_code::UNAVAILABLE, e.to_string()),
        ReplicaError::Store(e) => internal(e),
    }
}

/// The held key an admin named, as the JSON carries it: text that is not
/// a key is no held key's, refused as one that is not held, as the store
/// refused it before the key was typed.
fn held_key(endpoint_id: &str) -> RpcResult<spoolframe_protocol::EndpointKey> {
    endpoint_id
        .parse()
        .map_err(|_| peer_error(PeerError::KeyNotHeld))
}

fn peer_error(e: PeerError) -> ErrorObjectOwned {
    match e {
        PeerError::NoSuchPeer(_) => error(error_code::NO_SUCH_PEER, e.to_string()),
        PeerError::KeyNotHeld => error(error_code::KEY_NOT_HELD, e.to_string()),
        PeerError::KeyIsPinned => error(error_code::INVALID_INPUT, e.to_string()),
        PeerError::AlreadyPaired => refused(
            PairingRefused::AlreadyPaired.name(),
            "that key is another pair's",
        ),
        PeerError::Store(e) => internal(e),
    }
}

#[async_trait]
impl FederationApiServer for AdminApi {
    async fn peer_list(&self, ext: &Extensions) -> RpcResult<Vec<PeerEntry>> {
        self.admin(ext).await?;
        let federation = self.federation()?;
        let peers = federation.peers().await.map_err(internal)?;
        let mut entries = Vec::with_capacity(peers.len());
        for peer in peers {
            entries.push(self.peer_entry(federation, peer).await?);
        }
        Ok(entries)
    }

    async fn redeem(&self, ext: &Extensions, link: String) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_change(ext).await?;
        let peer = federation
            .redeem_link(&link, &by)
            .await
            .map_err(pair_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn look_up(&self, ext: &Extensions, link: String) -> RpcResult<PairLookup> {
        // As `redeem`: it dials out and spends the other server's
        // strangers' budget.
        self.recent_admin(ext).await?;
        let found = self
            .federation()?
            .look_up_link(&link)
            .await
            .map_err(pair_error)?;
        Ok(PairLookup {
            name: found.name,
            server_id: found.server_id.into(),
            fingerprint: found.fingerprint,
            inviter: found.inviter,
            expires_at: found.expires_at,
        })
    }

    async fn peer_detail(&self, ext: &Extensions, id: String) -> RpcResult<PeerDetail> {
        self.admin(ext).await?;
        let federation = self.federation()?;
        let peer = federation
            .peer(&PeerId::from(id))
            .await
            .map_err(internal)?
            .ok_or_else(|| error(error_code::NO_SUCH_PEER, "no server paired by that id"))?;
        let page = federation.peer_page(&peer).await.map_err(internal)?;
        Ok(PeerDetail {
            peer: self.peer_entry(federation, peer).await?,
            last_seen: page.last_seen,
            identity_refused_at: page.identity_refused_at,
            received: page
                .received
                .into_iter()
                .map(|l| ReceivedLibrary {
                    id: l.library.to_string(),
                    title: l.title,
                    kind: l.kind,
                    items: l.items,
                    revision: u64::try_from(l.revision).unwrap_or_default(),
                    synced_at: l.synced_at,
                })
                .collect(),
            cached_bytes: page.cached_bytes,
            withdrawn: page
                .withdrawn
                .into_iter()
                .map(|(id, title, withdrawn_at)| WithdrawnLibrary {
                    id,
                    title,
                    withdrawn_at,
                })
                .collect(),
            week: page
                .week
                .into_iter()
                .map(|d| PlayDay {
                    day: d.day,
                    plays_here: d.here,
                    proxied_here: d.proxied_here,
                    plays_there: d.there,
                    proxied_there: d.proxied_there,
                })
                .collect(),
        })
    }

    async fn peer_revoke(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        let (federation, by) = self.pair_change(ext).await?;
        match federation
            .unpair(&PeerId::from(id), &by)
            .await
            .map_err(internal)?
        {
            Some(_) => Ok(()),
            None => Err(error(
                error_code::NO_SUCH_PEER,
                "no server paired by that id",
            )),
        }
    }

    async fn key_confirm(
        &self,
        ext: &Extensions,
        id: String,
        endpoint_id: String,
    ) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_change(ext).await?;
        let peer = federation
            .confirm_key(&PeerId::from(id), &held_key(&endpoint_id)?, &by)
            .await
            .map_err(peer_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn key_reject(
        &self,
        ext: &Extensions,
        id: String,
        endpoint_id: String,
    ) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_change(ext).await?;
        let peer = federation
            .reject_key(&PeerId::from(id), &held_key(&endpoint_id)?, &by)
            .await
            .map_err(peer_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn key_expect(
        &self,
        ext: &Extensions,
        id: String,
        fingerprint: Option<String>,
    ) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_change(ext).await?;
        let fingerprint = fingerprint
            .map(|typed| {
                fingerprint::parse(&typed).ok_or_else(|| {
                    error(
                        error_code::INVALID_INPUT,
                        "that is not a key's fingerprint: sixteen letters and digits, as \
                         K7QX-3MPA-9TRD-WF2H",
                    )
                })
            })
            .transpose()?;
        let peer = federation
            .expect_key(&PeerId::from(id), fingerprint.as_deref(), &by)
            .await
            .map_err(peer_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn peer_rename(
        &self,
        ext: &Extensions,
        id: String,
        alias: Option<String>,
    ) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_setting(ext).await?;
        let alias = self::alias(alias)?;
        let peer = federation
            .rename(&PeerId::from(id), alias.as_deref(), &by)
            .await
            .map_err(peer_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn peer_home_row(
        &self,
        ext: &Extensions,
        id: String,
        shown: bool,
    ) -> RpcResult<PeerEntry> {
        let (federation, by) = self.pair_setting(ext).await?;
        let peer = federation
            .show_home_row(&PeerId::from(id), shown, &by)
            .await
            .map_err(peer_error)?;
        self.peer_entry(federation, peer).await
    }

    async fn peer_grant_list(&self, ext: &Extensions, peer: String) -> RpcResult<Vec<GrantEntry>> {
        self.admin(ext).await?;
        let federation = self.federation()?;
        let peer = live_peer(federation, &PeerId::from(peer)).await?;
        let grants = federation.grants(&peer.id).await.map_err(internal)?;
        Ok(grants.into_iter().map(grant_entry).collect())
    }

    async fn peer_grant_add(
        &self,
        ext: &Extensions,
        peer: String,
        library: String,
    ) -> RpcResult<GrantEntry> {
        let (federation, by) = self.pair_change(ext).await?;
        let library = library
            .parse()
            .map_err(|_| error(error_code::INVALID_INPUT, format!("no library {library}")))?;
        // Not while a source is added or removed.
        let _sources = self.changing_sources().await;
        let mut grants = federation
            .share(&PeerId::from(peer), &[library], &by)
            .await
            .map_err(share_error)?;
        Ok(grant_entry(grants.remove(0)))
    }

    async fn peer_grant_revoke(
        &self,
        ext: &Extensions,
        peer: String,
        library: String,
    ) -> RpcResult<()> {
        let (federation, by) = self.pair_change(ext).await?;
        let _sources = self.changing_sources().await;
        // Text that is no library id was never shared: the same answer.
        let revoked = match library.parse::<spoolframe_types::LibraryId>() {
            Ok(library) => federation
                .unshare(&PeerId::from(peer), &library, &by)
                .await
                .map_err(internal)?,
            Err(_) => None,
        };
        match revoked {
            Some(_) => Ok(()),
            None => Err(error(
                error_code::NO_SUCH_GRANT,
                "that library is not shared with that server",
            )),
        }
    }

    async fn peer_refresh(&self, ext: &Extensions, id: String) -> RpcResult<()> {
        // Unlike `look_up` and `redeem`, no recent sign-in: it syncs again
        // with a server paired already, as the replica does each hour. It
        // reaches no stranger and spends no stranger's budget, and its
        // sync runs one at a time per pair, under the replica's lock.
        self.admin(ext).await?;
        self.federation()?
            .refresh(&PeerId::from(id))
            .await
            .map_err(replica_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(e: &ErrorObjectOwned) -> serde_json::Value {
        serde_json::from_str(e.data().unwrap().get()).unwrap()
    }

    /// The protocol's refusal is named as the protocol names it.
    #[test]
    fn a_refusal_is_named_by_its_reason() {
        let e = pair_error(PairError::Dial(DialError::Refused(
            PairingRefused::InviteExpired,
        )));
        assert_eq!(e.code(), error_code::PAIRING_REFUSED);
        assert_eq!(data(&e)["reason"], "invite_expired");
        let e = pair_error(PairError::AlreadyPaired);
        assert_eq!(data(&e)["reason"], "already_paired");
        let e = pair_error(PairError::Dial(DialError::Refused(
            PairingRefused::RateLimited {
                retry_after_secs: 3,
            },
        )));
        assert_eq!(e.code(), error_code::RATE_LIMITED);
        assert_eq!(data(&e)["retryAfterMs"], 3000);
        let e = pair_error(PairError::Dial(DialError::Unreachable("x".into())));
        assert_eq!(e.code(), error_code::UNAVAILABLE);
    }

    /// An alias is trimmed and blank clears it; one too long or with a
    /// control character is refused, not cut.
    #[test]
    fn an_alias_is_trimmed_blank_clears_and_a_bad_one_is_refused() {
        assert_eq!(
            alias(Some("  Mum's  ".into())).unwrap().as_deref(),
            Some("Mum's")
        );
        assert_eq!(alias(Some("   ".into())).unwrap(), None);
        assert_eq!(alias(None).unwrap(), None);
        assert_eq!(
            alias(Some("x".repeat(128))).unwrap().map(|a| a.len()),
            Some(128)
        );
        for bad in ["x".repeat(129), "Mum's\nserver".into(), "Mum's\u{7}".into()] {
            assert_eq!(
                alias(Some(bad)).unwrap_err().code(),
                error_code::INVALID_INPUT
            );
        }
    }
}
