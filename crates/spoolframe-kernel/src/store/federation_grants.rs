//! The libraries this server shares with paired servers (P8-03,
//! ARCHITECTURE §52): server-wide grants, one row per pair and library,
//! the first library ACL there is. Shared is browse and watch, for every
//! user of the paired server; who among them watches is that server's
//! call.
//!
//! A revoked grant keeps its row with `revoked_at`; sharing the library
//! again makes a new one. Unpairing revokes every grant of the pair in the
//! same transaction as the pair's row ([`super::federation`]).

use sqlx::Row;
use uuid::Uuid;

use super::federation::PeerId;
use super::{Store, StoreError};

/// A library shared with a paired server, or once shared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRecord {
    pub id: super::ids::PeerGrantId,
    /// The pair's row ([`super::federation::PeerRecord::id`]).
    pub peer: PeerId,
    /// The library's `LibraryId`, as written.
    pub library: spoolframe_types::LibraryId,
    /// Who shared it.
    pub granted_by: String,
    /// Unix seconds.
    pub granted_at: i64,
    pub revoked_at: Option<i64>,
}

impl GrantRecord {
    /// Not revoked.
    pub fn live(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// A grant row's columns, as [`record`] reads them: a macro, so each query
/// is one `concat!`ed literal.
macro_rules! columns {
    () => {
        "id, peer, library, granted_by, granted_at, revoked_at"
    };
}

fn record(row: &sqlx::sqlite::SqliteRow) -> Result<GrantRecord, sqlx::Error> {
    Ok(GrantRecord {
        id: row.try_get("id")?,
        peer: row.try_get("peer")?,
        library: row.try_get("library")?,
        granted_by: row.try_get("granted_by")?,
        granted_at: row.try_get("granted_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

/// Revoke every live grant of pair `peer`, at `now`, on `conn`: what
/// unpairing does with them. The grants revoked.
pub(super) async fn revoke_all(
    conn: &mut sqlx::SqliteConnection,
    peer: &PeerId,
    now: i64,
) -> Result<Vec<GrantRecord>, sqlx::Error> {
    let rows = sqlx::query(concat!(
        "UPDATE federation_grants SET revoked_at = ?2 \
         WHERE peer = ?1 AND revoked_at IS NULL RETURNING ",
        columns!()
    ))
    .bind(peer)
    .bind(now)
    .fetch_all(conn)
    .await?;
    rows.iter().map(record).collect()
}

/// What [`Store::set_library_grants`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryGrants {
    /// The library is shared with exactly the pairs asked for now.
    Set {
        /// The grants of pairs not asked for, revoked.
        revoked: Vec<GrantRecord>,
        /// The grants made for pairs asked for that had none.
        granted: Vec<GrantRecord>,
    },
    /// This pair asked for is not a live pair: nothing changed.
    NotLive(PeerId),
}

impl Store {
    /// Share `library` with exactly the live pairs `peers`, by
    /// `granted_by`, in one transaction: every pair is checked live before
    /// any grant changes, and the grants revoked and made commit together
    /// or not at all. A pair that had a grant keeps it. What a revoked
    /// pair was last given of the library (P8-02) is forgotten, as
    /// [`Store::revoke_library_grant`] forgets it.
    pub async fn set_library_grants(
        &self,
        library: &spoolframe_types::LibraryId,
        peers: &[PeerId],
        granted_by: &str,
    ) -> Result<LibraryGrants, StoreError> {
        let mut tx = self.begin_write().await?;
        for peer in peers {
            let live: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM federation_peers \
                 WHERE id = ?1 AND revoked_at IS NULL)",
            )
            .bind(peer)
            .fetch_one(&mut *tx)
            .await?;
            if !live {
                tx.rollback().await?;
                return Ok(LibraryGrants::NotLive(peer.clone()));
            }
        }
        let now = self.now();
        let kept = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_grants WHERE library = ?1 AND revoked_at IS NULL"
        ))
        .bind(library)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(record)
        .collect::<Result<Vec<_>, _>>()?;
        let mut revoked = Vec::new();
        for grant in kept.iter().filter(|g| !peers.contains(&g.peer)) {
            let row = sqlx::query(concat!(
                "UPDATE federation_grants SET revoked_at = ?2 WHERE id = ?1 RETURNING ",
                columns!()
            ))
            .bind(&grant.id)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            revoked.push(record(&row)?);
        }
        let mut granted = Vec::new();
        for peer in peers.iter().filter(|p| !kept.iter().any(|g| g.peer == **p)) {
            let row = sqlx::query(concat!(
                "INSERT INTO federation_grants (id, peer, library, granted_by, granted_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) RETURNING ",
                columns!()
            ))
            .bind(Uuid::now_v7().hyphenated().to_string())
            .bind(peer)
            .bind(library)
            .bind(granted_by)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            granted.push(record(&row)?);
        }
        tx.commit().await?;
        for grant in &revoked {
            self.forget_sync_states(&grant.peer, Some(library)).await?;
        }
        Ok(LibraryGrants::Set { revoked, granted })
    }

    /// Share `library` with live pair `peer`, by `granted_by`. A library
    /// shared already keeps its grant: the live grant, new or not; `None`
    /// when `peer` is not a live pair.
    pub async fn grant_library(
        &self,
        peer: &PeerId,
        library: &spoolframe_types::LibraryId,
        granted_by: &str,
    ) -> Result<Option<GrantRecord>, StoreError> {
        let mut tx = self.begin_write().await?;
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM federation_peers WHERE id = ?1 AND revoked_at IS NULL)",
        )
        .bind(peer)
        .fetch_one(&mut *tx)
        .await?;
        if !live {
            return Ok(None);
        }
        let kept = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_grants WHERE peer = ?1 AND library = ?2 AND revoked_at IS NULL"
        ))
        .bind(peer)
        .bind(library)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = kept {
            tx.rollback().await?;
            return Ok(Some(record(&row)?));
        }
        let row = sqlx::query(concat!(
            "INSERT INTO federation_grants (id, peer, library, granted_by, granted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING ",
            columns!()
        ))
        .bind(Uuid::now_v7().hyphenated().to_string())
        .bind(peer)
        .bind(library)
        .bind(granted_by)
        .bind(self.now())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(record(&row)?))
    }

    /// Stop sharing `library` with pair `peer`: the grant revoked, if
    /// there was a live one. What the pair was last given of it (P8-02)
    /// is forgotten: shared again, it starts from a whole library.
    pub async fn revoke_library_grant(
        &self,
        peer: &PeerId,
        library: &spoolframe_types::LibraryId,
    ) -> Result<Option<GrantRecord>, StoreError> {
        let row = sqlx::query(concat!(
            "UPDATE federation_grants SET revoked_at = ?3 \
             WHERE peer = ?1 AND library = ?2 AND revoked_at IS NULL RETURNING ",
            columns!()
        ))
        .bind(peer)
        .bind(library)
        .bind(self.now())
        .fetch_optional(&self.pool)
        .await?;
        let revoked = row.as_ref().map(record).transpose()?;
        if revoked.is_some() {
            self.forget_sync_states(peer, Some(library)).await?;
        }
        Ok(revoked)
    }

    /// The live grants of pair `peer`, the oldest first.
    pub async fn live_grants(&self, peer: &PeerId) -> Result<Vec<GrantRecord>, StoreError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_grants WHERE peer = ?1 AND revoked_at IS NULL \
             ORDER BY granted_at, id"
        ))
        .bind(peer)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(record).collect::<Result<_, _>>()?)
    }

    /// Whether `library` is shared with pair `peer` now: a live grant of
    /// a live pair.
    pub async fn is_granted(
        &self,
        peer: &PeerId,
        library: &spoolframe_types::LibraryId,
    ) -> Result<bool, StoreError> {
        Ok(self.granted_endpoint(peer, library).await?.is_some())
    }

    /// The endpoint (hex) live pair `peer` is pinned to, while `library`
    /// is shared with it: what a paired server's session is checked
    /// against as it is used (F8-02, F8-03).
    pub async fn granted_endpoint(
        &self,
        peer: &PeerId,
        library: &spoolframe_types::LibraryId,
    ) -> Result<Option<spoolframe_protocol_types::EndpointKey>, StoreError> {
        Self::granted_endpoint_on(&self.pool, peer, library).await
    }

    /// [`Store::granted_endpoint`] on `conn`: within a transaction that
    /// writes what the grant allows.
    pub(super) async fn granted_endpoint_on(
        conn: impl sqlx::SqliteExecutor<'_>,
        peer: &PeerId,
        library: &spoolframe_types::LibraryId,
    ) -> Result<Option<spoolframe_protocol_types::EndpointKey>, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT p.endpoint_id FROM federation_grants g \
             JOIN federation_peers p ON p.id = g.peer \
             WHERE g.peer = ?1 AND g.library = ?2 \
               AND g.revoked_at IS NULL AND p.revoked_at IS NULL",
        )
        .bind(peer)
        .bind(library)
        .fetch_optional(conn)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::federation::NewPeer;
    use super::super::test_helpers::{TestStore, test_store};
    use super::*;

    async fn paired(test: &str) -> (TestStore, PeerId) {
        let store = test_store(test).await;
        let peer = store
            .add_peer(
                NewPeer {
                    server_id: &"mzxw6ytbojtg633c".parse().unwrap(),
                    endpoint_id: &spoolframe_protocol::EndpointKey::from_bytes([0x0b; 32]),
                    display_name: "Bob's server",
                    addrs: &[],
                    relays: &[],
                },
                "alice",
            )
            .await
            .unwrap();
        (store, peer.id)
    }

    fn libraries(grants: &[GrantRecord]) -> Vec<String> {
        grants.iter().map(|g| g.library.to_string()).collect()
    }

    /// A library's pairs set in one go: a pair not live refuses the
    /// whole change before any grant moves; otherwise the pairs left out
    /// lose theirs and the ones named get one, a kept one kept.
    #[tokio::test]
    async fn a_library_s_pairs_are_set_together_or_not_at_all() {
        let (store, peer) = paired("fed-grant-set").await;
        let library: spoolframe_types::LibraryId = "plex:1".parse().unwrap();
        let gone = PeerId::from("no-such".to_owned());
        let set = store
            .set_library_grants(&library, std::slice::from_ref(&peer), "alice")
            .await
            .unwrap();
        let LibraryGrants::Set { revoked, granted } = set else {
            panic!("{set:?}");
        };
        assert!(revoked.is_empty());
        assert_eq!(libraries(&granted), ["plex:1"]);
        let refused = store
            .set_library_grants(&library, std::slice::from_ref(&gone), "alice")
            .await
            .unwrap();
        assert_eq!(refused, LibraryGrants::NotLive(gone));
        assert_eq!(
            libraries(&store.live_grants(&peer).await.unwrap()),
            ["plex:1"]
        );
        let again = store
            .set_library_grants(&library, std::slice::from_ref(&peer), "alice")
            .await
            .unwrap();
        assert_eq!(
            again,
            LibraryGrants::Set {
                revoked: vec![],
                granted: vec![]
            }
        );
        let none = store
            .set_library_grants(&library, &[], "alice")
            .await
            .unwrap();
        let LibraryGrants::Set { revoked, .. } = none else {
            panic!("{none:?}");
        };
        assert_eq!(libraries(&revoked), ["plex:1"]);
        assert!(store.live_grants(&peer).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_shared_library_is_granted_once_and_kept_when_shared_again() {
        let (store, peer) = paired("fed-grant").await;
        let first = store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "alice")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (first.peer.as_str(), first.granted_by.as_str()),
            (peer.as_str(), "alice")
        );
        assert!(first.live());
        store.clock().advance(std::time::Duration::from_secs(5));
        let again = store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "bob")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again, first);
        store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:2"), "alice")
            .await
            .unwrap();
        assert_eq!(
            libraries(&store.live_grants(&peer).await.unwrap()),
            ["plex:1", "plex:2"]
        );
        assert!(
            store
                .is_granted(&peer, crate::store::test_helpers::parsed("plex:1"))
                .await
                .unwrap()
        );
        assert!(
            !store
                .is_granted(&peer, crate::store::test_helpers::parsed("plex:3"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_revoked_grant_is_not_granted_and_sharing_again_is_a_new_grant() {
        let (store, peer) = paired("fed-grant-revoke").await;
        let first = store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "alice")
            .await
            .unwrap()
            .unwrap();
        store
            .keep_sync_state(
                &peer,
                crate::store::test_helpers::parsed("plex:1"),
                None,
                "c1",
                &[],
            )
            .await
            .unwrap();
        let revoked = store
            .revoke_library_grant(&peer, crate::store::test_helpers::parsed("plex:1"))
            .await
            .unwrap();
        assert_eq!(
            store
                .sync_state(&peer, crate::store::test_helpers::parsed("plex:1"), "c1")
                .await
                .unwrap(),
            None
        );
        assert_eq!(revoked.map(|g| g.id), Some(first.id.clone()));
        assert_eq!(
            store
                .revoke_library_grant(&peer, crate::store::test_helpers::parsed("plex:1"))
                .await
                .unwrap(),
            None
        );
        assert!(
            !store
                .is_granted(&peer, crate::store::test_helpers::parsed("plex:1"))
                .await
                .unwrap()
        );
        assert!(store.live_grants(&peer).await.unwrap().is_empty());
        let second = store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "alice")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(second.id, first.id);
    }

    /// Unpairing revokes the pair's grants with its row, and forgets what
    /// it was sent; a pair that is not live is granted nothing.
    #[tokio::test]
    async fn unpairing_revokes_the_pair_s_grants() {
        let (store, peer) = paired("fed-grant-unpair").await;
        store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "alice")
            .await
            .unwrap();
        store
            .grant_library(&peer, crate::store::test_helpers::parsed("plex:2"), "alice")
            .await
            .unwrap();
        store
            .keep_sync_state(
                &peer,
                crate::store::test_helpers::parsed("plex:1"),
                None,
                "c1",
                &[],
            )
            .await
            .unwrap();
        store.revoke_peer(&peer).await.unwrap().unwrap();
        assert_eq!(
            store
                .sync_state(&peer, crate::store::test_helpers::parsed("plex:1"), "c1")
                .await
                .unwrap(),
            None
        );
        assert!(store.live_grants(&peer).await.unwrap().is_empty());
        assert!(
            !store
                .is_granted(&peer, crate::store::test_helpers::parsed("plex:1"))
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .grant_library(&peer, crate::store::test_helpers::parsed("plex:1"), "alice")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .grant_library(
                    &PeerId::from("no-such".to_owned()),
                    crate::store::test_helpers::parsed("plex:1"),
                    "alice"
                )
                .await
                .unwrap(),
            None
        );
    }
}
