//! Pairing through a server, for a root terminal with no camera:
//! the device holds its request on a server both reach, under a short
//! code it shows; the root terminal (a Linux desktop with the identity's
//! security key) types the code, fetches the request, signs a credential
//! and posts it back; the device collects it, shows whose identity it is,
//! and keeps it. The server only carries signed data.
//!
//! Device:
//!
//! 1. [`Client::offer_relay_pairing`]: show [`RelayPairing::code`] (and
//!    [`RelayPairing::fingerprint`], for the terminal to compare).
//! 2. [`Client::collect_relay_pairing`] every few seconds, until it gives
//!    a [`RelayAnswer`] (or the code expires).
//! 3. Show [`RelayAnswer::identity_fingerprint`]; on "yes",
//!    [`Client::accept_relay_pairing`].
//!
//! Root terminal: [`Client::fetch_relay_pairing`] with the code typed;
//! show the device's name and [`RelayOffer::fingerprint`]; on "yes",
//! [`Client::answer_relay_pairing`] (one touch on the key).

use spoolframe_protocol::EndpointKey;
use std::time::{Duration, Instant};

use iroh::EndpointId;
use spoolframe_protocol::pairing::{
    PairedServer, PairingAnswer, PairingOffer, RELAY_CODE_LEN, RELAY_TTL_SECS, RelayCode,
};
use spoolframe_protocol::{Reply, Request};

use crate::SdkError;
use crate::client::{Client, dial_id, endpoint_key};
use crate::pairing::Paired;
use crate::portable::{
    DeviceKey, DevicePublicKey, GuestServer, IdentityRecord, PortableIdentityState, PortableUserId,
    RootSigner, SecurityKey, SecurityKeyError, UserDeviceCredential,
};
use spoolframe_protocol::portable::{HANDLE_LEN, PORTABLE_RP, root_set};

/// What [`Client::recover_with_key`] has the key sign: this domain, then
/// 32 random bytes. It proves the key holds a credential now; nothing
/// keeps or forwards it.
const RECOVER_DOMAIN: &[u8] = b"spoolframe recover v1\0";

/// A pairing request this device holds on a server.
#[derive(Debug, Clone)]
pub struct RelayPairing {
    server: EndpointId,
    code: RelayCode,
    device_key: DevicePublicKey,
    expires_at: Instant,
}

impl RelayPairing {
    /// What the device shows, for the person to type on the root
    /// terminal: `ABCDE-FGHJK`.
    pub fn code(&self) -> String {
        self.code.display()
    }

    /// The device key's fingerprint, which the root terminal shows too.
    pub fn fingerprint(&self) -> String {
        self.device_key.fingerprint()
    }

    /// How long the code is still good for.
    pub fn expires_in(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }
}

/// A pairing request a root terminal fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayOffer {
    pub server: EndpointKey,
    pub offer: PairingOffer,
}

impl RelayOffer {
    /// The device's name, as it gave it.
    pub fn name(&self) -> &str {
        &self.offer.name
    }

    /// The device key's fingerprint, which the device shows too.
    pub fn fingerprint(&self) -> String {
        self.offer.device_key.fingerprint()
    }
}

/// The root terminal's answer to this device's request, checked and not
/// yet kept: show whose identity it is, then accept or drop it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayAnswer {
    pub identity: PortableUserId,
    credential: UserDeviceCredential,
    state: Option<PortableIdentityState>,
    servers: Vec<PairedServer>,
    /// The server the pairing went through: the guest's
    /// [`crate::GuestPairing::server`].
    server: EndpointId,
}

impl RelayAnswer {
    /// The identity's fingerprint: the person checks it is theirs before
    /// [`Client::accept_relay_pairing`].
    pub fn identity_fingerprint(&self) -> String {
        self.identity.fingerprint()
    }
}

impl Client {
    /// What server `endpoint_id` keeps of identity `user`: its
    /// genesis and newest state, for recovering it with one of its keys
    /// ([`crate::Portable::import_record`]). [`SdkError::NotFound`] where
    /// the identity is not known.
    pub async fn fetch_identity_record(
        &self,
        endpoint_id: &EndpointKey,
        user: PortableUserId,
    ) -> Result<IdentityRecord, SdkError> {
        let server = dial_id(endpoint_id)?;
        match self
            .call(server, None, Request::IdentityRecord { user })
            .await?
        {
            Reply::IdentityRecord(record) if record.user == user => Ok(record),
            other => Err(SdkError::Protocol(format!(
                "IdentityRecord answered {}",
                other.name()
            ))),
        }
    }

