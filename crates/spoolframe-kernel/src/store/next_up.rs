//! Shows a principal took off Next up (feature `spoolframe:next-up-remove`):
//! a run removed, or a show blocked. The rules of what Next up shows live
//! in `crate::watch`; this is storage.
//!
//! A removed run is kept as the time it was removed. It ends for good the
//! first time an episode of the show turns watched after that, as of the
//! write's own time: [`end_runs`] clears it in that write's transaction,
//! so the order of a local finish and a remove is the order of their
//! writes, a late sync of an older finish does not end it, and the
//! episode marked unwatched again later does not bring it back.
//!
//! A row stands for the show, not one key of it: another copy (a paired
//! server's, a second library's) that shares one of the row's external
//! ids is kept out by it, and a finish on such a copy ends its run. Home
//! matches its candidates by the ids kept in `show_external_ids`
//! ([`Store::keep_show_ids`]), so it asks the catalog nothing for it.

use std::collections::{HashMap, HashSet};

use spoolframe_types::{ExternalId, MediaId};

use super::{Store, StoreError};
use crate::principal::Principal;

/// Every show a principal took off Next up, each with its own ids, in one
/// pass: the ids are read by the table's key, `(principal, media_id, …)`.
const HIDDEN_ROWS: &str = "SELECT h.media_id, h.blocked_at IS NOT NULL, h.hidden_through, \
       json_group_array(i.external_id) FILTER (WHERE i.external_id IS NOT NULL) \
     FROM next_up_hidden h \
     LEFT JOIN next_up_hidden_ids i ON i.principal = h.principal AND i.media_id = h.media_id \
     WHERE h.principal = ?1 \
     GROUP BY h.media_id";

impl Store {
    /// Take show `show_id`'s current run off `principal`'s Next up, until
    /// an episode of it turns watched after now. `external_ids` (the
    /// show's) find its other copies, and the show at a new key.
    pub async fn hide_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<(), StoreError> {
        // The run reaches to now, the server's time: an episode finished
        // before, though written after (an offline device, a sync), is
        // part of it.
        self.put_next_up(
            principal,
            show_id,
            external_ids,
            "INSERT INTO next_up_hidden (principal, media_id, hidden_through) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (principal, media_id) DO UPDATE SET \
               hidden_through = excluded.hidden_through",
        )
        .await
    }

