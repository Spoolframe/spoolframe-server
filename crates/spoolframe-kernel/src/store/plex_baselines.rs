//! The Plex watch sync's baseline (P3-12): what each person's Plex
//! account listed on each Plex server at their last run. Plex lists only
//! what was watched or started, so an item it listed then and lacks now
//! was marked unwatched there. Kept here so a restart does not forget it.
//!
//! A baseline belongs to the link it was listed under: each link made or
//! removed counts the user's link generation up and drops their
//! baselines, and a run under an earlier generation keeps nothing.

use std::collections::HashMap;

use spoolframe_types::{ExternalId, MediaId};

use super::ids::PlexServerId;
use super::users::LocalUserId;
use super::{Store, StoreError};

/// One item as a baseline has it: as Plex listed it, or as Plex was told
/// it is by a push it acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListedState {
    pub watched: bool,
    pub position_ms: Option<i64>,
    /// Plex's time for it, Unix seconds; `None` when Plex gave none.
    pub plex_at: Option<i64>,
}

/// What a user's account listed on one Plex server at their last run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlexBaseline {
    /// When the rows that run planned from were read, Unix seconds.
    pub read_at: i64,
    /// State here older than this (Unix seconds) that Plex lacks is not
    /// sent where Plex's state is taken too: what the account listed
    /// before it is not known.
    pub held_before: Option<i64>,
    /// By the server's own id (`plex:movie:11`).
    pub items: HashMap<String, ListedState>,
}

/// A user's link as the sync follows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlexSyncLink {
    /// Counted up at each link made or removed.
    pub generation: i64,
    /// What the account listed before this link's first run on a server
    /// is not known: a user from before baselines were kept, or a link
    /// still being made.
    pub unknown: bool,
}