    /// What server `endpoint_id` keeps of the identity whose genesis
    /// handle is `handle`: the user handle a security key gives
    /// back for its credential, on a fresh install that knows nothing
    /// else. A key added to a phrase identity carries the identity's id as
    /// its handle, and that finds it too. The record is checked to be the
    /// one the handle names. [`SdkError::NotFound`] where no identity
    /// known there has it.
    pub async fn fetch_identity_record_by_handle(
        &self,
        endpoint_id: &EndpointKey,
        handle: [u8; HANDLE_LEN],
    ) -> Result<IdentityRecord, SdkError> {
        let server = dial_id(endpoint_id)?;
        match self
            .call(server, None, Request::IdentityRecordByHandle { handle })
            .await?
        {
            Reply::IdentityRecord(record) if names(&record, &handle) => Ok(record),
            other => Err(SdkError::Protocol(format!(
                "IdentityRecordByHandle answered {}",
                other.name()
            ))),
        }
    }

    /// Recover an identity on this device with only `key`, one of its
    /// roots, from server `endpoint_id`, which knows it, as
    /// `name`. The key is asked once with no allow list (a touch and its
    /// PIN): each credential it holds under [`PORTABLE_RP`] names its
    /// identity by handle. The first whose record the server has, and
    /// among whose roots now the credential is, is imported
    /// ([`crate::Portable::import_record`]); its id is returned. Then
    /// [`crate::Portable::pair_self`] with the same key gives this device
    /// a credential.
    ///
    /// [`SdkError::NotARoot`] if the key's credential names an identity the
    /// server knows but is not one of its roots now (it was removed);
    /// [`SdkError::NotFound`] if the server knows none of the identities
    /// the key names; [`SecurityKeyError::NoCredential`] if the key holds
    /// no credential under [`PORTABLE_RP`] at all.
    pub async fn recover_with_key(
        &self,
        endpoint_id: &EndpointKey,
        key: &dyn SecurityKey,
        name: &str,
    ) -> Result<PortableUserId, SdkError> {
        let mut message = RECOVER_DOMAIN.to_vec();
        let mut nonce = [0u8; 32];
        crate::error::fill_random(&mut nonce)?;
        message.extend_from_slice(&nonce);
        let hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&message).into();
        let answers = key.assert(PORTABLE_RP, hash, &[]).await?;
        let mut outcome = Err(SdkError::NotFound("portable identity".into()));
        for answer in answers {
            let Some(handle) = answer.user_handle else {
                continue;
            };
            let record = match self
                .fetch_identity_record_by_handle(endpoint_id, handle)
                .await
            {
                Ok(record) => record,
                Err(SdkError::NotFound(what)) => {
                    if !matches!(outcome, Err(SdkError::NotARoot)) {
                        outcome = Err(SdkError::NotFound(what));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            let roots = root_set(
                &record.user,
                record.genesis.as_ref(),
                record.state.as_slice(),
            );
            let Some(root) = roots.members.iter().find(|r| {
                matches!(r, spoolframe_protocol::portable::RootKey::SecurityKey { credential_id, .. }
                    if credential_id.as_bytes() == answer.credential_id.as_slice())
            }) else {
                outcome = Err(SdkError::NotARoot);
                continue;
            };
            if !root.verify(&message, &answer.signature) {
                return Err(SecurityKeyError::BadAssertion.into());
            }
            let id = self.portable().import_record(record, name).await?;
            tracing::info!(%id, "recovered a portable identity with one of its keys");
            return Ok(id);
        }
        outcome
    }

    /// Device: hold a pairing request on server `endpoint_id` (one this
    /// device can reach: saved, or heard on the LAN), under a new code,
    /// as `name`. The device key is made now, before the identity is
    /// known, and becomes the identity's when the answer is accepted.
    pub async fn offer_relay_pairing(
        &self,
        endpoint_id: &EndpointKey,
        name: &str,
    ) -> Result<RelayPairing, SdkError> {
        let server = dial_id(endpoint_id)?;
        self.guests_allowed().await?;
        let device_key = self.portable().pending_device_key().await?;
        let mut random = [0u8; RELAY_CODE_LEN];
        crate::error::fill_random(&mut random)?;
        let code = RelayCode::from_random(random);
        let offer = PairingOffer {
            code: code.clone(),
            device_key,
            name: name.to_owned(),
        };
        expect_done(
            self.call(server, None, Request::OfferPairing(offer))
                .await?,
        )?;
        Ok(RelayPairing {
            server,
            code,
            device_key,
            expires_at: Instant::now() + Duration::from_secs(RELAY_TTL_SECS),
        })
    }

    /// Server `id`'s name: as saved here, else as its latest Hello on
    /// this run said. `None` if neither is known.
    async fn server_name(&self, id: EndpointId) -> Option<String> {
        let saved = match crate::servers::load(self.inner.storage.as_ref()).await {
            Ok(saved) => saved,
            Err(e) => {
                tracing::warn!(server = %id, error = %e, "cannot read the saved servers");
                Vec::new()
            }
        };
        saved
            .into_iter()
            .find(|s| s.endpoint_id == endpoint_key(&id))
            .map(|s| s.name)
            .or_else(|| self.hello(id).map(|info| info.name))
    }

    /// [`crate::pairing::PairingError::NotAllowed`] unless this device
    /// allows guests now: checked at each step of a relay pairing,
    /// since the person may turn guests off while one is under way.
    async fn guests_allowed(&self) -> Result<(), SdkError> {
        if self.portable().allow_guests().await? {
            Ok(())
        } else {
            Err(crate::pairing::PairingError::NotAllowed.into())
        }
    }

    /// Device: the answer to `pairing`, if one came: checked (a
    /// credential for this device's key that holds, signed by one of its
    /// identity's roots, with a state of that identity) but not kept.
    /// `None` while there is none yet; ask again in a few seconds.
    /// [`crate::pairing::PairingError::NotAllowed`] once guests were
    /// turned off since the offer, as a pairing by QR refuses then.
    pub async fn collect_relay_pairing(
        &self,
        pairing: &RelayPairing,
    ) -> Result<Option<RelayAnswer>, SdkError> {
        self.guests_allowed().await?;
        let answer = match self
            .call(
                pairing.server,
                None,
                Request::CollectPairing {
                    code: pairing.code.clone(),
                },
            )
            .await?
        {
            Reply::PairingAnswered { answer } => answer,
            other => {
                return Err(SdkError::Protocol(format!(
                    "CollectPairing answered {}",
                    other.name()
                )));
            }
        };
        let Some(PairingAnswer {
            credential,
            state,
            servers,
        }) = answer
        else {
            return Ok(None);
        };
        let credential = *credential;
        if credential.device_key != pairing.device_key {
            return Err(SdkError::NotThisDevice);
        }
        credential.verify(crate::servers::now() as i64)?;
        let state = state.map(|s| *s);
        if let Some(state) = &state {
            state.verify()?;
            if state.user != credential.user {
                return Err(SdkError::UnknownIdentity(state.user.to_string()));
            }
        }
        if let Some(genesis) = credential.genesis.as_deref() {
            genesis
                .verify()
                .map_err(|e| SdkError::InvalidInput(e.to_string()))?;
            if genesis.user() != credential.user {
                return Err(SdkError::InvalidInput(
                    "the credential's genesis is another identity's".into(),
                ));
            }
        }
        let roots = spoolframe_protocol::portable::root_set(
            &credential.user,
            credential.genesis.as_deref(),
            state.as_slice(),
        );
        if !roots.holds(&credential.signer()) {
            // The answer, not a key in hand: not NotARoot.
            return Err(spoolframe_protocol::portable::CredentialError::BadSignature.into());
        }
        Ok(Some(RelayAnswer {
            identity: credential.user,
            credential,
            state,
            servers,
            server: pairing.server,
        }))
    }

    /// Device: keep `answer`, once the person said it is their identity:
    /// the pending key becomes this device's key for it, the credential
    /// and state are installed, and the servers saved as a pairing saves
    /// them ([`Paired::servers`]). [`crate::pairing::PairingError::NotAllowed`]
    /// once guests were turned off since the offer: nothing is kept.
    pub async fn accept_relay_pairing(&self, answer: RelayAnswer) -> Result<Paired, SdkError> {
        self.guests_allowed().await?;
        let portable = self.portable();
        let identity = answer.identity;
        let device_key = answer.credential.device_key;
        // Checked against the pending key, which becomes the identity's
        // only once the credential is in: a refused answer leaves the key
        // a guest already here signs in with.
        portable
            .install_with_state_for(answer.credential, answer.state, DeviceKey::Pending)
            .await?;
        let servers = self.save_paired_servers(answer.servers).await?;
        let server = self
            .server_name(answer.server)
            .await
            .map(|name| GuestServer {
                endpoint_id: endpoint_key(&answer.server),
                name,
            });
        if let Err(e) = self.portable().note_paired(identity, server).await {
            tracing::warn!(%identity, error = %e, "could not keep where the guest was paired");
        }
        tracing::info!(%identity, %device_key, "paired through a server");
        Ok(Paired {
            identity,
            device_key,
            fingerprint: device_key.fingerprint(),
            // A relayed answer carries neither the guest's name nor the
            // phone's.
            name: None,
            phone_name: None,
            servers,
        })
    }

    /// Root terminal: the request held under `code` (as the person typed
    /// it) on server `endpoint_id`. Show its name and fingerprint before
    /// answering.
    pub async fn fetch_relay_pairing(
        &self,
        endpoint_id: &EndpointKey,
        code: &str,
    ) -> Result<RelayOffer, SdkError> {
        let server = dial_id(endpoint_id)?;
        let code = RelayCode::parse(code).ok_or_else(|| {
            SdkError::InvalidInput("a pairing code is 10 letters and digits".into())
        })?;
        match self
            .call(server, None, Request::FetchPairing { code: code.clone() })
            .await?
        {
            Reply::PairingOffered(offer) if offer.code == code => Ok(RelayOffer {
                server: *endpoint_id,
                offer,
            }),
            other => Err(SdkError::Protocol(format!(
                "FetchPairing answered {}",
                other.name()
            ))),
        }
    }

    /// Root terminal: answer `offer` for `identity`: a credential for its
    /// key from `signer` (the security key in hand, or the phrase root
    /// here), recorded as `label`, with the identity's newest state and
    /// the servers it signs in to.
    pub async fn answer_relay_pairing(
        &self,
        offer: &RelayOffer,
        identity: PortableUserId,
        signer: RootSigner<'_>,
        label: Option<&str>,
    ) -> Result<(), SdkError> {
        let server = dial_id(&offer.server)?;
        let portable = self.portable();
        let credential = portable
            .issue_credential_by(identity, signer, offer.offer.device_key, label)
            .await?;
        let state = portable.identity_state(identity).await?;
        let servers = self.paired_servers(identity).await?;
        expect_done(
            self.call(
                server,
                None,
                Request::AnswerPairing {
                    code: offer.offer.code.clone(),
                    answer: PairingAnswer {
                        credential: Box::new(credential),
                        state: state.map(Box::new),
                        servers,
                    },
                },
            )
            .await?,
        )
    }
}

fn expect_done(reply: Reply) -> Result<(), SdkError> {
    match reply {
        Reply::Done => Ok(()),
        other => Err(SdkError::Protocol(format!(
            "expected Done, got {}",
            other.name()
        ))),
    }
}

/// Whether `record` is the identity whose genesis handle is `handle`: its
/// genesis has it (and begins it: the id is the genesis's), or it has no
/// genesis and its id is the handle (a phrase identity, whose added keys
/// carry its id as their handle).
fn names(record: &IdentityRecord, handle: &[u8; HANDLE_LEN]) -> bool {
    match &record.genesis {
        Some(genesis) => genesis.handle == *handle && genesis.user() == record.user,
        None => record.user.as_bytes() == handle,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use spoolframe_types::{ClientCapabilities, Platform};

    use super::*;
    use crate::client::{ClientOptions, Device};
    use crate::portable::{Portable, SoftSecurityKey};
    use crate::storage::MemoryStorage;

    const SERVER: [u8; 32] = [0x5a; 32];
    const NONCE: [u8; 32] = [0xa5; 32];

    async fn tv() -> Client {
        let device = Device {
            name: "tv".into(),
            client_name: "sdk-relay-pairing-test".into(),
            client_version: "0".into(),
            platform: Platform::Cli,
            capabilities: ClientCapabilities::default(),
        };
        let options = ClientOptions {
            lan_discovery: false,
            relays: false,
            ..ClientOptions::default()
        };
        Client::open_with_options(Arc::new(MemoryStorage::default()), device, options)
            .await
            .unwrap()
    }

    /// P3: a guest already here, and a root terminal that still trusts a
    /// root the device knows was removed. Its answer is refused, and the
    /// device keeps the key its credential names: it still signs in.
    #[tokio::test]
    async fn a_refused_relay_answer_leaves_the_device_key_it_had() {
        let (a, b) = (SoftSecurityKey::new(), SoftSecurityKey::new());
        let desktop = Portable::new(Arc::new(MemoryStorage::default()));
        let id = desktop.create_with_keys(&[&a, &b], "Sam").await.unwrap();
        let before_removal = desktop.identity_record(id).await.unwrap();

        let tv = tv().await;
        let guest = tv.portable();
        guest.set_allow_guests(true).await.unwrap();
        let tv_key = guest.device_key(id).await.unwrap();
        let credential = desktop
            .issue_credential_by(id, RootSigner::Key(&b), tv_key, None)
            .await
            .unwrap();
        guest
            .install_with_state(credential.clone(), None)
            .await
            .unwrap();
        // A is removed, and the TV learns it.
        let removed = desktop
            .remove_root(id, RootSigner::Key(&b), &a.credentials()[0].root())
            .await
            .unwrap();
        assert!(guest.accept_state(removed).await.unwrap());

        // A terminal that last saw the identity before that pairs the TV
        // again, signing with A.
        let stale = Portable::new(Arc::new(MemoryStorage::default()));
        stale.import_record(before_removal, "Sam").await.unwrap();
        let pending = guest.pending_device_key().await.unwrap();
        let stale_credential = stale
            .issue_credential_by(id, RootSigner::Key(&a), pending, None)
            .await
            .unwrap();
        let answer = RelayAnswer {
            identity: id,
            credential: stale_credential,
            state: None,
            servers: Vec::new(),
            server: iroh::SecretKey::generate().public(),
        };
        assert!(tv.accept_relay_pairing(answer).await.is_err());

        assert_eq!(guest.device_key(id).await.unwrap(), tv_key);
        assert_eq!(
            guest.credential(id).await.unwrap(),
            Some(credential.clone())
        );
        let (sent, signature) = guest
            .prove(
                id,
                &spoolframe_protocol::EndpointKey::from_bytes(SERVER),
                &NONCE,
            )
            .await
            .unwrap();
        assert_eq!(sent, credential);
        assert_eq!(
            spoolframe_protocol::portable::verify_device_proof(
                &sent,
                &spoolframe_protocol::EndpointKey::from_bytes(SERVER),
                &NONCE,
                &signature
            ),
            Ok(())
        );
        tv.close().await;
    }

    /// P5: guests turned off after the offer refuse the answer: nothing
    /// is collected, and nothing accepted.
    #[tokio::test]
    async fn guests_turned_off_after_the_offer_refuse_the_answer() {
        let phone = Portable::new(Arc::new(MemoryStorage::default()));
        let (id, _phrase) = phone.create("Sam").await.unwrap();
        let tv = tv().await;
        let guest = tv.portable();
        guest.set_allow_guests(true).await.unwrap();
        let pending = guest.pending_device_key().await.unwrap();
        let credential = phone.issue_credential(id, pending, None).await.unwrap();
        let pairing = RelayPairing {
            server: iroh::SecretKey::generate().public(),
            code: RelayCode::from_random([7; RELAY_CODE_LEN]),
            device_key: pending,
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        guest.set_allow_guests(false).await.unwrap();

        let collected = tv.collect_relay_pairing(&pairing).await;
        assert!(
            matches!(
                collected,
                Err(SdkError::Pairing(crate::pairing::PairingError::NotAllowed))
            ),
            "{collected:?}"
        );
        let answer = RelayAnswer {
            identity: id,
            credential,
            state: None,
            servers: Vec::new(),
            server: pairing.server,
        };
        let accepted = tv.accept_relay_pairing(answer).await;
        assert!(
            matches!(
                accepted,
                Err(SdkError::Pairing(crate::pairing::PairingError::NotAllowed))
            ),
            "{accepted:?}"
        );
        assert_eq!(guest.credential(id).await.unwrap(), None);
        tv.close().await;
    }

    /// #6: a guest accepted through a server is listed with that server,
    /// by the name it is saved under, and when.
    #[tokio::test]
    async fn a_guest_paired_through_a_server_is_listed_with_it() {
        let phone = Portable::new(Arc::new(MemoryStorage::default()));
        let (id, _phrase) = phone.create("Sam").await.unwrap();
        let tv = tv().await;
        let guest = tv.portable();
        guest.set_allow_guests(true).await.unwrap();
        let server = iroh::SecretKey::from_bytes(&[3; 32]).public();
        let storage = tv.inner.storage.as_ref();
        crate::servers::save(
            storage,
            &[crate::servers::SavedServer::pinned_now(
                "Friend's server".into(),
                crate::client::endpoint_key(&server),
                spoolframe_protocol::ServerId::parse("friendaaaaaaaaaa").unwrap(),
                Vec::new(),
                true,
            )],
        )
        .await
        .unwrap();
        let pending = guest.pending_device_key().await.unwrap();
        let credential = phone.issue_credential(id, pending, None).await.unwrap();
        let answer = RelayAnswer {
            identity: id,
            credential,
            state: None,
            servers: Vec::new(),
            server,
        };
        tv.accept_relay_pairing(answer).await.unwrap();
        let listed = guest.guest_pairings().await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            listed[0].server,
            Some(crate::portable::GuestServer {
                endpoint_id: crate::client::endpoint_key(&server),
                name: "Friend's server".into(),
            })
        );
        assert!(listed[0].paired_at.is_some());
        tv.close().await;
    }
}
