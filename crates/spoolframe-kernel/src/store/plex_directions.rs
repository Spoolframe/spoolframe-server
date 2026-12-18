//! Which way each person's watch state syncs with their Plex account on
//! each Plex server (P9-12): their choice, Off, To Plex, From Plex or
//! Both; Both until they choose.

use std::collections::HashMap;

use spoolframe_admin_api::SyncDirection;

use super::ids::PlexServerId;
use super::{Store, StoreError};
use crate::principal::Principal;

impl Store {
    /// `principal`'s direction on each server they chose one for, by the
    /// server's id.
    pub async fn plex_sync_directions(
        &self,
        principal: Principal,
    ) -> Result<HashMap<PlexServerId, SyncDirection>, StoreError> {
        let rows: Vec<(PlexServerId, String)> = sqlx::query_as(
            "SELECT server, direction FROM plex_sync_directions WHERE principal = ?1",
        )
        .bind(principal.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(server, name)| Some((server, SyncDirection::from_config_name(&name)?)))
            .collect())
    }

    /// `principal`'s direction on `server`: Both until they choose.
    pub async fn plex_sync_direction(
        &self,
        principal: Principal,
        server: &PlexServerId,
    ) -> Result<SyncDirection, StoreError> {
        Ok(self
            .plex_sync_directions(principal)
            .await?
            .get(server)
            .copied()
            .unwrap_or(SyncDirection::Both))
    }

    /// Seed each `(principal, server, direction)` of `rows` (review of
    /// P9-12), once: a direction already chosen is kept, and nothing is
    /// written after the first seed. Whether this seeded.
    pub async fn seed_plex_sync_directions(
        &self,
        rows: &[(Principal, PlexServerId, SyncDirection)],
    ) -> Result<bool, StoreError> {
        let mut tx = self.begin_write().await?;
        let seeded: Option<i64> = sqlx::query_scalar("SELECT seeded_at FROM plex_sync_seeded")
            .fetch_optional(&mut *tx)
            .await?;
        if seeded.is_some() {
            return Ok(false);
        }
        let now = self.now();
        for (principal, server, direction) in rows {
            sqlx::query(
                "INSERT INTO plex_sync_directions (principal, server, direction, changed_at) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (principal, server) DO NOTHING",
            )
            .bind(principal.to_string())
            .bind(server)
            .bind(direction.config_name())
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO plex_sync_seeded (seeded_at) VALUES (?1)")
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Sync `principal`'s watch state `direction` on `server`.
    pub async fn set_plex_sync_direction(
        &self,
        principal: Principal,
        server: &PlexServerId,
        direction: SyncDirection,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO plex_sync_directions (principal, server, direction, changed_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (principal, server) DO UPDATE SET direction = ?3, changed_at = ?4",
        )
        .bind(principal.to_string())
        .bind(server)
        .bind(direction.config_name())
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::test_store;
    use super::*;

    #[tokio::test]
    async fn a_person_syncs_both_ways_until_they_choose_per_server() {
        let store = test_store("plex-directions").await;
        let id = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let alice = Principal::LocalUser(id);
        assert_eq!(
            store
                .plex_sync_direction(alice, &"plex".into())
                .await
                .unwrap(),
            SyncDirection::Both
        );
        store
            .set_plex_sync_direction(alice, &"cabin".into(), SyncDirection::ToPlex)
            .await
            .unwrap();
        store
            .set_plex_sync_direction(alice, &"cabin".into(), SyncDirection::FromPlex)
            .await
            .unwrap();
        assert_eq!(
            store
                .plex_sync_direction(alice, &"cabin".into())
                .await
                .unwrap(),
            SyncDirection::FromPlex
        );
        assert_eq!(
            store
                .plex_sync_direction(alice, &"plex".into())
                .await
                .unwrap(),
            SyncDirection::Both
        );
        store.delete_user("alice").await.unwrap();
        assert!(store.plex_sync_directions(alice).await.unwrap().is_empty());
    }
}