    /// Undo [`Store::hide_next_up`]; a block stays.
    pub async fn unhide_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
    ) -> Result<(), StoreError> {
        self.clear_next_up(principal, show_id, "hidden_through", "blocked_at")
            .await
    }

    /// Keep show `show_id` off `principal`'s Next up until
    /// [`Store::unblock_next_up`]. Blocked again, it keeps when it was
    /// first.
    pub async fn block_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<(), StoreError> {
        self.put_next_up(
            principal,
            show_id,
            external_ids,
            "INSERT INTO next_up_hidden (principal, media_id, blocked_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT (principal, media_id) DO UPDATE SET \
               blocked_at = coalesce(next_up_hidden.blocked_at, excluded.blocked_at)",
        )
        .await
    }

    /// Undo [`Store::block_next_up`]; a removed run stays removed.
    pub async fn unblock_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
    ) -> Result<(), StoreError> {
        self.clear_next_up(principal, show_id, "blocked_at", "hidden_through")
            .await
    }

    /// Write a row of `show_id` by `upsert` (?1 the principal, ?2 the
    /// show, ?3 now), with `external_ids` kept as the row's, in one
    /// transaction.
    async fn put_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
        external_ids: &[ExternalId],
        upsert: &'static str,
    ) -> Result<(), StoreError> {
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        if !external_ids.is_empty() {
            // A row at the key whose ids are known and share none of these
            // is another show's, one Plex gave the key before (a rebuild):
            // it goes, so this show takes neither its block nor its run,
            // nor adds its ids to it.
            sqlx::query(
                "DELETE FROM next_up_hidden WHERE principal = ?1 AND media_id = ?2 \
                 AND EXISTS (SELECT 1 FROM next_up_hidden_ids \
                             WHERE principal = ?1 AND media_id = ?2) \
                 AND NOT EXISTS (SELECT 1 FROM next_up_hidden_ids \
                                 WHERE principal = ?1 AND media_id = ?2 \
                                   AND external_id IN (SELECT value FROM json_each(?3)))",
            )
            .bind(&principal)
            .bind(show_id)
            .bind(serde_json::to_string(external_ids).expect("strings serialize"))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(upsert)
            .bind(&principal)
            .bind(show_id)
            .bind(self.now())
            .execute(&mut *tx)
            .await?;
        add_ids(&mut tx, &principal, show_id, external_ids).await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`clear`] in a transaction of its own.
    async fn clear_next_up(
        &self,
        principal: Principal,
        show_id: &MediaId,
        column: &'static str,
        other: &'static str,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_write().await?;
        clear(&mut tx, &principal.to_string(), show_id, column, other).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every show `principal` took off Next up, removed (a run not ended)
    /// or blocked, each with its own external ids.
    pub async fn next_up_hidden(
        &self,
        principal: Principal,
    ) -> Result<Vec<NextUpHidden>, StoreError> {
        hidden_rows(&self.pool, &principal.to_string()).await
    }

    /// Keep `external_ids` as show `show_id`'s ([`keep_show_ids`]).
    pub async fn keep_show_ids(
        &self,
        show_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<(), StoreError> {
        let mut tx = self.begin_write().await?;
        keep_show_ids(&mut tx, show_id, external_ids).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The ids kept for each of `show_ids` that has some.
    pub async fn show_ids_of(
        &self,
        show_ids: &[MediaId],
    ) -> Result<HashMap<MediaId, Vec<ExternalId>>, StoreError> {
        if show_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(MediaId, ExternalId)> = sqlx::query_as(
            "SELECT show_id, external_id FROM show_external_ids \
             WHERE show_id IN (SELECT value FROM json_each(?1))",
        )
        .bind(serde_json::to_string(show_ids).expect("ids serialize"))
        .fetch_all(&self.pool)
        .await?;
        let mut ids: HashMap<MediaId, Vec<ExternalId>> = HashMap::new();
        for (show, id) in rows {
            ids.entry(show).or_default().push(id);
        }
        Ok(ids)
    }

    /// The shows `principal` blocked, with when (Unix seconds), the most
    /// recently blocked first.
    pub async fn next_up_blocks(
        &self,
        principal: Principal,
    ) -> Result<Vec<(MediaId, i64)>, StoreError> {
        Ok(sqlx::query_as(
            "SELECT media_id, blocked_at FROM next_up_hidden \
             WHERE principal = ?1 AND blocked_at IS NOT NULL \
             ORDER BY blocked_at DESC, media_id",
        )
        .bind(principal.to_string())
        .fetch_all(&self.pool)
        .await?)
    }

    /// The key a show with one of `external_ids` is off Next up under,
    /// when `show_id` itself is not: this server's own keys only, as a
    /// paired server's copy is never moved to (M8-04). That key is the
    /// show's earlier one only if the show has left it, which the caller
    /// checks before [`Store::move_next_up_hidden`].
    pub async fn next_up_hidden_under_another_key(
        &self,
        principal: Principal,
        show_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<Option<MediaId>, StoreError> {
        if external_ids.is_empty() || show_id.namespace() == spoolframe_types::Namespace::Federated
        {
            return Ok(None);
        }
        Ok(sqlx::query_scalar(
            "SELECT i.media_id FROM next_up_hidden_ids i \
             WHERE i.principal = ?1 AND i.media_id NOT LIKE 'fed:%' \
               AND i.external_id IN (SELECT value FROM json_each(?3)) \
               AND NOT EXISTS (SELECT 1 FROM next_up_hidden h \
                               WHERE h.principal = ?1 AND h.media_id = ?2) \
             ORDER BY i.media_id LIMIT 1",
        )
        .bind(principal.to_string())
        .bind(show_id)
        .bind(serde_json::to_string(external_ids).expect("strings serialize"))
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Move the row of `from` to `to` (the show got a new key), unless
    /// `to` has one by now.
    pub async fn move_next_up_hidden(
        &self,
        principal: Principal,
        from: &MediaId,
        to: &MediaId,
    ) -> Result<(), StoreError> {
        // The ids follow through ON UPDATE CASCADE.
        sqlx::query(
            "UPDATE next_up_hidden SET media_id = ?3 WHERE principal = ?1 AND media_id = ?2 \
             AND NOT EXISTS (SELECT 1 FROM next_up_hidden WHERE principal = ?1 AND media_id = ?3)",
        )
        .bind(principal.to_string())
        .bind(from)
        .bind(to)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// A show a principal took off Next up ([`Store::next_up_hidden`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextUpHidden {
    /// The key it was taken off under.
    pub show_id: MediaId,
    /// Blocked, rather than only removed for its run.
    pub blocked: bool,
    /// When its current run was removed (Unix seconds); None when it is
    /// not removed, or its run has ended.
    pub hidden_through: Option<i64>,
    /// The show's external ids, which find its other copies.
    pub external_ids: Vec<ExternalId>,
}

/// Whether row `row` holds the show at `key`, whose kept ids are `ids`:
/// they share an id, or it is the row's key and the two sets of ids do
/// not say they are two shows (a key Plex gave to another show after a
/// rebuild: both known, and disjoint).
fn holds(row_key: &MediaId, row_ids: &[ExternalId], key: &MediaId, ids: &[ExternalId]) -> bool {
    ids.iter().any(|id| row_ids.contains(id))
        || (row_key == key && (ids.is_empty() || row_ids.is_empty()))
}

/// Which of `candidates` (a show's key, with its kept ids) stay off Next
/// up by `hidden`.
pub fn kept_out(
    hidden: &[NextUpHidden],
    candidates: &[(MediaId, Vec<ExternalId>)],
) -> HashSet<MediaId> {
    candidates
        .iter()
        .filter(|(key, ids)| {
            hidden
                .iter()
                .any(|row| holds(&row.show_id, &row.external_ids, key, ids))
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Every row of `principal` ([`Store::next_up_hidden`]), read through `db`.
async fn hidden_rows<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    principal: &str,
) -> Result<Vec<NextUpHidden>, StoreError> {
    let rows: Vec<(MediaId, bool, Option<i64>, String)> = sqlx::query_as(HIDDEN_ROWS)
        .bind(principal)
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(show_id, blocked, hidden_through, ids)| NextUpHidden {
            show_id,
            blocked,
            hidden_through,
            external_ids: serde_json::from_str(&ids).unwrap_or_default(),
        })
        .collect())
}

/// Clear `column` of the row of `show_id`, in `tx`: the row goes when
/// `other` is clear too, and its ids with it (ON DELETE CASCADE).
async fn clear(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    principal: &str,
    show_id: &MediaId,
    column: &'static str,
    other: &'static str,
) -> Result<(), StoreError> {
    // The column names are this module's constants, never input. The
    // delete comes first: a row with both clear breaks the CHECK.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM next_up_hidden WHERE principal = ?1 AND media_id = ?2 \
         AND {other} IS NULL"
    )))
    .bind(principal)
    .bind(show_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE next_up_hidden SET {column} = NULL WHERE principal = ?1 AND media_id = ?2"
    )))
    .bind(principal)
    .bind(show_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// End, in `tx`, every removed run of `principal` that an episode of show
/// `show_id` (with `show_ids`) turning watched as of `at` ends: a row
/// that holds the show ([`holds`]) removed no later than `at`. A row
/// with no block goes; a blocked one keeps its block. With no
/// `show_ids` (Plex's sync knows none), the ids kept for `show_id` stand
/// for them: else a finish on another copy than the removed one would
/// match the row by its key alone, and never end it.
pub(super) async fn end_runs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    principal: &str,
    show_id: &MediaId,
    show_ids: &[ExternalId],
    at: i64,
) -> Result<(), StoreError> {
    let rows = hidden_rows(&mut **tx, principal).await?;
    if !rows.iter().any(|row| row.hidden_through.is_some()) {
        return Ok(());
    }
    let kept: Vec<ExternalId>;
    let show_ids = if show_ids.is_empty() {
        kept = sqlx::query_scalar("SELECT external_id FROM show_external_ids WHERE show_id = ?1")
            .bind(show_id)
            .fetch_all(&mut **tx)
            .await?;
        &kept
    } else {
        show_ids
    };
    for row in rows {
        if row.hidden_through.is_some_and(|removed| removed <= at)
            && holds(&row.show_id, &row.external_ids, show_id, show_ids)
        {
            clear(tx, principal, &row.show_id, "hidden_through", "blocked_at").await?;
        }
    }
    Ok(())
}

/// Keep `external_ids` as show `show_id`'s, in `tx`, in place of what was
/// kept: the catalog's latest answer for the key. None leaves what was
/// kept. Ids already kept are not written again, so an episode's every
/// save costs no write here unless the show's ids changed.
pub(super) async fn keep_show_ids(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    show_id: &MediaId,
    external_ids: &[ExternalId],
) -> Result<(), StoreError> {
    if external_ids.is_empty() {
        return Ok(());
    }
    let ids = serde_json::to_string(external_ids).expect("strings serialize");
    sqlx::query(
        "DELETE FROM show_external_ids WHERE show_id = ?1 \
         AND external_id NOT IN (SELECT value FROM json_each(?2))",
    )
    .bind(show_id)
    .bind(&ids)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO show_external_ids (show_id, external_id) \
         SELECT ?1, value FROM json_each(?2)",
    )
    .bind(show_id)
    .bind(&ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Keep `external_ids` for the row of `show_id`, in `tx`: the row's own,
/// whatever other rows hold the same.
async fn add_ids(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    principal: &str,
    show_id: &MediaId,
    external_ids: &[ExternalId],
) -> Result<(), StoreError> {
    for id in external_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO next_up_hidden_ids (principal, media_id, external_id) \
             VALUES (?1, ?2, ?3)",
        )
        .bind(principal)
        .bind(show_id)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{TestStore, test_store};
    use super::super::watch::WatchUpdate;
    use super::*;
    use crate::store::users::LocalUserId;

    const ALICE: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(1)));
    const BOB: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(2)));
    const SHOW: &str = "plex:show:7";

    async fn store(test: &str) -> TestStore {
        test_store(test).await
    }

    /// Episode `media_id` of the show: watched, or part way.
    fn episode(media_id: &str, watched: bool) -> WatchUpdate<'_> {
        WatchUpdate {
            media_id: crate::store::test_helpers::parsed(media_id),
            show_id: Some(crate::store::test_helpers::parsed(SHOW)),
            external_ids: &[],
            show_ids: &[],
            position_ms: (!watched).then_some(600_000),
            duration_ms: Some(1_200_000),
            watched,
            unhide: true,
        }
    }

    /// Whether the show is off `principal`'s Next up now, as Home judges
    /// it of the show alone.
    async fn kept_out(store: &Store, principal: Principal) -> bool {
        let hidden = store.next_up_hidden(principal).await.unwrap();
        super::kept_out(&hidden, &[(SHOW.parse().unwrap(), Vec::new())])
            .contains(&SHOW.parse().unwrap())
    }

    /// A removed run stays out while episodes are only started, or written
    /// as finished before the remove (a sync of an older watch, arriving
    /// late); an episode finished after it brings the show back.
    #[tokio::test]
    async fn a_removed_run_ends_with_an_episode_finished_after_it() {
        let store = store("next-up-run").await;
        let now = store.now();
        store
            .save_watch_at(ALICE, episode("plex:episode:71", true), now - 100)
            .await
            .unwrap();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await);

        store
            .save_watch_at(ALICE, episode("plex:episode:72", false), now + 10)
            .await
            .unwrap();
        store
            .save_watch_at(ALICE, episode("plex:episode:70", true), now - 50)
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await, "started, or finished before");

        store
            .save_watch_at(ALICE, episode("plex:episode:72", true), now + 20)
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await);
    }

    /// Removed again after a new run, the show is out until the next one.
    #[tokio::test]
    async fn a_second_remove_takes_the_new_run() {
        let store = store("next-up-second-run").await;
        let now = store.now();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .save_watch_at(ALICE, episode("plex:episode:72", true), now + 5)
            .await
            .unwrap();
        store.clock().advance(std::time::Duration::from_secs(10));
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await);
    }

    /// A run ends with the episode turning watched, not with a second
    /// write of an episode watched already, and once ended it stays ended
    /// when the episode is marked unwatched again.
    #[tokio::test]
    async fn a_run_ends_with_a_turn_to_watched_and_for_good() {
        let store = store("next-up-turn").await;
        let now = store.now();
        store
            .save_watch_at(ALICE, episode("plex:episode:71", true), now - 10)
            .await
            .unwrap();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .save_watch_at(ALICE, episode("plex:episode:71", true), now + 5)
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await, "watched already");
        store
            .save_watch_at(ALICE, episode("plex:episode:72", true), now)
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await, "same second, written after");
        store
            .save_watch_at(ALICE, episode("plex:episode:72", false), now + 6)
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await, "ended for good");
    }

    /// A finish on another copy of the show, outside what Home lists,
    /// ends the run of a remove that shares its ids; one on a show whose
    /// ids differ under the same key does not.
    #[tokio::test]
    async fn a_finish_on_another_copy_ends_the_run() {
        let store = store("next-up-copy-finish").await;
        let ids = [ExternalId::from("tvdb://7")];
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &ids)
            .await
            .unwrap();
        let other = [ExternalId::from("tvdb://8")];
        let elsewhere = WatchUpdate {
            show_ids: &other,
            ..episode("plex:episode:71", true)
        };
        store.save_watch(ALICE, elsewhere).await.unwrap();
        assert!(kept_out(&store, ALICE).await, "another show at the key");
        let copy = WatchUpdate {
            show_id: Some(&"fed:show:aaaaaaaaaaaaaaaa:plex:show:7".parse().unwrap()),
            show_ids: &ids,
            ..episode("fed:episode:aaaaaaaaaaaaaaaa:plex:episode:72", true)
        };
        store.save_watch(ALICE, copy).await.unwrap();
        assert!(!kept_out(&store, ALICE).await);
    }

    /// A finish that names no show ids (Plex's sync pulls none) on
    /// another copy ends the run by the ids kept for that copy's show.
    #[tokio::test]
    async fn a_finish_with_no_ids_on_another_copy_ends_the_run_by_its_kept_ids() {
        let store = store("next-up-copy-kept-ids").await;
        let ids = [ExternalId::from("tvdb://7")];
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &ids)
            .await
            .unwrap();
        let other = "plex:show:8";
        store
            .keep_show_ids(crate::store::test_helpers::parsed(other), &ids)
            .await
            .unwrap();
        let pulled = WatchUpdate {
            show_id: Some(crate::store::test_helpers::parsed(other)),
            ..episode("plex:episode:81", true)
        };
        store
            .save_watch_at(ALICE, pulled, store.now() + 5)
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await);
    }

    /// An episode watched on a paired server's copy, then marked watched
    /// here after a remove, does not turn watched: its state was folded
    /// in from the copy, so the run goes on.
    #[tokio::test]
    async fn marking_an_episode_watched_on_another_copy_does_not_end_the_run() {
        let store = store("next-up-folded-watched").await;
        let now = store.now();
        let remote = "fed:episode:aaaaaaaaaaaaaaaa:plex:episode:72";
        let copy = WatchUpdate {
            show_id: Some(&"fed:show:aaaaaaaaaaaaaaaa:plex:show:7".parse().unwrap()),
            ..episode(remote, true)
        };
        store.save_watch_at(ALICE, copy, now - 10).await.unwrap();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();

        store
            .save_title_watch(
                ALICE,
                episode("plex:episode:72", true),
                &[remote.parse().unwrap()],
                None,
                Some(now + 5),
            )
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await);
    }

    /// An episode watched long ago on a paired server's copy, then
    /// unwatched here, then finished here after a remove, turns watched:
    /// the title's newest state was unwatched, so the run ends.
    #[tokio::test]
    async fn finishing_an_episode_unwatched_since_another_copy_s_watch_ends_the_run() {
        let store = store("next-up-folded-older").await;
        let now = store.now();
        let remote = "fed:episode:aaaaaaaaaaaaaaaa:plex:episode:72";
        let copy = WatchUpdate {
            show_id: Some(&"fed:show:aaaaaaaaaaaaaaaa:plex:show:7".parse().unwrap()),
            ..episode(remote, true)
        };
        store.save_watch_at(ALICE, copy, now - 20).await.unwrap();
        store
            .save_watch_at(ALICE, episode("plex:episode:72", false), now - 10)
            .await
            .unwrap();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();

        store
            .save_title_watch(
                ALICE,
                episode("plex:episode:72", true),
                &[remote.parse().unwrap()],
                None,
                Some(now + 5),
            )
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await);
    }

    /// A key Plex gave to another show (its ids and the row's both known,
    /// and disjoint) starts a row of its own: the earlier show's block is
    /// not the new one's, and undoing the new one's remove leaves it on
    /// Next up.
    #[tokio::test]
    async fn another_show_at_a_row_s_key_does_not_take_its_block() {
        let store = store("next-up-reused-key").await;
        store
            .block_next_up(
                ALICE,
                &SHOW.parse().unwrap(),
                &[ExternalId::from("tvdb://1")],
            )
            .await
            .unwrap();
        let other = [ExternalId::from("tvdb://2")];
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &other)
            .await
            .unwrap();
        store
            .unhide_next_up(ALICE, &SHOW.parse().unwrap())
            .await
            .unwrap();

        let hidden = store.next_up_hidden(ALICE).await.unwrap();
        let out = super::kept_out(&hidden, &[(SHOW.parse().unwrap(), other.to_vec())]);
        assert!(out.is_empty(), "{hidden:?}");
    }

    /// Home reads every row with its ids by the ids table's key, not by a
    /// search of the person's ids per row.
    #[tokio::test]
    async fn the_rows_are_read_by_their_ids_key() {
        let store = store("next-up-plan").await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {HIDDEN_ROWS}"
        )))
        .bind("local:a")
        .fetch_all(&store.pool)
        .await
        .unwrap();
        let ids: Vec<&str> = plan
            .iter()
            .map(|(.., detail)| detail.as_str())
            .filter(|d| d.contains(" i ") || d.ends_with(" i"))
            .collect();
        assert!(ids.iter().any(|d| d.contains("media_id=?")), "{plan:?}");
    }

    /// A row keeps out every copy that shares one of its ids, and its own
    /// key unless the ids kept for the key say it is another show.
    #[test]
    fn a_row_keeps_out_the_show_s_copies_not_another_show_at_its_key() {
        let copy: MediaId = "fed:show:aaaaaaaaaaaaaaaa:plex:show:7".parse().unwrap();
        let row = NextUpHidden {
            show_id: SHOW.parse().unwrap(),
            blocked: true,
            hidden_through: None,
            external_ids: vec![ExternalId::from("tvdb://1")],
        };
        let candidates = [
            (copy.clone(), vec![ExternalId::from("tvdb://1")]),
            (
                "plex:show:8".parse().unwrap(),
                vec![ExternalId::from("tvdb://2")],
            ),
        ];
        assert_eq!(
            super::kept_out(std::slice::from_ref(&row), &candidates),
            HashSet::from([copy])
        );
        let at_key = |ids: Vec<ExternalId>| {
            super::kept_out(std::slice::from_ref(&row), &[(SHOW.parse().unwrap(), ids)])
                .contains(&SHOW.parse().unwrap())
        };
        assert!(at_key(Vec::new()), "ids not known");
        assert!(at_key(vec![ExternalId::from("tvdb://1")]));
        assert!(!at_key(vec![ExternalId::from("tvdb://9")]), "another show");
    }

    /// A block holds through new watching; the remove and the block are
    /// undone each on its own; the other person's Next up has neither.
    #[tokio::test]
    async fn a_block_holds_and_each_undo_lifts_its_own() {
        let store = store("next-up-block").await;
        store
            .block_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        let after = store.now() + 5;
        store
            .save_watch_at(ALICE, episode("plex:episode:72", true), after)
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await);
        assert!(!kept_out(&store, BOB).await);

        store
            .unhide_next_up(ALICE, &SHOW.parse().unwrap())
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await, "still blocked");
        // Removed again after that episode: a new run.
        store.clock().advance(std::time::Duration::from_secs(10));
        store
            .hide_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .unblock_next_up(ALICE, &SHOW.parse().unwrap())
            .await
            .unwrap();
        assert!(kept_out(&store, ALICE).await, "still removed");
        store
            .unhide_next_up(ALICE, &SHOW.parse().unwrap())
            .await
            .unwrap();
        assert!(!kept_out(&store, ALICE).await);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM next_up_hidden")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// The blocks are the principal's own, the latest first, each when it
    /// was first blocked.
    #[tokio::test]
    async fn blocks_are_listed_newest_first_and_one_s_own() {
        let store = store("next-up-blocks").await;
        store
            .block_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        let first = store.now();
        store.clock().advance(std::time::Duration::from_secs(5));
        store
            .block_next_up(ALICE, &"plex:show:8".parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .block_next_up(ALICE, &SHOW.parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .hide_next_up(ALICE, &"plex:show:9".parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .block_next_up(BOB, &"plex:show:6".parse().unwrap(), &[])
            .await
            .unwrap();

        assert_eq!(
            store.next_up_blocks(ALICE).await.unwrap(),
            [
                ("plex:show:8".parse().unwrap(), first + 5),
                (SHOW.parse().unwrap(), first)
            ]
        );
    }

    /// The row follows its show to a new key by the show's ids; a paired
    /// server's show takes no id from a local one's row (M8-04).
    #[tokio::test]
    async fn a_row_is_found_and_moved_through_its_external_ids() {
        let store = store("next-up-relink").await;
        let ids = vec![ExternalId::from("tvdb://81189")];
        store
            .block_next_up(ALICE, &SHOW.parse().unwrap(), &ids)
            .await
            .unwrap();
        store
            .block_next_up(
                ALICE,
                &"fed:show:aaaaaaaaaaaaaaaa:plex:show:7".parse().unwrap(),
                &ids,
            )
            .await
            .unwrap();
        let old = store
            .next_up_hidden_under_another_key(ALICE, &"plex:show:99".parse().unwrap(), &ids)
            .await
            .unwrap();
        assert_eq!(old.as_ref().map(ToString::to_string).as_deref(), Some(SHOW));

        store
            .move_next_up_hidden(
                ALICE,
                &SHOW.parse().unwrap(),
                &"plex:show:99".parse().unwrap(),
            )
            .await
            .unwrap();

        let blocked: Vec<String> = store
            .next_up_blocks(ALICE)
            .await
            .unwrap()
            .into_iter()
            .map(|(show, _)| show.to_string())
            .collect();
        assert!(blocked.contains(&"plex:show:99".to_owned()), "{blocked:?}");
        assert!(!blocked.contains(&SHOW.to_owned()), "{blocked:?}");
    }
}
