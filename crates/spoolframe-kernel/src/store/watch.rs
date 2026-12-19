//! Watch state rows (P1-14). The rules (thresholds, throttling) live in
//! `crate::watch`; this is storage.

use std::collections::{HashMap, HashSet};

use sqlx::{QueryBuilder, Sqlite};

use spoolframe_policy::watch::WatchRules;
use spoolframe_types::{ExternalId, MediaId, PlaybackState};

use super::{Store, StoreError};
use crate::principal::Principal;

/// One item's state for one principal.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct WatchRow {
    pub media_id: MediaId,
    pub show_id: Option<MediaId>,
    pub position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub watched: bool,
    pub updated_at: i64,
}

impl WatchRow {
    /// The state clients are shown of it, by `rules`.
    pub fn state(&self, rules: &WatchRules) -> PlaybackState {
        let position = self
            .position_ms
            .map(|p| std::time::Duration::from_millis(p.max(0) as u64));
        rules.playback_state(position, self.watched)
    }
}

/// What a user's watch state says of one top-level item (a movie, or a
/// show by its episodes): what a library is filtered and ordered by
/// (`watched`, `last_played`), whichever catalog it is in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    /// Its episodes watched, or 1 for a watched movie.
    pub watched: u32,
    /// Whether any is in progress.
    pub started: bool,
    /// When its state last changed (Unix seconds): a show's latest
    /// episode's.
    pub last: Option<i64>,
}

impl Seen {
    /// Its state: a show of `leaves` episodes is watched once that many
    /// are; one with some watched or started is in progress.
    pub fn state(&self, leaves: Option<u32>, show: bool) -> spoolframe_types::WatchedState {
        use spoolframe_types::WatchedState;
        let all = if show {
            leaves.is_some_and(|l| l > 0 && self.watched >= l)
        } else {
            self.watched > 0
        };
        if all {
            WatchedState::Watched
        } else if self.watched > 0 || self.started {
            WatchedState::InProgress
        } else {
            WatchedState::Unwatched
        }
    }

    /// Each top-level item's of `rows`, a user's: by a movie's id, or by
    /// the show's on each of its episodes' rows. One played less than
    /// `started_after_ms` and not watched has a time, and is not started.
    pub fn of_rows(rows: &[WatchRow], started_after_ms: i64) -> HashMap<MediaId, Seen> {
        let mut seen: HashMap<MediaId, Seen> = HashMap::new();
        for row in rows {
            let top = row.show_id.as_ref().unwrap_or(&row.media_id);
            let entry = seen.entry(top.clone()).or_default();
            if row.watched {
                entry.watched += 1;
            } else if row.position_ms.is_some_and(|p| p >= started_after_ms) {
                entry.started = true;
            }
            entry.last = entry.last.max(Some(row.updated_at));
        }
        seen
    }
}

/// A state to save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchUpdate<'a> {
    pub media_id: &'a MediaId,
    pub show_id: Option<&'a MediaId>,
    pub external_ids: &'a [ExternalId],
    /// For an episode, its show's external ids, as the catalog gives them:
    /// kept as `show_id`'s (`store::next_up::keep_show_ids`), and what finds the
    /// rows of the show's other copies a finish ends the run of
    /// (`spoolframe:next-up-remove`). None for a movie, or not known.
    pub show_ids: &'a [ExternalId],
    pub position_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub watched: bool,
    /// Clear a "removed from Continue watching" for the item (P1-22): the
    /// user played or marked it. Not for state taken from elsewhere
    /// (PX-04): hides are this server's own.
    pub unhide: bool,
}

/// When a title's state is saved as of ([`Store::save_title_watch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsOf {
    /// Now, whatever state there is.
    Now,
    /// Then (Unix seconds), only when newer than the state there is: an
    /// entry written once is older the second time (PX-38).
    Newer(i64),
    /// Then, unless the state there is is newer: where a playback ended
    /// (FD-107), which the same second's own report does not refuse.
    NotOlder(i64),
}

/// [`Store::title_rows`]: principal, then the title's ids as a JSON array.
const TITLE_ROWS: &str = "SELECT DISTINCT media_id FROM watch_state_ids \
     WHERE principal = ?1 AND external_id IN (SELECT value FROM json_each(?2)) \
     ORDER BY media_id";

/// A title's rows as the caller of [`Store::save_title_watch`] read them
/// ([`Store::title_rows`] of `ids`), which it chose the row to write and
/// the rows to fold from.
#[derive(Debug, Clone, Copy)]
pub struct TitleRows<'a> {
    pub ids: &'a [ExternalId],
    pub rows: &'a [MediaId],
}

/// What [`Store::save_title_watch`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum TitleSaved {
    /// Written: the row under its key before, if there was one.
    Written(Option<WatchRow>),
    /// Not written: the state there is is newer ([`AsOf`]).
    Older,
    /// Not written: the title's rows are no longer those the caller
    /// chose from (another write folded or moved one since). It reads
    /// them again.
    Moved,
}

impl TitleSaved {
    /// The row before, when it was written.
    pub fn written(self) -> Option<Option<WatchRow>> {
        match self {
            TitleSaved::Written(before) => Some(before),
            TitleSaved::Older | TitleSaved::Moved => None,
        }
    }
}

impl From<Option<i64>> for AsOf {
    fn from(at: Option<i64>) -> Self {
        at.map_or(AsOf::Now, AsOf::Newer)
    }
}

impl Store {
    /// Save one item's state, with its external ids.
    pub async fn save_watch(
        &self,
        principal: Principal,
        update: WatchUpdate<'_>,
    ) -> Result<(), StoreError> {
        self.save_watch_at(principal, update, self.now()).await
    }

