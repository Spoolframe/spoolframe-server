//! Tying a local account to a portable identity (P7-04, ARCHITECTURE
//! §58): the challenge a session begins, and the check of what the
//! identity signs over it. The link itself is the store's
//! (`crate::store::ties`).
//!
//! The server never holds the root (§46): the identity proves the tie by
//! signing [`tie_message`] with its root, on the phone that holds it, or
//! with a device key whose credential the root signed. A challenge belongs
//! to the session that began it, and to its user; it lasts
//! [`TIE_CHALLENGE_LIFETIME`] and is used once, whatever the proof.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use spoolframe_protocol::portable::{PortableUserId, TieProof, TieProofError, tie_message};

use crate::clock::Clock;
use crate::store::users::LocalUserId;
use crate::store::{Store, StoreError};

/// How long a tie challenge can be answered.
pub const TIE_CHALLENGE_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// The most challenges one user has outstanding, across their sessions.
/// A new one past it ends their oldest.
pub const MAX_TIE_CHALLENGES_PER_USER: usize = 4;

/// The most challenges outstanding on the server. Only a session that
/// signed in recently begins one, so this is never reached by people.
const MAX_TIE_CHALLENGES: usize = 10_000;

/// The tie challenges begun and not yet answered, by session (its token's
/// hash): one at a time each, a new one replacing it.
#[derive(Debug)]
pub struct TieChallenges {
    clock: Clock,
    lifetime: Duration,
    pending: Mutex<HashMap<String, Pending>>,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    user: LocalUserId,
    nonce: [u8; 32],
    began: Instant,
}

/// Why a tie challenge was not begun.
#[derive(Debug, thiserror::Error)]
pub enum ChallengeError {
    /// The server holds as many as it takes.
    #[error("the server holds as many tie challenges as it takes")]
    Full,
    /// The OS gave no random bytes for its nonce.
    #[error(transparent)]
    NoRandomness(#[from] crate::files::NoRandomness),
}

impl TieChallenges {
    /// Challenges that expire by `clock`, after [`TIE_CHALLENGE_LIFETIME`].
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            lifetime: TIE_CHALLENGE_LIFETIME,
            pending: Mutex::default(),
        }
    }

    /// A new challenge for `user` in `session`: its nonce, and how long it
    /// lasts. Any the session began before is dropped, as is the user's
    /// oldest past [`MAX_TIE_CHALLENGES_PER_USER`].
    pub fn begin(
        &self,
        session: &str,
        user: LocalUserId,
    ) -> Result<([u8; 32], Duration), ChallengeError> {
        let now = self.clock.now();
        let mut nonce = [0u8; 32];
        crate::files::fill_random(&mut nonce)?;
        let mut pending = self.pending.lock();
        pending.retain(|_, p| now.duration_since(p.began) < self.lifetime);
        pending.remove(session);
        let mut theirs: Vec<(String, Instant)> = pending
            .iter()
            .filter(|(_, p)| p.user == user)
            .map(|(session, p)| (session.clone(), p.began))
            .collect();
        theirs.sort_by_key(|(_, began)| *began);
        let over = (theirs.len() + 1).saturating_sub(MAX_TIE_CHALLENGES_PER_USER);
        for (session, _) in theirs.into_iter().take(over) {
            pending.remove(&session);
        }
        if pending.len() >= MAX_TIE_CHALLENGES {
            return Err(ChallengeError::Full);
        }
        pending.insert(
            session.to_owned(),
            Pending {
                user,
                nonce,
                began: now,
            },
        );
        Ok((nonce, self.lifetime))
    }

    /// The nonce of the challenge `session` began for `user`, used up; `None`
    /// if it has none outstanding, it is over, or it was begun for another
    /// user.
    pub fn take(&self, session: &str, user: LocalUserId) -> Option<[u8; 32]> {
        let now = self.clock.now();
        let mut pending = self.pending.lock();
        let found = pending.get(session).copied()?;
        if found.user != user {
            return None;
        }
        pending.remove(session);
        (now.duration_since(found.began) < self.lifetime).then_some(found.nonce)
    }
}