impl Store {
    /// `user`'s link as the sync follows it: generation 0, nothing
    /// unknown, for a user whose link never changed since baselines were
    /// kept.
    pub async fn plex_sync_link(&self, user: LocalUserId) -> Result<PlexSyncLink, StoreError> {
        let row: Option<(i64, bool)> =
            sqlx::query_as("SELECT generation, unknown FROM plex_sync_links WHERE user_id = ?1")
                .bind(user)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row
            .map(|(generation, unknown)| PlexSyncLink {
                generation,
                unknown,
            })
            .unwrap_or_default())
    }

    /// `user`'s link is being made or removed: their baselines go, a run
    /// under the link before keeps nothing, and what the next link
    /// listed before is unknown until [`Store::plex_sync_linked`] says it
    /// was made here. The new generation; none for a user who is gone.
    pub async fn plex_sync_relinking(&self, user: LocalUserId) -> Result<i64, StoreError> {
        let mut tx = self.begin_write().await?;
        let generation: Option<i64> = sqlx::query_scalar(
            "INSERT INTO plex_sync_links (user_id, generation, unknown) \
             SELECT id, 1, 1 FROM users WHERE id = ?1 \
             ON CONFLICT (user_id) DO UPDATE SET generation = generation + 1, unknown = 1 \
             RETURNING generation",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM plex_sync_baselines WHERE user_id = ?1")
            .bind(user)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(generation.unwrap_or_default())
    }

    /// `user`'s link of `generation` was made here: the sync knows all
    /// it lists from its first run. A baseline kept under it until now
    /// goes: a run that read the link while it was being made may have
    /// listed the account before it.
    pub async fn plex_sync_linked(
        &self,
        user: LocalUserId,
        generation: i64,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_write().await?;
        let linked = sqlx::query(
            "UPDATE plex_sync_links SET unknown = 0 WHERE user_id = ?1 AND generation = ?2",
        )
        .bind(user)
        .bind(generation)
        .execute(&mut *tx)
        .await?;
        if linked.rows_affected() > 0 {
            sqlx::query("DELETE FROM plex_sync_baselines WHERE user_id = ?1 AND generation = ?2")
                .bind(user)
                .bind(generation)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `user`'s baseline on `server` under link `generation`, if a run
    /// kept one.
    pub async fn plex_sync_baseline(
        &self,
        user: LocalUserId,
        server: &PlexServerId,
        generation: i64,
    ) -> Result<Option<PlexBaseline>, StoreError> {
        // One snapshot: a relink between the two reads cannot give a
        // baseline without its items.
        let mut tx = self.pool.begin().await?;
        let head: Option<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT read_at, held_before FROM plex_sync_baselines \
             WHERE user_id = ?1 AND server_id = ?2 AND generation = ?3",
        )
        .bind(user)
        .bind(server)
        .bind(generation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((read_at, held_before)) = head else {
            return Ok(None);
        };
        let items = listed(&mut tx, user, server).await?;
        tx.commit().await?;
        Ok(Some(PlexBaseline {
            read_at,
            held_before,
            items,
        }))
    }

    /// Keep `baseline` as `user`'s on `server`, in place of the one
    /// before, unless their link is no longer `link`, as the run read it
    /// before it read the link itself: then nothing is kept. Whether it
    /// was. Only the items that changed are written.
    ///
    /// A link being made since counts as changed, and so does one made
    /// since (`unknown` cleared): a run that began while it was being
    /// made may have listed the account before it.
    pub async fn replace_plex_sync_baseline(
        &self,
        user: LocalUserId,
        server: &PlexServerId,
        link: PlexSyncLink,
        baseline: &PlexBaseline,
    ) -> Result<bool, StoreError> {
        let mut tx = self.begin_write().await?;
        let now: Option<(i64, bool)> =
            sqlx::query_as("SELECT generation, unknown FROM plex_sync_links WHERE user_id = ?1")
                .bind(user)
                .fetch_optional(&mut *tx)
                .await?;
        let now = now.map_or_else(PlexSyncLink::default, |(generation, unknown)| {
            PlexSyncLink {
                generation,
                unknown,
            }
        });
        if now != link {
            return Ok(false);
        }
        let generation = link.generation;
        sqlx::query(
            "INSERT INTO plex_sync_baselines (user_id, server_id, generation, read_at, held_before) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (user_id, server_id) DO UPDATE SET generation = excluded.generation, \
               read_at = excluded.read_at, held_before = excluded.held_before",
        )
        .bind(user)
        .bind(server)
        .bind(generation)
        .bind(baseline.read_at)
        .bind(baseline.held_before)
        .execute(&mut *tx)
        .await?;
        let kept = listed(&mut tx, user, server).await?;
        for media_id in kept.keys().filter(|m| !baseline.items.contains_key(*m)) {
            sqlx::query(
                "DELETE FROM plex_sync_listed WHERE user_id = ?1 AND server_id = ?2 AND media_id = ?3",
            )
            .bind(user)
            .bind(server)
            .bind(media_id)
            .execute(&mut *tx)
            .await?;
        }
        for (media_id, state) in &baseline.items {
            if kept.get(media_id) == Some(state) {
                continue;
            }
            sqlx::query(
                "INSERT INTO plex_sync_listed \
                   (user_id, server_id, media_id, watched, position_ms, plex_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT (user_id, server_id, media_id) DO UPDATE SET \
                   watched = excluded.watched, position_ms = excluded.position_ms, \
                   plex_at = excluded.plex_at",
            )
            .bind(user)
            .bind(server)
            .bind(media_id)
            .bind(state.watched)
            .bind(state.position_ms)
            .bind(state.plex_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// The keys on `server` found to hold another item than `user`'s
    /// state was saved for, by the server's own id, each with the ids
    /// that state had then. Kept over a relink: they are the server's.
    pub async fn plex_sync_strangers(
        &self,
        user: LocalUserId,
        server: &PlexServerId,
    ) -> Result<HashMap<MediaId, Vec<ExternalId>>, StoreError> {
        let rows: Vec<(MediaId, String)> = sqlx::query_as(
            "SELECT media_id, saved_ids FROM plex_sync_strangers \
             WHERE user_id = ?1 AND server_id = ?2",
        )
        .bind(user)
        .bind(server)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(media_id, ids)| {
                let ids = serde_json::from_str(&ids).map_err(super::decode_error)?;
                Ok((media_id, ids))
            })
            .collect()
    }

    /// `media_id`'s key on `server` holds another item than `user`'s
    /// state saved with `ids`.
    pub async fn set_plex_sync_stranger(
        &self,
        user: LocalUserId,
        server: &PlexServerId,
        media_id: &MediaId,
        ids: &[ExternalId],
    ) -> Result<(), StoreError> {
        let ids = serde_json::to_string(ids).expect("strings always serialize");
        sqlx::query(
            "INSERT INTO plex_sync_strangers (user_id, server_id, media_id, saved_ids) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (user_id, server_id, media_id) DO UPDATE SET saved_ids = excluded.saved_ids",
        )
        .bind(user)
        .bind(server)
        .bind(media_id)
        .bind(ids)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `media_id`'s key on `server` holds the item `user`'s state is of
    /// again.
    pub async fn forget_plex_sync_stranger(
        &self,
        user: LocalUserId,
        server: &PlexServerId,
        media_id: &MediaId,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM plex_sync_strangers \
             WHERE user_id = ?1 AND server_id = ?2 AND media_id = ?3",
        )
        .bind(user)
        .bind(server)
        .bind(media_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// The items of `user`'s baseline on `server`.
async fn listed(
    conn: &mut sqlx::SqliteConnection,
    user: LocalUserId,
    server: &PlexServerId,
) -> Result<HashMap<String, ListedState>, sqlx::Error> {
    let rows: Vec<(String, bool, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT media_id, watched, position_ms, plex_at FROM plex_sync_listed \
         WHERE user_id = ?1 AND server_id = ?2",
    )
    .bind(user)
    .bind(server)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(media_id, watched, position_ms, plex_at)| {
            (
                media_id,
                ListedState {
                    watched,
                    position_ms,
                    plex_at,
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::test_store;
    use super::*;

    fn watched_at(at: i64) -> ListedState {
        ListedState {
            watched: true,
            position_ms: None,
            plex_at: Some(at),
        }
    }

    fn baseline(read_at: i64, items: &[(&str, ListedState)]) -> PlexBaseline {
        PlexBaseline {
            read_at,
            held_before: None,
            items: items
                .iter()
                .map(|(id, state)| ((*id).to_owned(), *state))
                .collect(),
        }
    }

    /// A baseline replaces the one before whole: an item no longer in it
    /// is gone, a changed one is as it is now.
    #[tokio::test]
    async fn a_baseline_replaces_the_one_before() {
        let store = test_store("plex-baseline-replace").await;
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let first = baseline(
            100,
            &[
                ("plex:movie:11", watched_at(50)),
                ("plex:movie:12", watched_at(60)),
            ],
        );
        assert!(
            store
                .replace_plex_sync_baseline(alice, &"plex".into(), PlexSyncLink::default(), &first)
                .await
                .unwrap()
        );
        let mut second = baseline(
            200,
            &[
                ("plex:movie:12", watched_at(150)),
                ("plex:movie:13", watched_at(160)),
            ],
        );
        second.held_before = Some(100);
        store
            .replace_plex_sync_baseline(alice, &"plex".into(), PlexSyncLink::default(), &second)
            .await
            .unwrap();
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), 0)
                .await
                .unwrap(),
            Some(second)
        );
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"cabin".into(), 0)
                .await
                .unwrap(),
            None
        );
    }

    /// A link made or removed drops the user's baselines, and a run still
    /// going under the link before keeps none.
    #[tokio::test]
    async fn relinking_clears_the_stored_baseline() {
        let store = test_store("plex-baseline-relink").await;
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let kept = baseline(100, &[("plex:movie:11", watched_at(50))]);
        store
            .replace_plex_sync_baseline(alice, &"plex".into(), PlexSyncLink::default(), &kept)
            .await
            .unwrap();
        let generation = store.plex_sync_relinking(alice).await.unwrap();
        assert_eq!(
            store.plex_sync_link(alice).await.unwrap(),
            PlexSyncLink {
                generation,
                unknown: true
            }
        );
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), generation)
                .await
                .unwrap(),
            None
        );
        // Nor is anything left under the old generation.
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), 0)
                .await
                .unwrap(),
            None
        );
        // The old link's run ends after the relink: it keeps nothing.
        assert!(
            !store
                .replace_plex_sync_baseline(alice, &"plex".into(), PlexSyncLink::default(), &kept)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), generation)
                .await
                .unwrap(),
            None
        );
        store.plex_sync_linked(alice, generation).await.unwrap();
        assert!(!store.plex_sync_link(alice).await.unwrap().unknown);
    }

    /// A run that began while a link was being made read the link before
    /// it may have reached the new account: what it lists may be the old
    /// account's. Kept before the link is in place, it is dropped when it
    /// is; kept after, it is refused.
    #[tokio::test]
    async fn a_run_inside_the_relink_window_keeps_nothing_for_the_new_link() {
        let store = test_store("plex-baseline-relink-window").await;
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let old = baseline(100, &[("plex:movie:11", watched_at(50))]);
        let generation = store.plex_sync_relinking(alice).await.unwrap();
        let read = store.plex_sync_link(alice).await.unwrap();
        assert!(
            store
                .replace_plex_sync_baseline(alice, &"plex".into(), read, &old)
                .await
                .unwrap()
        );
        store.plex_sync_linked(alice, generation).await.unwrap();
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), generation)
                .await
                .unwrap(),
            None
        );
        assert!(
            !store
                .replace_plex_sync_baseline(alice, &"plex".into(), read, &old)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .plex_sync_baseline(alice, &"plex".into(), generation)
                .await
                .unwrap(),
            None
        );
    }

    /// A key found to hold another item is kept per server, over a
    /// relink, until forgotten.
    #[tokio::test]
    async fn a_stranger_key_is_kept_over_a_relink_until_forgotten() {
        let store = test_store("plex-strangers").await;
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let ids = [ExternalId::from("plex://movie/film-12")];
        store
            .set_plex_sync_stranger(
                alice,
                &"plex".into(),
                &"plex:movie:11".parse().unwrap(),
                &ids,
            )
            .await
            .unwrap();
        store.plex_sync_relinking(alice).await.unwrap();
        assert_eq!(
            store
                .plex_sync_strangers(alice, &"plex".into())
                .await
                .unwrap(),
            HashMap::from([("plex:movie:11".parse().unwrap(), ids.to_vec())])
        );
        assert!(
            store
                .plex_sync_strangers(alice, &"cabin".into())
                .await
                .unwrap()
                .is_empty()
        );
        store
            .forget_plex_sync_stranger(alice, &"plex".into(), &"plex:movie:11".parse().unwrap())
            .await
            .unwrap();
        assert!(
            store
                .plex_sync_strangers(alice, &"plex".into())
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A user deleted before their Plex link is let go has nothing to
    /// relink: no row is made for them.
    #[tokio::test]
    async fn relinking_a_user_who_is_gone_keeps_nothing() {
        let store = test_store("plex-baseline-gone").await;
        let gone = LocalUserId::generate();
        assert_eq!(store.plex_sync_relinking(gone).await.unwrap(), 0);
        assert_eq!(
            store.plex_sync_link(gone).await.unwrap(),
            PlexSyncLink::default()
        );
    }

    /// Carry-over: every user from before baselines were kept may have
    /// synced with the listing kept in memory. What their account listed
    /// before is unknown; a user added since has none to miss.
    #[tokio::test]
    async fn the_upgrade_marks_every_user_s_earlier_listing_unknown() {
        let dir = super::super::test_helpers::state_dir("plex-baseline-migration").await;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.as_ref().join(super::super::DB_FILE))
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let mut before = crate::store::migrator();
        before.migrations = before
            .iter()
            .filter(|m| m.version < 72)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        before.run(&pool).await.unwrap();
        let alice = LocalUserId::generate();
        sqlx::query("INSERT INTO users (id, username, created_at) VALUES (?1, 'alice', 0)")
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = Store::open(dir.as_ref()).await.unwrap();
        assert_eq!(
            store.plex_sync_link(alice).await.unwrap(),
            PlexSyncLink {
                generation: 0,
                unknown: true
            }
        );
        let bob = store
            .add_user("bob", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        assert!(!store.plex_sync_link(bob).await.unwrap().unknown);
    }
}
