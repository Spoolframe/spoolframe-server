//! Stores for tests: of this module's own and of the modules that use a
//! store, here and, once the store is a crate of its own (RFC-016), in the
//! crates above it. Built for `cfg(test)` and for the `test-support`
//! feature, as `spoolframe_library::test_support` is.

use super::Store;

/// A fresh state directory for one test, under a random name, so tests
/// running at once (in this run or another) never share one. Removed when
/// dropped.
pub async fn state_dir(test: &str) -> spoolframe_test_dir::TestDir {
    spoolframe_test_dir::TestDir::new(&format!("spoolframe-store-{test}")).await
}

/// A store in a state directory of its own, which goes with it.
pub struct TestStore {
    // Declared first, so it closes before its directory goes.
    pub store: Store,
    _dir: spoolframe_test_dir::TestDir,
}

impl std::ops::Deref for TestStore {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

pub async fn test_store(test: &str) -> TestStore {
    open_in(state_dir(test).await).await
}

/// The store in `dir`, which lives as long as the store: a pool opens
/// connections when it likes, and one opened after its directory went
/// fails.
pub async fn open_in(dir: spoolframe_test_dir::TestDir) -> TestStore {
    // A stopped clock, as `Clock::default()` is only in this crate's own
    // tests: the unit tests of the crates above judge by it too.
    let store = Store::open(dir.as_ref())
        .await
        .unwrap()
        .with_clock(crate::clock::Clock::frozen());
    TestStore { store, _dir: dir }
}

/// Portable identities ([`super::portable`]): keys, users and states made
/// from a one-byte seed.
pub mod portable {
    use ed25519_dalek::{Signer, SigningKey};
    use spoolframe_protocol::portable::{
        DevicePublicKey, PortableIdentityState, PortableUserId, RevokedKey,
    };

    /// 2026-10-09T00:00:00Z.
    pub const T: i64 = 1_791_504_000;

    pub fn root(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn user(seed: u8) -> PortableUserId {
        PortableUserId::from_bytes(root(seed).verifying_key().to_bytes()).unwrap()
    }

    pub fn device(seed: u8) -> DevicePublicKey {
        DevicePublicKey::from_bytes(root(seed).verifying_key().to_bytes()).unwrap()
    }

    /// Device `seed`'s key, revoked at [`T`].
    pub fn entry(seed: u8) -> RevokedKey {
        RevokedKey {
            key: device(seed),
            revoked_at: T,
        }
    }

    /// User 7's state at `revision`, revoking `revoked` at [`T`].
    pub fn state(revision: u64, revoked: &[DevicePublicKey]) -> PortableIdentityState {
        let entries = revoked
            .iter()
            .map(|&key| RevokedKey { key, revoked_at: T })
            .collect();
        PortableIdentityState::new(user(7), revision, entries, T, |m| root(7).sign(m)).unwrap()
    }
}

/// `text`, parsed and leaked, for a test's `New*` row, which borrows its
/// typed ids: test code, which ends soon after.
pub fn parsed<T: std::str::FromStr>(text: &str) -> &'static T
where
    T::Err: std::fmt::Debug,
{
    Box::leak(Box::new(text.parse().unwrap()))
}

/// A device's key named `name` in a test: the same for the same name,
/// another for another.
pub fn key(name: &str) -> spoolframe_protocol_types::EndpointKey {
    spoolframe_protocol_types::EndpointKey::from_bytes(*blake3::hash(name.as_bytes()).as_bytes())
}