/// Why a tie proof does not prove its identity here.
#[derive(Debug, thiserror::Error)]
pub enum TieCheckError {
    #[error(transparent)]
    Proof(#[from] TieProofError),
    /// An identity state seen here revokes the device key that signed.
    #[error("the device key is revoked")]
    Revoked,
    /// The root whose word it is is not one of the identity's now
    /// (P7-08), or the genesis it carries is not the identity's.
    #[error("the root is not one of the identity's")]
    NotARoot,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Whether `proof` shows `user` tying to the account `username` on the
/// server whose endpoint id is `server`, over `nonce`, at `now` (Unix
/// seconds): a root's signature, or a device key's with a credential
/// for `user` that holds and that no identity state seen here revokes
/// ([`Store::revokes`]); either way the root is one of `user`'s now
/// (P7-08, [`Store::root_set`], with the genesis the proof carries).
pub async fn check_tie(
    store: &Store,
    proof: &TieProof,
    user: PortableUserId,
    server: &spoolframe_protocol::EndpointKey,
    nonce: &[u8; 32],
    username: &str,
    now: i64,
) -> Result<(), TieCheckError> {
    // A username is at most 64 characters: always some message.
    let message = tie_message(server, nonce, &user, username).ok_or(TieProofError::BadSignature)?;
    proof.verify(&user, &message, now)?;
    let genesis = proof.genesis();
    if let Some(genesis) = genesis
        && (genesis.verify().is_err() || genesis.user() != user)
    {
        return Err(TieCheckError::NotARoot);
    }
    if !store
        .root_set(user, genesis, &[])
        .await?
        .holds(&proof.root(&user))
    {
        return Err(TieCheckError::NotARoot);
    }
    if let TieProof::Device { credential, .. } = proof
        && store.revokes(user, &credential.device_key, now).await?
    {
        return Err(TieCheckError::Revoked);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use spoolframe_protocol::portable::{MAX_CREDENTIAL_VALIDITY, UserDeviceCredential};
    use uuid::Uuid;

    use super::*;
    use crate::store::test_helpers::portable::{T, device, root, state, user};
    use crate::store::test_helpers::test_store;

    const SERVER: spoolframe_protocol::EndpointKey =
        spoolframe_protocol::EndpointKey::from_bytes([0x5a; 32]);
    const NONCE: [u8; 32] = [0xa5; 32];

    fn local(n: u128) -> LocalUserId {
        LocalUserId::from_uuid(Uuid::from_u128(n))
    }

    fn signed(key: &SigningKey, username: &str) -> ed25519_dalek::Signature {
        key.sign(&tie_message(&SERVER, &NONCE, &user(7), username).unwrap())
    }

    fn by_device(seed: u8) -> TieProof {
        TieProof::Device {
            credential: UserDeviceCredential::new(
                user(7),
                device(seed),
                1,
                T,
                T + MAX_CREDENTIAL_VALIDITY,
                |m| root(7).sign(m),
            ),
            signature: signed(&SigningKey::from_bytes(&[seed; 32]), "alice"),
        }
    }

    #[test]
    fn a_challenge_is_its_session_s_and_used_once() {
        let challenges = TieChallenges::new(Clock::frozen());
        let (nonce, lasts) = challenges.begin("s1", local(1)).unwrap();
        assert_eq!(lasts, TIE_CHALLENGE_LIFETIME);
        // Not another session's, nor another user's in this one.
        assert_eq!(challenges.take("s2", local(1)), None);
        assert_eq!(challenges.take("s1", local(2)), None);
        assert_eq!(challenges.take("s1", local(1)), Some(nonce));
        assert_eq!(challenges.take("s1", local(1)), None);
    }

    #[test]
    fn beginning_again_replaces_the_session_s_challenge() {
        let challenges = TieChallenges::new(Clock::frozen());
        let (first, _) = challenges.begin("s1", local(1)).unwrap();
        let (second, _) = challenges.begin("s1", local(1)).unwrap();
        assert_ne!(first, second);
        assert_eq!(challenges.take("s1", local(1)), Some(second));
    }

    #[test]
    fn a_challenge_past_its_lifetime_is_over() {
        let clock = Clock::frozen();
        let challenges = TieChallenges::new(clock.clone());
        challenges.begin("s1", local(1)).unwrap();
        clock.advance(TIE_CHALLENGE_LIFETIME);
        assert_eq!(challenges.take("s1", local(1)), None);
    }

    #[test]
    fn a_user_holds_a_few_challenges_at_most() {
        let clock = Clock::frozen();
        let challenges = TieChallenges::new(clock.clone());
        for n in 0..=MAX_TIE_CHALLENGES_PER_USER {
            challenges.begin(&format!("s{n}"), local(1)).unwrap();
            clock.advance(Duration::from_millis(1));
        }
        // The oldest went for the newest; another user's are their own.
        challenges.begin("other", local(2)).unwrap();
        assert_eq!(challenges.take("s0", local(1)), None);
        for n in 1..=MAX_TIE_CHALLENGES_PER_USER {
            assert!(challenges.take(&format!("s{n}"), local(1)).is_some());
        }
        assert!(challenges.take("other", local(2)).is_some());
    }

    #[tokio::test]
    async fn the_root_or_a_device_ties() {
        let store = test_store("tie-check-good").await;
        let by_root = TieProof::Root {
            signature: signed(&root(7), "alice").into(),
            root: None,
            genesis: None,
        };
        for proof in [by_root, by_device(9)] {
            check_tie(&store, &proof, user(7), &SERVER, &NONCE, "alice", T)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_proof_for_another_account_is_refused() {
        let store = test_store("tie-check-account").await;
        let proof = TieProof::Root {
            signature: signed(&root(7), "alice").into(),
            root: None,
            genesis: None,
        };
        assert!(matches!(
            check_tie(&store, &proof, user(7), &SERVER, &NONCE, "bob", T).await,
            Err(TieCheckError::Proof(TieProofError::BadSignature))
        ));
    }

    #[tokio::test]
    async fn a_revoked_device_key_ties_nothing() {
        let store = test_store("tie-check-revoked").await;
        store
            .accept_identity_state(&state(1, &[device(9)]), T)
            .await
            .unwrap();
        assert!(matches!(
            check_tie(&store, &by_device(9), user(7), &SERVER, &NONCE, "alice", T).await,
            Err(TieCheckError::Revoked)
        ));
        // Another device of the same identity still ties.
        check_tie(&store, &by_device(11), user(7), &SERVER, &NONCE, "alice", T)
            .await
            .unwrap();
    }

    // P7-08: a tie by a security key root.

    #[tokio::test]
    async fn a_key_identity_ties_by_its_root_with_its_genesis_and_a_stranger_key_does_not() {
        use spoolframe_protocol::portable::soft_key::SoftKey;
        use spoolframe_protocol::portable::{IdentityGenesis, RootKey};

        let store = test_store("tie-key-root").await;
        let a = SoftKey::from_seed(3);
        let handle = [0x33; 32];
        let roots: Vec<RootKey> = vec![a.root()];
        let roots = spoolframe_protocol::portable::Roots::try_from(roots).unwrap();
        let message = IdentityGenesis::message(&handle, &roots);
        let genesis = IdentityGenesis {
            handle,
            signatures: vec![a.assert(&message)],
            roots,
        };
        let user = genesis.user();
        let tie = tie_message(&SERVER, &NONCE, &user, "alice").unwrap();
        let by = |key: &SoftKey, genesis: Option<IdentityGenesis>| TieProof::Root {
            signature: key.assert(&tie),
            root: Some(key.root()),
            genesis: genesis.map(Box::new),
        };
        check_tie(
            &store,
            &by(&a, Some(genesis.clone())),
            user,
            &SERVER,
            &NONCE,
            "alice",
            T,
        )
        .await
        .unwrap();
        // Without the genesis, and none kept: its root is not known.
        assert!(matches!(
            check_tie(&store, &by(&a, None), user, &SERVER, &NONCE, "alice", T).await,
            Err(TieCheckError::NotARoot)
        ));
        let stranger = SoftKey::from_seed(5);
        assert!(matches!(
            check_tie(
                &store,
                &by(&stranger, Some(genesis)),
                user,
                &SERVER,
                &NONCE,
                "alice",
                T,
            )
            .await,
            Err(TieCheckError::NotARoot)
        ));
    }

    /// P7-08, Apple: a tie by a key root signed through WebAuthn holds; one
    /// over another tie does not.
    #[tokio::test]
    async fn a_key_identity_ties_by_its_root_through_webauthn() {
        use spoolframe_protocol::portable::soft_key::SoftKey;
        use spoolframe_protocol::portable::{IdentityGenesis, RootKey};

        let store = test_store("tie-key-root-webauthn").await;
        let a = SoftKey::from_seed(3);
        let handle = [0x33; 32];
        let roots: Vec<RootKey> = vec![a.root()];
        let roots = spoolframe_protocol::portable::Roots::try_from(roots).unwrap();
        let message = IdentityGenesis::message(&handle, &roots);
        let genesis = IdentityGenesis {
            handle,
            signatures: vec![a.assert_webauthn(&message)],
            roots,
        };
        let user = genesis.user();
        let tie = tie_message(&SERVER, &NONCE, &user, "alice").unwrap();
        let by = |signed: &[u8]| TieProof::Root {
            signature: a.assert_webauthn(signed),
            root: Some(a.root()),
            genesis: Some(Box::new(genesis.clone())),
        };
        check_tie(&store, &by(&tie), user, &SERVER, &NONCE, "alice", T)
            .await
            .unwrap();
        let other = tie_message(&SERVER, &NONCE, &user, "bob").unwrap();
        assert!(
            check_tie(&store, &by(&other), user, &SERVER, &NONCE, "alice", T)
                .await
                .is_err()
        );
    }
}