    /// [`Store::save_watch`], as of `updated_at` (Unix seconds) rather than
    /// now: for state taken from elsewhere (PX-04's Plex sync), which keeps
    /// the time it changed there.
    pub async fn save_watch_at(
        &self,
        principal: Principal,
        update: WatchUpdate<'_>,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        write_watch(&mut tx, &principal, &update, updated_at, None).await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`Store::save_watch_at`], only if `updated_at` is newer than the
    /// item's state as it is, if it has one (PX-38's offline watch: newest
    /// wins, whichever device it came from): whether it was written.
    pub async fn save_watch_if_newer(
        &self,
        principal: Principal,
        update: WatchUpdate<'_>,
        updated_at: i64,
    ) -> Result<bool, StoreError> {
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        let stored: Option<i64> = sqlx::query_scalar(
            "SELECT updated_at FROM watch_state WHERE principal = ?1 AND media_id = ?2",
        )
        .bind(&principal)
        .bind(update.media_id)
        .fetch_optional(&mut *tx)
        .await?;
        if stored.is_some_and(|stored| stored >= updated_at) {
            return Ok(false);
        }
        write_watch(&mut tx, &principal, &update, updated_at, None).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// [`Store::save_watch_at`], only if the item's row is still `seen`
    /// (`None`: it had none): for state planned from rows read a while
    /// ago (the Plex sync's pull), which must not replace one saved since.
    /// Whether it was written.
    pub async fn save_watch_unless_changed(
        &self,
        principal: Principal,
        update: WatchUpdate<'_>,
        updated_at: i64,
        seen: Option<&WatchRow>,
    ) -> Result<bool, StoreError> {
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        let stored: Option<WatchRow> = sqlx::query_as(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE principal = ?1 AND media_id = ?2",
        )
        .bind(&principal)
        .bind(update.media_id)
        .fetch_optional(&mut *tx)
        .await?;
        if stored.as_ref() != seen {
            return Ok(false);
        }
        write_watch(&mut tx, &principal, &update, updated_at, None).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Save one title's state (P8-03): `update`, now, or as of `at` and
    /// only when newer than the state under its key; and `folded`, the
    /// title's other rows on paired servers' keys, go in the same
    /// transaction, as this one is its newest state.
    ///
    /// The row and `folded` were chosen from the title's rows as read
    /// before this transaction (`resolved`): they are read again in it,
    /// and when they differ nothing is written ([`TitleSaved::Moved`]).
    /// Else a write between the two that folded a paired server's row
    /// into this server's own would leave an as-of write nothing newer to
    /// find under the key it chose, and the old state written back.
    ///
    /// A write as of a time clears a hide (`update.unhide`) only when the
    /// hide is no newer than that time: the card was removed after the
    /// person was there.
    pub async fn save_title_watch(
        &self,
        principal: Principal,
        update: WatchUpdate<'_>,
        folded: &[MediaId],
        resolved: Option<TitleRows<'_>>,
        at: impl Into<AsOf>,
    ) -> Result<TitleSaved, StoreError> {
        let at = at.into();
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        if let Some(resolved) = resolved {
            let rows: Vec<MediaId> = if resolved.ids.is_empty() {
                Vec::new()
            } else {
                sqlx::query_scalar(TITLE_ROWS)
                    .bind(&principal)
                    .bind(serde_json::to_string(resolved.ids).expect("strings serialize"))
                    .fetch_all(&mut *tx)
                    .await?
            };
            if rows != resolved.rows {
                return Ok(TitleSaved::Moved);
            }
        }
        let before: Option<WatchRow> = sqlx::query_as(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE principal = ?1 AND media_id = ?2",
        )
        .bind(&principal)
        .bind(update.media_id)
        .fetch_optional(&mut *tx)
        .await?;
        // The title's newest state, under its key or a folded one: what
        // an offline write must be newer than, and whether the title was
        // watched before this write (Next up's runs end when it turns
        // watched).
        let newest: Option<(i64, bool)> = sqlx::query_as(
            "SELECT updated_at, watched FROM watch_state WHERE principal = ?1 \
             AND (media_id = ?2 OR media_id IN (SELECT value FROM json_each(?3))) \
             ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(&principal)
        .bind(update.media_id)
        .bind(serde_json::to_string(folded).expect("strings serialize"))
        .fetch_optional(&mut *tx)
        .await?;
        let refused = match (at, newest) {
            (AsOf::Newer(at), Some((updated_at, _))) => updated_at >= at,
            // Times are whole seconds, so a tie cannot be ordered. The
            // play's own report of the same second does not refuse its
            // end (FD-107), but a watched state does refuse a write that
            // is not: a pause early in a second never undoes a watched
            // mark another device made later in it. Of the two orders a
            // tie may hide, that one loses a mark the user made or
            // reached; the other only keeps a position a second longer.
            (AsOf::NotOlder(at), Some((updated_at, watched))) => {
                updated_at > at || (updated_at == at && watched && !update.watched)
            }
            _ => false,
        };
        if refused {
            return Ok(TitleSaved::Older);
        }
        let at = match at {
            AsOf::Now => None,
            AsOf::Newer(at) | AsOf::NotOlder(at) => Some(at),
        };
        // A hide newer than the time written as of stays.
        if let (Some(at), true) = (at, update.unhide) {
            sqlx::query(
                "DELETE FROM continue_hidden WHERE principal = ?1 AND media_id = ?2 \
                 AND hidden_at <= ?3",
            )
            .bind(&principal)
            .bind(update.media_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        let update = WatchUpdate {
            unhide: update.unhide && at.is_none(),
            ..update
        };
        write_watch(
            &mut tx,
            &principal,
            &update,
            at.unwrap_or_else(|| self.now()),
            newest.map(|(_, watched)| watched),
        )
        .await?;
        for row in folded {
            // Its ids go with it (ON DELETE CASCADE).
            sqlx::query(
                "DELETE FROM watch_state WHERE principal = ?1 AND media_id = ?2 \
                 AND media_id LIKE 'fed:%'",
            )
            .bind(&principal)
            .bind(row)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(TitleSaved::Written(before))
    }

    /// The keys `principal`'s state of a title with one of `title_ids`
    /// is under (P8-03).
    pub async fn title_rows(
        &self,
        principal: Principal,
        title_ids: &[ExternalId],
    ) -> Result<Vec<MediaId>, StoreError> {
        if title_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(TITLE_ROWS)
            .bind(principal.to_string())
            .bind(serde_json::to_string(title_ids).expect("strings serialize"))
            .fetch_all(&self.pool)
            .await?)
    }

    /// [`Store::title_rows`] for many titles at once (P8-05): each key
    /// with the id of `title_ids` it is kept under, for a search's hits to
    /// pick their own from.
    pub async fn title_rows_by_id(
        &self,
        principal: Principal,
        title_ids: &[ExternalId],
    ) -> Result<Vec<(ExternalId, MediaId)>, StoreError> {
        if title_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_as(
            "SELECT DISTINCT external_id, media_id FROM watch_state_ids \
             WHERE principal = ?1 AND external_id IN (SELECT value FROM json_each(?2)) \
             ORDER BY media_id",
        )
        .bind(principal.to_string())
        .bind(serde_json::to_string(title_ids).expect("strings serialize"))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Remove `media_id` (a movie or an episode: the card, never a show)
    /// from `principal`'s Continue watching and Next up, until its watch
    /// state changes (P1-22). `external_ids` let the hide follow the item
    /// to a new key.
    pub async fn hide_continue(
        &self,
        principal: Principal,
        media_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<(), StoreError> {
        let principal = principal.to_string();
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO continue_hidden (principal, media_id, hidden_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT (principal, media_id) DO UPDATE SET hidden_at = excluded.hidden_at",
        )
        .bind(&principal)
        .bind(media_id)
        .bind(self.now())
        .execute(&mut *tx)
        .await?;
        for id in external_ids {
            // As `watch_state_ids`: a paired server's item never takes an
            // id from this server's own (M8-04), so a hide here still
            // follows the local item to a new key.
            sqlx::query(
                "INSERT INTO continue_hidden_ids (principal, media_id, external_id) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT (principal, external_id) DO UPDATE SET media_id = excluded.media_id \
                 WHERE excluded.media_id NOT LIKE 'fed:%' \
                    OR continue_hidden_ids.media_id LIKE 'fed:%'",
            )
            .bind(&principal)
            .bind(media_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Undo [`Store::hide_continue`].
    pub async fn unhide_continue(
        &self,
        principal: Principal,
        media_id: &MediaId,
    ) -> Result<(), StoreError> {
        // One statement: it takes the writer when it starts, so it needs
        // no transaction of its own.
        clear_hidden(&self.pool, &principal.to_string(), media_id).await
    }

    /// Clear the hide of `media_id` without a state written: progress
    /// within the write throttle still counts as playing it.
    pub async fn clear_hidden(
        &self,
        principal: Principal,
        media_id: &MediaId,
    ) -> Result<(), StoreError> {
        // Throttled progress reports usually have nothing to clear. A
        // DELETE, even of no rows, would still acquire SQLite's writer.
        // Read outside a transaction; a concurrent hide is seen on the
        // next progress report, without an in-memory invalidation cache.
        let hidden: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM continue_hidden \
             WHERE principal = ?1 AND media_id = ?2)",
        )
        .bind(principal.to_string())
        .bind(media_id)
        .fetch_one(&self.pool)
        .await?;
        if !hidden {
            return Ok(());
        }
        // One statement: it takes the writer when it starts, so it needs
        // no transaction of its own.
        clear_hidden(&self.pool, &principal.to_string(), media_id).await
    }

    /// What `principal` removed from Continue watching or Next up: the
    /// MediaIds of those cards.
    pub async fn hidden(&self, principal: Principal) -> Result<HashSet<MediaId>, StoreError> {
        let ids: Vec<MediaId> =
            sqlx::query_scalar("SELECT media_id FROM continue_hidden WHERE principal = ?1")
                .bind(principal.to_string())
                .fetch_all(&self.pool)
                .await?;
        Ok(ids.into_iter().collect())
    }

    /// The key an item with one of `external_ids` is hidden under, when
    /// `media_id` itself is not hidden. That key is the item's earlier one
    /// only if the item has left it, which the caller checks before
    /// [`Store::move_hidden`].
    pub async fn hidden_under_another_key(
        &self,
        principal: Principal,
        media_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<Option<MediaId>, StoreError> {
        self.under_another_key(
            "continue_hidden",
            "continue_hidden_ids",
            principal,
            media_id,
            external_ids,
        )
        .await
    }

    /// Move the hide of `from` to `to` (the item got a new key), unless
    /// `to` is hidden by now.
    pub async fn move_hidden(
        &self,
        principal: Principal,
        from: &MediaId,
        to: &MediaId,
    ) -> Result<(), StoreError> {
        // The ids follow through ON UPDATE CASCADE.
        sqlx::query(
            "UPDATE continue_hidden SET media_id = ?3 WHERE principal = ?1 AND media_id = ?2 \
             AND NOT EXISTS (SELECT 1 FROM continue_hidden WHERE principal = ?1 AND media_id = ?3)",
        )
        .bind(principal.to_string())
        .bind(from)
        .bind(to)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The key an item with one of `external_ids` has state under, when
    /// `media_id` itself has none. That key is the item's earlier one only
    /// if the item has left it, which the caller checks before
    /// [`Store::move_watch`]: the same film in two libraries is two items
    /// with the same external ids.
    pub async fn watch_under_another_key(
        &self,
        principal: Principal,
        media_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<Option<MediaId>, StoreError> {
        self.under_another_key(
            "watch_state",
            "watch_state_ids",
            principal,
            media_id,
            external_ids,
        )
        .await
    }

    /// The key in `table` that an item with one of `external_ids` is
    /// under (its ids in `ids_table`), when `media_id` itself is not
    /// there: one query, the absence of `media_id` in its WHERE.
    async fn under_another_key(
        &self,
        table: &'static str,
        ids_table: &'static str,
        principal: Principal,
        media_id: &MediaId,
        external_ids: &[ExternalId],
    ) -> Result<Option<MediaId>, StoreError> {
        if external_ids.is_empty() {
            return Ok(None);
        }
        let principal = principal.to_string();
        // The table names are this module's constants, never input.
        let mut query: QueryBuilder<Sqlite> = QueryBuilder::new(format!(
            "SELECT i.media_id FROM {ids_table} i WHERE i.principal = "
        ));
        query.push_bind(&principal).push(format!(
            " AND NOT EXISTS (SELECT 1 FROM {table} o WHERE o.principal = i.principal \
               AND o.media_id = "
        ));
        query.push_bind(media_id).push(") AND i.external_id IN (");
        let mut ids = query.separated(", ");
        for id in external_ids {
            ids.push_bind(id);
        }
        query.push(") LIMIT 1");
        Ok(query
            .build_query_scalar()
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Move the state under `from` to `to` (the item got a new key). The
    /// caller looked for `from` and asked the catalog about it before
    /// this, and `to` may have a state by now (the Plex sync wrote one):
    /// then nothing moves, in the one statement that checks.
    pub async fn move_watch(
        &self,
        principal: Principal,
        from: &MediaId,
        to: &MediaId,
    ) -> Result<(), StoreError> {
        let principal = principal.to_string();
        // The ids follow through ON UPDATE CASCADE.
        let moved = sqlx::query(
            "UPDATE watch_state SET media_id = ?3 WHERE principal = ?1 AND media_id = ?2 \
             AND NOT EXISTS (SELECT 1 FROM watch_state WHERE principal = ?1 AND media_id = ?3)",
        )
        .bind(&principal)
        .bind(from)
        .bind(to)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if moved > 0 {
            tracing::info!(%principal, %from, %to, "watch state re-linked");
        }
        Ok(())
    }

    /// Every state `principal` has.
    pub async fn all_watch(&self, principal: Principal) -> Result<Vec<WatchRow>, StoreError> {
        Ok(sqlx::query_as(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE principal = ?1",
        )
        .bind(principal.to_string())
        .fetch_all(&self.pool)
        .await?)
    }

    /// The external ids each of `principal`'s states is kept with, by key:
    /// what tells whether a key still holds the item it was saved for.
    pub async fn all_watch_ids(
        &self,
        principal: Principal,
    ) -> Result<HashMap<MediaId, Vec<ExternalId>>, StoreError> {
        let rows: Vec<(MediaId, ExternalId)> = sqlx::query_as(
            "SELECT media_id, external_id FROM watch_state_ids WHERE principal = ?1",
        )
        .bind(principal.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut ids: HashMap<MediaId, Vec<ExternalId>> = HashMap::new();
        for (media_id, external_id) in rows {
            ids.entry(media_id).or_default().push(external_id);
        }
        Ok(ids)
    }

    /// `principal`'s states of this server's own items, the most recently
    /// changed first: a page of `limit` from `offset`, and how many there
    /// are (PX-42's `watch_history`, over MCP, which names no feature: a
    /// paired server's items are not in it, L2). By the
    /// `watch_state_recent` index.
    pub async fn watch_history(
        &self,
        principal: Principal,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<WatchRow>, u32), StoreError> {
        let rows = sqlx::query_as(concat!(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE principal = ?1 AND ",
            own_item!("media_id"),
            " ORDER BY updated_at DESC, media_id LIMIT ?2 OFFSET ?3"
        ))
        .bind(principal.to_string())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let (total,): (i64,) = sqlx::query_as(concat!(
            "SELECT count(*) FROM watch_state WHERE principal = ?1 AND ",
            own_item!("media_id")
        ))
        .bind(principal.to_string())
        .fetch_one(&self.pool)
        .await?;
        Ok((rows, u32::try_from(total).unwrap_or(u32::MAX)))
    }

    /// The states of `media_ids`, in one query.
    pub async fn watch_states(
        &self,
        principal: Principal,
        media_ids: &[MediaId],
    ) -> Result<HashMap<MediaId, WatchRow>, StoreError> {
        if media_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut query: QueryBuilder<Sqlite> = QueryBuilder::new(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE principal = ",
        );
        query
            .push_bind(principal.to_string())
            .push(" AND media_id IN (");
        let mut ids = query.separated(", ");
        for id in media_ids {
            ids.push_bind(id);
        }
        query.push(")");
        let rows: Vec<WatchRow> = query.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|r| (r.media_id.clone(), r)).collect())
    }

    /// Items started (position at least `min_position_ms`) and not
    /// watched, most recently updated first; a paired server's (`fed:`)
    /// only with `federated` (P8-02).
    pub async fn in_progress(
        &self,
        principal: Principal,
        min_position_ms: i64,
        limit: u32,
        federated: bool,
    ) -> Result<Vec<WatchRow>, StoreError> {
        Ok(sqlx::query_as(concat!(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state \
             WHERE principal = ?1 AND watched = 0 AND position_ms >= ?2 AND ",
            own_item!("media_id", unless "?4"),
            " ORDER BY updated_at DESC LIMIT ?3"
        ))
        .bind(principal.to_string())
        .bind(min_position_ms)
        .bind(limit)
        .bind(federated)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The episodes of `show_ids` started (position at least
    /// `min_position_ms`) and not watched, whatever their number: what
    /// keeps a show out of Next up, past Continue watching's length too.
    pub async fn in_progress_in_shows(
        &self,
        principal: Principal,
        min_position_ms: i64,
        show_ids: &[MediaId],
    ) -> Result<Vec<WatchRow>, StoreError> {
        if show_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query: QueryBuilder<Sqlite> = QueryBuilder::new(
            "SELECT media_id, show_id, position_ms, duration_ms, watched, updated_at \
             FROM watch_state WHERE watched = 0 AND principal = ",
        );
        query
            .push_bind(principal.to_string())
            .push(" AND position_ms >= ")
            .push_bind(min_position_ms)
            .push(" AND show_id IN (");
        let mut ids = query.separated(", ");
        for id in show_ids {
            ids.push_bind(id);
        }
        query.push(")");
        Ok(query.build_query_as().fetch_all(&self.pool).await?)
    }

    /// Every user's started and unwatched items, the most recently played
    /// first, each once: what frame previews are made for first (P3-13).
    pub async fn in_progress_anyone(&self, limit: u32) -> Result<Vec<MediaId>, StoreError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT media_id FROM watch_state \
             WHERE watched = 0 AND position_ms > 0 \
             GROUP BY media_id ORDER BY MAX(updated_at) DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        // One an older build kept that is not a media id has no previews
        // to make: left out, as its lookup failed then, and never the rest.
        Ok(rows
            .into_iter()
            .filter_map(|(id,)| id.parse().ok())
            .collect())
    }

    /// Shows with an episode watched or in progress since `since` (Unix
    /// seconds), the most recently active first, a page of `limit` from
    /// `offset`; a paired server's
    /// (`fed:`) only with `federated` (P8-02).
    pub async fn active_shows(
        &self,
        principal: Principal,
        since: i64,
        limit: u32,
        offset: u32,
        federated: bool,
    ) -> Result<Vec<MediaId>, StoreError> {
        Ok(sqlx::query_scalar(concat!(
            "SELECT show_id FROM watch_state \
             WHERE principal = ?1 AND show_id IS NOT NULL AND updated_at >= ?2 AND ",
            own_item!("show_id", unless "?4"),
            " GROUP BY show_id ORDER BY max(updated_at) DESC, show_id LIMIT ?3 OFFSET ?5"
        ))
        .bind(principal.to_string())
        .bind(since)
        .bind(limit)
        .bind(federated)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The watched episodes of `show_id`, with when each was last
    /// watched (Unix seconds).
    pub async fn watched_in_show(
        &self,
        principal: Principal,
        show_id: &MediaId,
    ) -> Result<HashMap<MediaId, i64>, StoreError> {
        let rows: Vec<(MediaId, i64)> = sqlx::query_as(
            "SELECT media_id, updated_at FROM watch_state \
             WHERE principal = ?1 AND show_id = ?2 AND watched = 1",
        )
        .bind(principal.to_string())
        .bind(show_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }
}

async fn clear_hidden<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    principal: &str,
    media_id: &MediaId,
) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM continue_hidden WHERE principal = ?1 AND media_id = ?2")
        .bind(principal)
        .bind(media_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Write one item's state, with its external ids, in `tx`. An episode
/// turning watched here ends the removed runs of its show
/// ([`super::next_up::end_runs`]), as of `updated_at`, in the same
/// transaction: written after a remove, it ends it, whatever the second.
/// `was_watched`: whether the title was watched before, read across the
/// rows folded into this one; `None`, by this row alone.
async fn write_watch(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    principal: &str,
    update: &WatchUpdate<'_>,
    updated_at: i64,
    was_watched: Option<bool>,
) -> Result<(), StoreError> {
    // What the row was, for a write of watched only: whether it turns
    // watched now, and its show when the write does not name one
    // (another copy's write, P8-03). A progress write reads nothing.
    let before: Option<(bool, Option<MediaId>)> = if update.watched {
        sqlx::query_as(
            "SELECT watched, show_id FROM watch_state WHERE principal = ?1 AND media_id = ?2",
        )
        .bind(principal)
        .bind(update.media_id)
        .fetch_optional(&mut **tx)
        .await?
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO watch_state \
           (principal, media_id, show_id, position_ms, duration_ms, watched, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (principal, media_id) DO UPDATE SET \
           show_id = coalesce(excluded.show_id, watch_state.show_id), \
           position_ms = excluded.position_ms, \
           duration_ms = coalesce(excluded.duration_ms, watch_state.duration_ms), \
           watched = excluded.watched, \
           updated_at = excluded.updated_at",
    )
    .bind(principal)
    .bind(update.media_id)
    .bind(update.show_id)
    .bind(update.position_ms)
    .bind(update.duration_ms)
    .bind(update.watched)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;
    for id in update.external_ids {
        // An id names one item: if it was another row's, it is this
        // one's now; but a paired server's item never takes one from this
        // server's own (P8-03): what that server says of its items does
        // not move a state here.
        sqlx::query(
            "INSERT INTO watch_state_ids (principal, media_id, external_id) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (principal, external_id) DO UPDATE SET media_id = excluded.media_id \
             WHERE excluded.media_id NOT LIKE 'fed:%' OR watch_state_ids.media_id LIKE 'fed:%'",
        )
        .bind(principal)
        .bind(update.media_id)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    if update.unhide {
        clear_hidden(&mut **tx, principal, update.media_id).await?;
    }
    if let Some(show) = update.show_id {
        super::next_up::keep_show_ids(tx, show, update.show_ids).await?;
    }
    let (row_watched, kept_show) = before.unwrap_or_default();
    if update.watched
        && !was_watched.unwrap_or(row_watched)
        && let Some(show) = update.show_id.cloned().or(kept_show)
    {
        super::next_up::end_runs(tx, principal, &show, update.show_ids, updated_at).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{TestStore, test_store};
    use super::*;
    use crate::store::users::LocalUserId;

    const ALICE: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(1)));
    const BOB: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(2)));

    #[tokio::test]
    async fn clearing_nothing_does_not_wait_for_sqlites_writer() {
        let store = store("clear-hidden-read-only").await;
        let mut writer = store.pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *writer)
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            store.clear_hidden(ALICE, &"plex:episode:1".parse().unwrap()),
        )
        .await
        .expect("a no-op clear tried to acquire the writer")
        .unwrap();
        sqlx::query("ROLLBACK").execute(&mut *writer).await.unwrap();
        // A later hide must still be cleared on the next progress report.
        store
            .hide_continue(ALICE, &"plex:episode:1".parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .clear_hidden(ALICE, &"plex:episode:1".parse().unwrap())
            .await
            .unwrap();
        assert!(store.hidden(ALICE).await.unwrap().is_empty());
    }

    fn at<'a>(media_id: &'a str, position_ms: i64, ids: &'a [ExternalId]) -> WatchUpdate<'a> {
        WatchUpdate {
            media_id: crate::store::test_helpers::parsed(media_id),
            show_id: None,
            external_ids: ids,
            show_ids: &[],
            position_ms: Some(position_ms),
            duration_ms: Some(7_000_000),
            watched: false,
            unhide: true,
        }
    }

    /// PX-38: a write as of a time no newer than the state's own is not
    /// made; a newer one is.
    #[tokio::test]
    async fn a_write_if_newer_is_made_only_over_an_older_state() {
        let store = store("if-newer").await;
        let id = "plex:movie:1";
        store
            .save_watch_at(ALICE, at(id, 1_000, &[]), 200)
            .await
            .unwrap();
        let older = store
            .save_watch_if_newer(ALICE, at(id, 2_000, &[]), 200)
            .await
            .unwrap();
        let newer = store
            .save_watch_if_newer(ALICE, at(id, 3_000, &[]), 201)
            .await
            .unwrap();
        let first = store
            .save_watch_if_newer(ALICE, at("plex:movie:2", 4_000, &[]), 1)
            .await
            .unwrap();
        let positions: Vec<_> = store
            .watch_states(
                ALICE,
                &[id.parse().unwrap(), "plex:movie:2".parse().unwrap()],
            )
            .await
            .unwrap()
            .into_values()
            .map(|row| row.position_ms)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(
            (older, newer, first, positions),
            (false, true, true, vec![Some(3_000), Some(4_000)])
        );
    }

    /// P8-03: an offline write older than a paired server's copy's state
    /// of the title is not made, and the copy's newer state stays.
    #[tokio::test]
    async fn a_title_write_older_than_a_folded_copy_s_state_is_not_made() {
        let store = store("title-older").await;
        let remote = "fed:movie:aaaaaaaaaaaaaaaa:plex:movie:1";
        store
            .save_watch_at(ALICE, at(remote, 5_000, &[]), 300)
            .await
            .unwrap();
        let written = store
            .save_title_watch(
                ALICE,
                at("plex:movie:1", 1_000, &[]),
                &[remote.parse().unwrap()],
                None,
                Some(200),
            )
            .await
            .unwrap();
        let kept = store
            .watch_states(ALICE, &[remote.parse().unwrap()])
            .await
            .unwrap();
        assert_eq!(
            (
                written,
                kept.get(crate::store::test_helpers::parsed(remote))
                    .and_then(|row| row.position_ms)
            ),
            (TitleSaved::Older, Some(5_000))
        );
    }

    /// FD-107: the row to write was chosen from the title's rows as they
    /// were read. A write since folded the paired server's row into this
    /// server's own: under the key chosen nothing newer is left to find,
    /// so the write is not made, and the caller reads the rows again.
    #[tokio::test]
    async fn a_title_write_chosen_from_rows_that_moved_since_is_not_made() {
        let store = store("title-moved").await;
        let remote = "fed:movie:aaaaaaaaaaaaaaaa:plex:movie:1";
        let own = "plex:movie:1";
        let ids = [ExternalId::from("tmdb://1")];
        // As the caller read them: the paired server's row alone.
        let read = [remote.parse().unwrap()];
        // Since: this server's own copy played, newer, and the title's ids
        // are its row's.
        store
            .save_watch_at(ALICE, at(own, 600_000, &ids), 300)
            .await
            .unwrap();
        let resolved = TitleRows {
            ids: &ids,
            rows: &read,
        };
        let written = store
            .save_title_watch(
                ALICE,
                at(remote, 184_000, &[]),
                &[],
                Some(resolved),
                AsOf::NotOlder(200),
            )
            .await
            .unwrap();
        let rows = store
            .watch_states(ALICE, &[remote.parse().unwrap(), own.parse().unwrap()])
            .await
            .unwrap();
        assert_eq!(
            (
                written,
                rows.len(),
                rows[crate::store::test_helpers::parsed(own)].position_ms
            ),
            (TitleSaved::Moved, 1, Some(600_000))
        );
    }

    /// A write as of a second refuses no state of that same second (the
    /// play's own report), but a watched one: a pause floored to the
    /// second it was made in does not undo a watched mark another device
    /// made later in that second.
    #[tokio::test]
    async fn a_write_as_of_a_second_keeps_a_watched_state_of_that_second() {
        let store = store("as-of-same-second-watched").await;
        let id = "plex:movie:1";
        let watched = WatchUpdate {
            watched: true,
            ..at(id, 7_000_000, &[])
        };
        store.save_watch_at(ALICE, watched, 300).await.unwrap();
        let written = store
            .save_title_watch(ALICE, at(id, 1_000, &[]), &[], None, AsOf::NotOlder(300))
            .await
            .unwrap();
        let row = store
            .watch_states(ALICE, &[id.parse().unwrap()])
            .await
            .unwrap();
        let row = &row[crate::store::test_helpers::parsed(id)];
        assert_eq!((written, row.watched), (TitleSaved::Older, true));
    }

    /// The play's own report of the same second, not watched, does not
    /// refuse the write as of that second: where the playback ended.
    #[tokio::test]
    async fn a_write_as_of_a_second_replaces_a_position_of_that_second() {
        let store = store("as-of-same-second-position").await;
        let id = "plex:movie:1";
        store
            .save_watch_at(ALICE, at(id, 1_000, &[]), 300)
            .await
            .unwrap();
        store
            .save_title_watch(ALICE, at(id, 2_000, &[]), &[], None, AsOf::NotOlder(300))
            .await
            .unwrap();
        let row = store
            .watch_states(ALICE, &[id.parse().unwrap()])
            .await
            .unwrap();
        assert_eq!(
            row[crate::store::test_helpers::parsed(id)].position_ms,
            Some(2_000)
        );
    }

    /// FD-107: a write as of a time puts the card back in Continue
    /// watching only when it was removed no later than that time.
    #[tokio::test]
    async fn a_write_as_of_a_time_keeps_a_hide_newer_than_it() {
        let store = store("as-of-hide").await;
        let id = "plex:movie:1";
        let hide_at = |at: i64| {
            sqlx::query(
                "INSERT INTO continue_hidden (principal, media_id, hidden_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (principal, media_id) DO UPDATE SET hidden_at = excluded.hidden_at",
            )
            .bind(ALICE.to_string())
            .bind(id)
            .bind(at)
            .execute(&store.pool)
        };
        let played = || WatchUpdate {
            unhide: true,
            ..at(id, 1_000, &[])
        };
        hide_at(300).await.unwrap();
        store
            .save_title_watch(ALICE, played(), &[], None, AsOf::NotOlder(200))
            .await
            .unwrap();
        let kept = store
            .hidden(ALICE)
            .await
            .unwrap()
            .contains(crate::store::test_helpers::parsed(id));
        store
            .save_title_watch(ALICE, played(), &[], None, AsOf::NotOlder(300))
            .await
            .unwrap();
        let cleared = !store
            .hidden(ALICE)
            .await
            .unwrap()
            .contains(crate::store::test_helpers::parsed(id));
        assert_eq!((kept, cleared), (true, true));
    }

    /// PX-42: the most recently changed first, a page at a time, the
    /// principal's own only.
    #[tokio::test]
    async fn the_watch_history_is_newest_first_paged_and_one_s_own() {
        let store = store("history").await;
        for (id, at) in [
            ("plex:movie:1", 100),
            ("plex:movie:2", 300),
            ("plex:movie:3", 200),
        ] {
            store
                .save_watch_at(ALICE, self::at(id, 1_000, &[]), at)
                .await
                .unwrap();
        }
        store
            .save_watch_at(BOB, self::at("plex:movie:9", 1_000, &[]), 400)
            .await
            .unwrap();
        let (page, total) = store.watch_history(ALICE, 0, 2).await.unwrap();
        assert_eq!(total, 3);
        let ids: Vec<String> = page.iter().map(|r| r.media_id.to_string()).collect();
        assert_eq!(ids, ["plex:movie:2", "plex:movie:3"]);
        let (rest, _) = store.watch_history(ALICE, 2, 2).await.unwrap();
        assert_eq!(rest[0].media_id.to_string(), "plex:movie:1");
        assert_eq!(rest.len(), 1);
    }

    #[tokio::test]
    async fn a_hide_is_per_principal_and_cleared_by_a_write_for_that_item_only() {
        let store = store("hidden").await;
        for id in ["plex:movie:1", "plex:episode:70", "plex:episode:71"] {
            store
                .hide_continue(ALICE, crate::store::test_helpers::parsed(id), &[])
                .await
                .unwrap();
        }
        assert_eq!(store.hidden(ALICE).await.unwrap().len(), 3);
        assert!(store.hidden(BOB).await.unwrap().is_empty());

        store
            .save_watch(ALICE, at("plex:movie:1", 120_000, &[]))
            .await
            .unwrap();
        // Another episode of the same show leaves 71 hidden.
        let episode = WatchUpdate {
            show_id: Some(&"plex:show:7".parse().unwrap()),
            ..at("plex:episode:70", 120_000, &[])
        };
        store.save_watch(ALICE, episode).await.unwrap();
        assert_eq!(
            store.hidden(ALICE).await.unwrap(),
            ["plex:episode:71".parse().unwrap()].into()
        );
    }

    #[tokio::test]
    async fn a_write_from_elsewhere_leaves_a_hide_alone() {
        let store = store("hidden-sync").await;
        store
            .hide_continue(ALICE, &"plex:movie:1".parse().unwrap(), &[])
            .await
            .unwrap();
        let synced = WatchUpdate {
            unhide: false,
            ..at("plex:movie:1", 120_000, &[])
        };
        store.save_watch_at(ALICE, synced, 1).await.unwrap();
        assert!(
            store
                .hidden(ALICE)
                .await
                .unwrap()
                .contains(&"plex:movie:1".parse().unwrap())
        );
        store
            .unhide_continue(ALICE, &"plex:movie:1".parse().unwrap())
            .await
            .unwrap();
        assert!(store.hidden(ALICE).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_hide_is_found_and_moved_through_its_external_ids() {
        let store = store("hidden-relink").await;
        let ids = vec![ExternalId::from("imdb://tt0078748")];
        store
            .hide_continue(ALICE, &"plex:movie:1".parse().unwrap(), &ids)
            .await
            .unwrap();
        let old = store
            .hidden_under_another_key(ALICE, &"plex:movie:99".parse().unwrap(), &ids)
            .await
            .unwrap();
        assert_eq!(
            old.as_ref().map(ToString::to_string).as_deref(),
            Some("plex:movie:1")
        );
        store
            .move_hidden(
                ALICE,
                &"plex:movie:1".parse().unwrap(),
                &"plex:movie:99".parse().unwrap(),
            )
            .await
            .unwrap();
        let hidden = store.hidden(ALICE).await.unwrap();
        assert!(
            hidden.contains(&"plex:movie:99".parse().unwrap())
                && !hidden.contains(&"plex:movie:1".parse().unwrap())
        );
    }

    /// M8-04: a paired server's item hidden under a local title's id does
    /// not take the id: the local hide still follows its item.
    #[tokio::test]
    async fn a_paired_server_s_item_takes_no_hide_s_id_from_a_local_one() {
        let store = store("hidden-fed").await;
        let ids = vec![ExternalId::from("imdb://tt0078748")];
        store
            .hide_continue(ALICE, &"plex:movie:1".parse().unwrap(), &ids)
            .await
            .unwrap();
        store
            .hide_continue(
                ALICE,
                &"fed:movie:aaaaaaaaaaaaaaaa:plex:movie:1".parse().unwrap(),
                &ids,
            )
            .await
            .unwrap();
        let old = store
            .hidden_under_another_key(ALICE, &"plex:movie:99".parse().unwrap(), &ids)
            .await
            .unwrap();
        assert_eq!(
            old.as_ref().map(ToString::to_string).as_deref(),
            Some("plex:movie:1")
        );
    }

    async fn store(test: &str) -> TestStore {
        test_store(test).await
    }

    /// Before migration 0015 a removed episode hid its show, stored under
    /// the show's id. Those hides are dropped, so the show comes back; a
    /// movie's and an episode's own stay.
    #[tokio::test]
    async fn the_migration_drops_the_hides_of_shows() {
        let dir = super::super::test_helpers::state_dir("hidden-per-card").await;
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
            .filter(|m| m.version < 15)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        before.run(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO continue_hidden (principal, media_id, hidden_at) \
               VALUES ('local:a', 'plex:show:7', 1), ('local:a', 'plex:movie:1', 2), \
                      ('local:b', 'plex:episode:70', 3); \
             INSERT INTO continue_hidden_ids (principal, media_id, external_id) \
               VALUES ('local:a', 'plex:show:7', 'tvdb://7'), \
                      ('local:a', 'plex:movie:1', 'imdb://tt1');",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let store = Store::open(dir.as_ref()).await.unwrap();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT principal, media_id FROM continue_hidden ORDER BY media_id")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        let ids: Vec<String> = sqlx::query_scalar("SELECT external_id FROM continue_hidden_ids")
            .fetch_all(&store.pool)
            .await
            .unwrap();
        store.pool.close().await;
        assert_eq!(
            rows,
            [
                ("local:b".to_owned(), "plex:episode:70".to_owned()),
                ("local:a".to_owned(), "plex:movie:1".to_owned()),
            ]
        );
        assert_eq!(ids, ["imdb://tt1"]);
    }

    #[tokio::test]
    async fn everyone_s_items_in_progress_come_most_recently_played_first_and_once() {
        let store = store("in-progress-anyone").await;
        store
            .save_watch_at(ALICE, at("plex:movie:1", 60_000, &[]), 100)
            .await
            .unwrap();
        store
            .save_watch_at(BOB, at("plex:movie:2", 60_000, &[]), 300)
            .await
            .unwrap();
        // Alice plays 2 too, earlier than Bob: listed once, as of Bob.
        store
            .save_watch_at(ALICE, at("plex:movie:2", 30_000, &[]), 200)
            .await
            .unwrap();
        let watched = WatchUpdate {
            watched: true,
            ..at("plex:movie:3", 60_000, &[])
        };
        store.save_watch_at(BOB, watched, 400).await.unwrap();
        store
            .save_watch_at(BOB, at("plex:movie:4", 0, &[]), 500)
            .await
            .unwrap();
        let anyone =
            |ids: Vec<MediaId>| -> Vec<String> { ids.iter().map(ToString::to_string).collect() };
        assert_eq!(
            anyone(store.in_progress_anyone(10).await.unwrap()),
            ["plex:movie:2", "plex:movie:1"]
        );
        assert_eq!(
            anyone(store.in_progress_anyone(1).await.unwrap()),
            ["plex:movie:2"]
        );
        // An older build's row whose item is not a media id: left out, the
        // rest still listed.
        sqlx::query("UPDATE watch_state SET media_id = 'future:1' WHERE media_id = 'plex:movie:1'")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            anyone(store.in_progress_anyone(10).await.unwrap()),
            ["plex:movie:2"]
        );
    }

    #[tokio::test]
    async fn each_principal_has_their_own_state() {
        let store = store("principals").await;
        store
            .save_watch(ALICE, at("plex:movie:1", 120_000, &[]))
            .await
            .unwrap();
        store
            .save_watch(BOB, at("plex:movie:1", 900_000, &[]))
            .await
            .unwrap();
        let ids = ["plex:movie:1".parse().unwrap()];
        let alice = store.watch_states(ALICE, &ids).await.unwrap();
        let bob = store.watch_states(BOB, &ids).await.unwrap();
        assert_eq!(
            alice[&"plex:movie:1".parse().unwrap()].position_ms,
            Some(120_000)
        );
        assert_eq!(
            bob[&"plex:movie:1".parse().unwrap()].position_ms,
            Some(900_000)
        );
    }

    #[tokio::test]
    async fn states_are_looked_up_in_one_batch() {
        let store = store("batch").await;
        for n in 0..5 {
            store
                .save_watch(ALICE, at(&format!("plex:movie:{n}"), 70_000, &[]))
                .await
                .unwrap();
        }
        let ids: Vec<MediaId> = (0..8)
            .map(|n| format!("plex:movie:{n}").parse().unwrap())
            .collect();
        assert_eq!(store.watch_states(ALICE, &ids).await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_state_is_found_and_moved_through_its_external_ids() {
        let store = store("relink").await;
        let ids = vec![
            ExternalId::from("imdb://tt0078748"),
            ExternalId::from("tmdb://348"),
        ];
        store
            .save_watch(ALICE, at("plex:movie:1", 120_000, &ids))
            .await
            .unwrap();

        // Plex rebuilt the library: the same movie is now plex:movie:99.
        let new_ids = vec![ExternalId::from("tmdb://348")];
        let old = store
            .watch_under_another_key(ALICE, &"plex:movie:99".parse().unwrap(), &new_ids)
            .await
            .unwrap();
        assert_eq!(
            old.as_ref().map(ToString::to_string).as_deref(),
            Some("plex:movie:1")
        );
        store
            .move_watch(
                ALICE,
                &"plex:movie:1".parse().unwrap(),
                &"plex:movie:99".parse().unwrap(),
            )
            .await
            .unwrap();
        let found = store
            .watch_states(
                ALICE,
                &[
                    "plex:movie:99".parse().unwrap(),
                    "plex:movie:1".parse().unwrap(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[&"plex:movie:99".parse().unwrap()].position_ms,
            Some(120_000)
        );
        // Nothing to move a second time.
        let again = store
            .watch_under_another_key(ALICE, &"plex:movie:99".parse().unwrap(), &new_ids)
            .await
            .unwrap();
        assert_eq!(again, None);
    }

    /// Between the search for an earlier key and the move, something else
    /// (the Plex sync) wrote a state for the new key.
    #[tokio::test]
    async fn a_state_is_not_moved_onto_a_key_that_has_one() {
        let store = store("relink-taken").await;
        let ids = vec![ExternalId::from("imdb://tt0078748")];
        store
            .save_watch(ALICE, at("plex:movie:1", 120_000, &ids))
            .await
            .unwrap();
        store
            .save_watch(ALICE, at("plex:movie:99", 900_000, &[]))
            .await
            .unwrap();
        store
            .move_watch(
                ALICE,
                &"plex:movie:1".parse().unwrap(),
                &"plex:movie:99".parse().unwrap(),
            )
            .await
            .unwrap();
        let found = store
            .watch_states(
                ALICE,
                &[
                    "plex:movie:99".parse().unwrap(),
                    "plex:movie:1".parse().unwrap(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            found[&"plex:movie:1".parse().unwrap()].position_ms,
            Some(120_000)
        );
        assert_eq!(
            found[&"plex:movie:99".parse().unwrap()].position_ms,
            Some(900_000)
        );
    }

    #[tokio::test]
    async fn a_hide_is_not_moved_onto_a_key_that_has_one() {
        let store = store("hidden-relink-taken").await;
        store
            .hide_continue(ALICE, &"plex:movie:1".parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .hide_continue(ALICE, &"plex:movie:99".parse().unwrap(), &[])
            .await
            .unwrap();
        store
            .move_hidden(
                ALICE,
                &"plex:movie:1".parse().unwrap(),
                &"plex:movie:99".parse().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(store.hidden(ALICE).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn another_principal_s_state_is_never_found() {
        let store = store("relink-other").await;
        let ids = vec![ExternalId::from("imdb://tt0078748")];
        store
            .save_watch(BOB, at("plex:movie:1", 120_000, &ids))
            .await
            .unwrap();
        let old = store
            .watch_under_another_key(ALICE, &"plex:movie:99".parse().unwrap(), &ids)
            .await
            .unwrap();
        assert_eq!(old, None);
    }

    #[tokio::test]
    async fn in_progress_is_started_unwatched_newest_first() {
        let store = store("in-progress").await;
        store
            .save_watch(ALICE, at("plex:movie:1", 120_000, &[]))
            .await
            .unwrap();
        store
            .save_watch(ALICE, at("plex:movie:2", 30_000, &[]))
            .await
            .unwrap();
        let mut watched = at("plex:movie:3", 6_900_000, &[]);
        watched.watched = true;
        store.save_watch(ALICE, watched).await.unwrap();
        // Make movie 1 the older one.
        sqlx::query(
            "UPDATE watch_state SET updated_at = updated_at - 100 WHERE media_id = 'plex:movie:1'",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        store
            .save_watch(ALICE, at("plex:movie:4", 200_000, &[]))
            .await
            .unwrap();
        let got: Vec<_> = store
            .in_progress(ALICE, 60_000, 10, false)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.media_id.to_string())
            .collect();
        assert_eq!(got, ["plex:movie:4", "plex:movie:1"]);
    }
}
