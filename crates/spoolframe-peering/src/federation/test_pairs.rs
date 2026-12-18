//! A server sharing its movies with Bob's, for the tests of what uses a
//! federation: here, and, once the federation is a crate of its own
//! (RFC-016), in the crates above it. Built for `cfg(test)` and for the
//! `test-support` feature, as [`crate::test_support`] is.

use std::sync::Arc;

use iroh::EndpointId;
use spoolframe_protocol::ServerId;
use spoolframe_protocol::federation::{AssertUser, FederationToken, TokenScope};

use super::Federation;
use crate::announce::ServerName;
use crate::auth::Auth;
use crate::store::federation::NewPeer;
use crate::store::test_helpers::{TestStore, test_store};
use crate::test_support::{FakeCatalog, movie};

/// Alice's server, sharing its movies with Bob's: the store, the
/// federation, and Bob's server's id.
pub async fn sharing(test: &str) -> (TestStore, Federation, ServerId) {
    sharing_from(
        test,
        Arc::new(FakeCatalog::new("/nowhere/movie.mkv".into())),
    )
    .await
}

/// [`sharing`], from `catalog`.
pub async fn sharing_from(
    test: &str,
    catalog: Arc<FakeCatalog>,
) -> (TestStore, Federation, ServerId) {
    let store = test_store(test).await;
    let federation = Federation::new(
        Auth::new(store.store.clone()),
        catalog,
        "aaaaaaaaaaaaaaaa".parse().unwrap(),
        ServerName::new("Alice's server"),
        super::ReplicaSettings::in_dir("/nowhere/federation".into()),
    );
    let bob_s: ServerId = "mzxw6ytbojtg633c".parse().unwrap();
    let peer = store
        .add_peer(
            NewPeer {
                server_id: &bob_s,
                endpoint_id: &crate::identity::endpoint_key(&bob_s_key()),
                display_name: "Bob's server",
                addrs: &[],
                relays: &[],
            },
            "alice",
        )
        .await
        .unwrap();
    federation
        .share(&peer.id, &["plex:1".parse().unwrap()], "alice")
        .await
        .unwrap();
    (store, federation, bob_s)
}

/// Bob's server's key: the pair's endpoint, which redeems a proxied
/// play's token.
pub fn bob_s_key() -> EndpointId {
    iroh::SecretKey::from_bytes(&[11; 32]).public()
}

/// A token for Bob's play of the movie on `client_endpoint`.
pub async fn minted(
    federation: &Federation,
    bob_s: &ServerId,
    client_endpoint: String,
) -> FederationToken {
    federation
        .mint(
            bob_s,
            bob_s_key(),
            &bob_wants(client_endpoint, TokenScope::Play, 7),
        )
        .await
        .unwrap()
        .token
}

/// User `user` of Bob's server wants the movie on `client_endpoint`,
/// for `scope`.
pub fn bob_wants(client_endpoint: String, scope: TokenScope, user: u128) -> AssertUser {
    AssertUser {
        user: uuid::Uuid::from_u128(user).to_string().into(),
        display_name: "Bob".into(),
        client_endpoint,
        item: movie().id().to_string(),
        scope,
        preferences: None,
        download: None,
    }
}
