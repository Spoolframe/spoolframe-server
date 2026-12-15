//! Who each source is shared with here (P9-12): `library_sources` and
//! `source_grants`. A source is a library of a Plex server, by the
//! `LibraryId` clients know it by; its definition is the config's, and
//! only its sharing is kept here.
//!
//! A source is everyone's (guests too) unless an admin narrowed it to
//! some people. One with no row is everyone's: rows are added for new
//! sources as the catalog is replaced ([`Store::add_sources`]) and never
//! deleted for a source that went, so one added back is shared as it was.
//! Paired servers are not governed here, but by `federation_grants`.

use std::collections::BTreeSet;

use sqlx::Row;

use super::{Store, StoreError};

/// One source's sharing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSharing {
    /// The source's `LibraryId`, as written.
    pub source: String,
    /// Shared with every account here, guests too.
    pub everyone: bool,
    /// Who it is shared with besides, as principals are written
    /// (`local:<uuid>`, `portable:<identity>`), in order. Kept while
    /// `everyone` is on, so turning it off again narrows it as it was.
    pub people: BTreeSet<String>,
    /// Who last changed it, and when (Unix seconds); `None` until someone
    /// did.
    pub changed: Option<(String, i64)>,
}

impl Store {
    /// Add a row, shared with everyone, for each of `sources` that has
    /// none: what a replaced catalog does with its sources. A source that
    /// has one keeps it, and none is deleted. The sources added.
    pub async fn add_sources(&self, sources: &[String]) -> Result<Vec<String>, StoreError> {
        let mut tx = self.begin_write().await?;
        let now = self.now();
        let mut added = Vec::new();
        for source in sources {
            let done = sqlx::query(
                "INSERT INTO library_sources (id, everyone, created_at) VALUES (?1, 1, ?2) \
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(source)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            if done.rows_affected() > 0 {
                added.push(source.clone());
            }
        }
        tx.commit().await?;
        Ok(added)
    }

    /// Every source with a row, by id.
    pub async fn source_sharing(&self) -> Result<Vec<SourceSharing>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, everyone, changed_by, changed_at FROM library_sources ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        let grants: Vec<(String, String)> = sqlx::query_as(
            "SELECT source, principal FROM source_grants ORDER BY source, principal",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut sharing = Vec::with_capacity(rows.len());
        for row in rows {
            let source: String = row.try_get("id")?;
            let changed_by: Option<String> = row.try_get("changed_by")?;
            let changed_at: Option<i64> = row.try_get("changed_at")?;
            let people = grants
                .iter()
                .filter(|(s, _)| *s == source)
                .map(|(_, p)| p.clone())
                .collect();
            sharing.push(SourceSharing {
                everyone: row.try_get::<i64, _>("everyone")? != 0,
                people,
                changed: changed_by.zip(changed_at),
                source,
            });
        }
        Ok(sharing)
    }

