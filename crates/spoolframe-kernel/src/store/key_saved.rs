//! Whether the server's identity key has been saved (RFC-012): by a
//! backup, or by an admin confirming its recovery phrase. Until it has,
//! admins see a banner asking for one.

use super::{Store, StoreError};

/// How the key was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedBy {
    Backup,
    Phrase,
}

impl SavedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            SavedBy::Backup => "backup",
            SavedBy::Phrase => "phrase",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "phrase" => SavedBy::Phrase,
            _ => SavedBy::Backup,
        }
    }
}

/// When and how a key was last saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySaved {
    pub at: i64,
    pub by: SavedBy,
}

/// Record in `db` that the key `endpoint_id` was saved at `now`, `by` a
/// backup or its phrase: [`Store::mark_key_saved`], and the backup CLI's
/// own connection.
pub(crate) async fn mark_key_saved(
    db: impl sqlx::SqliteExecutor<'_>,
    endpoint_id: &spoolframe_protocol_types::EndpointKey,
    by: SavedBy,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO identity_key_saved (endpoint_id, saved_at, how) VALUES (?1, ?2, ?3) \
         ON CONFLICT (endpoint_id) DO UPDATE SET saved_at = excluded.saved_at, how = excluded.how",
    )
    .bind(endpoint_id)
    .bind(now)
    .bind(by.as_str())
    .execute(db)
    .await?;
    Ok(())
}

/// Whether `conn`'s database has the table of saved keys: one an older
/// server left has not.
async fn has_table(conn: &mut sqlx::SqliteConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master \
         WHERE type = 'table' AND name = 'identity_key_saved')",
    )
    .fetch_one(conn)
    .await
}

/// Whether the key `endpoint_id` was saved, through a connection of its
/// own (`secrets seal`, with the server stopped): a database without the
/// table says not.
pub(crate) async fn key_saved_conn(
    conn: &mut sqlx::SqliteConnection,
    endpoint_id: &spoolframe_protocol_types::EndpointKey,
) -> Result<bool, sqlx::Error> {
    if !has_table(conn).await? {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM identity_key_saved WHERE endpoint_id = ?1)")
        .bind(endpoint_id)
        .fetch_one(conn)
        .await
}

/// [`mark_key_saved`] through a connection of its own (the backup CLI);
/// a database an older server left, without the table, is left as it is.
pub async fn mark_key_saved_if_table(
    conn: &mut sqlx::SqliteConnection,
    endpoint_id: &spoolframe_protocol_types::EndpointKey,
    by: SavedBy,
    now: i64,
) -> Result<(), sqlx::Error> {
    if has_table(conn).await? {
        mark_key_saved(conn, endpoint_id, by, now).await?;
    }
    Ok(())
}

/// How long "Later" hides the banner for an admin: 7 days.
pub const LATER_SECS: i64 = 7 * 24 * 60 * 60;

impl Store {
    /// Record that the key `endpoint_id` was saved now, `by` a backup or
    /// its phrase.
    pub async fn mark_key_saved(
        &self,
        endpoint_id: &spoolframe_protocol_types::EndpointKey,
        by: SavedBy,
    ) -> Result<(), StoreError> {
        mark_key_saved(&self.pool, endpoint_id, by, self.now()).await?;
        Ok(())
    }

    /// When the key `endpoint_id` was last saved, if ever.
    pub async fn key_saved(
        &self,
        endpoint_id: &spoolframe_protocol_types::EndpointKey,
    ) -> Result<Option<KeySaved>, StoreError> {
        let row: Option<(i64, String)> =
            sqlx::query_as("SELECT saved_at, how FROM identity_key_saved WHERE endpoint_id = ?1")
                .bind(endpoint_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(at, how)| KeySaved {
            at,
            by: SavedBy::parse(&how),
        }))
    }

    /// Hide the banner from `user_id` for [`LATER_SECS`].
    pub async fn nudge_later(&self, user_id: super::users::LocalUserId) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO backup_nudge_later (user_id, until) VALUES (?1, ?2) \
             ON CONFLICT (user_id) DO UPDATE SET until = excluded.until",
        )
        .bind(user_id)
        .bind(self.now() + LATER_SECS)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Whether `user_id` put the banner off until a time still to come.
    pub async fn nudge_put_off(
        &self,
        user_id: super::users::LocalUserId,
    ) -> Result<bool, StoreError> {
        let until: Option<i64> =
            sqlx::query_scalar("SELECT until FROM backup_nudge_later WHERE user_id = ?1")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(until.is_some_and(|until| until > self.now()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::test_store;
    use super::*;

    #[tokio::test]
    async fn a_key_is_unsaved_until_marked_and_another_key_is_not() {
        let store = test_store("key-saved").await;
        assert_eq!(
            store
                .key_saved(&crate::store::test_helpers::key("one"))
                .await
                .unwrap(),
            None
        );
        store
            .mark_key_saved(&crate::store::test_helpers::key("one"), SavedBy::Phrase)
            .await
            .unwrap();
        let saved = store
            .key_saved(&crate::store::test_helpers::key("one"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.by, SavedBy::Phrase);
        store
            .mark_key_saved(&crate::store::test_helpers::key("one"), SavedBy::Backup)
            .await
            .unwrap();
        assert_eq!(
            store
                .key_saved(&crate::store::test_helpers::key("one"))
                .await
                .unwrap()
                .unwrap()
                .by,
            SavedBy::Backup
        );
        assert_eq!(
            store
                .key_saved(&crate::store::test_helpers::key("two"))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn later_puts_the_banner_off_for_seven_days() {
        let store = test_store("nudge-later").await;
        let id = store
            .add_user("root", None, "phc", spoolframe_types::Role::Admin)
            .await
            .unwrap();
        assert!(!store.nudge_put_off(id).await.unwrap());
        store.nudge_later(id).await.unwrap();
        assert!(store.nudge_put_off(id).await.unwrap());
        store
            .clock()
            .advance(std::time::Duration::from_secs(LATER_SECS as u64 + 1));
        assert!(!store.nudge_put_off(id).await.unwrap());
    }
}