    /// Share `source` with everyone or not, and with `people` besides, by
    /// `by`: its grants become `people`, each kept with when it was first
    /// granted. A source with no row gets one.
    pub async fn set_source_sharing(
        &self,
        source: &str,
        everyone: bool,
        people: &BTreeSet<String>,
        by: &str,
    ) -> Result<(), StoreError> {
        let now = self.now();
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO library_sources (id, everyone, created_at, changed_by, changed_at) \
             VALUES (?1, ?2, ?4, ?3, ?4) \
             ON CONFLICT (id) DO UPDATE SET everyone = ?2, changed_by = ?3, changed_at = ?4",
        )
        .bind(source)
        .bind(everyone)
        .bind(by)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let held: Vec<String> =
            sqlx::query_scalar("SELECT principal FROM source_grants WHERE source = ?1")
                .bind(source)
                .fetch_all(&mut *tx)
                .await?;
        for gone in held.iter().filter(|p| !people.contains(*p)) {
            sqlx::query("DELETE FROM source_grants WHERE source = ?1 AND principal = ?2")
                .bind(source)
                .bind(gone)
                .execute(&mut *tx)
                .await?;
        }
        for new in people.iter().filter(|p| !held.contains(p)) {
            sqlx::query(
                "INSERT INTO source_grants (source, principal, granted_by, granted_at) \
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(source)
            .bind(new)
            .bind(by)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Put `source`'s row back as `row` was, or take it out with its
    /// grants when it had none: undoing a sharing written ahead of an add
    /// that failed.
    pub async fn restore_source_sharing(
        &self,
        source: &str,
        row: Option<&SourceSharing>,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_write().await?;
        sqlx::query("DELETE FROM source_grants WHERE source = ?1")
            .bind(source)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM library_sources WHERE id = ?1")
            .bind(source)
            .execute(&mut *tx)
            .await?;
        if let Some(row) = row {
            let now = self.now();
            let (by, at) = match &row.changed {
                Some((by, at)) => (Some(by.as_str()), Some(*at)),
                None => (None, None),
            };
            sqlx::query(
                "INSERT INTO library_sources (id, everyone, created_at, changed_by, changed_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(source)
            .bind(row.everyone)
            .bind(now)
            .bind(by)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            for person in &row.people {
                sqlx::query(
                    "INSERT INTO source_grants (source, principal, granted_by, granted_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(source)
                .bind(person)
                .bind(by.unwrap_or("server"))
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sqlx::Sqlite;

    use super::super::test_helpers::{state_dir, test_store};
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn people(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    const ALICE: &str = "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c";
    const BOB: &str = "local:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4d";

    /// A new source gets a row shared with everyone; one with a row keeps
    /// it; a source no longer configured keeps its row.
    #[tokio::test]
    async fn a_replace_adds_rows_for_new_sources_and_keeps_the_rest() {
        let store = test_store("sources-reconcile").await;
        let added = store
            .add_sources(&ids(&["plex:1", "plex:2"]))
            .await
            .unwrap();
        assert_eq!(added, ids(&["plex:1", "plex:2"]));
        store
            .set_source_sharing("plex:2", false, &people(&[ALICE]), "admin")
            .await
            .unwrap();
        // plex:2 is gone from the config, plex:3 is new.
        let added = store
            .add_sources(&ids(&["plex:1", "plex:3"]))
            .await
            .unwrap();
        assert_eq!(added, ids(&["plex:3"]));
        let sharing = store.source_sharing().await.unwrap();
        let by_id: Vec<(&str, bool)> = sharing
            .iter()
            .map(|s| (s.source.as_str(), s.everyone))
            .collect();
        assert_eq!(
            by_id,
            [("plex:1", true), ("plex:2", false), ("plex:3", true)]
        );
        assert_eq!(sharing[1].people, people(&[ALICE]));
    }

    /// Narrowing replaces the people, records who changed it, and keeps
    /// the grants through turning everyone back on.
    #[tokio::test]
    async fn sharing_is_set_whole_and_kept_through_everyone() {
        let store = test_store("sources-set").await;
        store
            .set_source_sharing("plex:cabin:3", false, &people(&[ALICE, BOB]), "admin")
            .await
            .unwrap();
        store
            .set_source_sharing("plex:cabin:3", true, &people(&[BOB]), "root")
            .await
            .unwrap();
        let sharing = store.source_sharing().await.unwrap();
        assert_eq!(sharing.len(), 1);
        let one = &sharing[0];
        assert!(one.everyone);
        assert_eq!(one.people, people(&[BOB]));
        assert_eq!(
            one.changed.as_ref().map(|(by, _)| by.as_str()),
            Some("root")
        );
    }

    /// A deleted user's grants go with them.
    #[tokio::test]
    async fn a_deleted_user_s_grants_go() {
        let store = test_store("sources-delete-user").await;
        let id = store
            .add_user("carol", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let carol = crate::principal::Principal::LocalUser(id).to_string();
        store
            .set_source_sharing("plex:1", false, &people(&[&carol, ALICE]), "admin")
            .await
            .unwrap();
        store.delete_user("carol").await.unwrap();
        let sharing = store.source_sharing().await.unwrap();
        assert_eq!(sharing[0].people, people(&[ALICE]));
    }

    /// Carry-over: a library with a live grant to a paired server before
    /// migration 0066 is a source shared with everyone after; a revoked
    /// grant's library gets no row.
    #[tokio::test]
    async fn the_migration_makes_a_source_of_each_library_shared_with_a_pair() {
        let dir = state_dir("sources-migration").await;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.as_ref().join(super::super::DB_FILE))
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::pool::PoolOptions::<Sqlite>::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let mut before = crate::store::migrator();
        before.migrations = before
            .iter()
            .filter(|m| m.version < 66)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        before.run(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO federation_peers \
               (id, server_id, endpoint_id, display_name, paired_by, paired_at) \
               VALUES ('p', 'mzxw6ytbojtg633c', 'k', 'Bob''s server', 'alice', 1), \
                      ('q', 'mzxw6ytbojtg633d', 'l', 'Dave''s server', 'alice', 1); \
             INSERT INTO federation_grants (id, peer, library, granted_by, granted_at, revoked_at) \
               VALUES ('g1', 'p', 'plex:1', 'alice', 1, NULL), \
                      ('g2', 'q', 'plex:1', 'alice', 1, NULL), \
                      ('g3', 'p', 'plex:cabin:3', 'alice', 1, NULL), \
                      ('g4', 'p', 'plex:2', 'alice', 1, 5);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let store = Store::open(dir.as_ref()).await.unwrap();
        let sharing = store.source_sharing().await.unwrap();
        let carried: Vec<(&str, bool)> = sharing
            .iter()
            .map(|s| (s.source.as_str(), s.everyone))
            .collect();
        assert_eq!(carried, [("plex:1", true), ("plex:cabin:3", true)]);
        assert!(sharing.iter().all(|s| s.people.is_empty()));
    }
}
