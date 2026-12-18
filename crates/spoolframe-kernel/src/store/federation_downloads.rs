//! Downloads of a paired server's items (P8-07), on the server the user is
//! at home on (SB): its record of each, by its own id, beside the paired
//! server's (SA's) id of it. SA makes and keeps the file; this keeps what
//! SA last said of it, so the device asks SB alone.

use spoolframe_types::{LibraryId, MediaId, ServerId};

use super::{Store, StoreError};
use crate::principal::Principal;

/// A download of a paired server's item, as SB keeps it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RemoteDownloadRow {
    /// SB's id: what the device names.
    pub id: spoolframe_protocol_types::DownloadId,
    pub principal: crate::principal::Principal,
    /// The paired server's ServerId.
    pub origin: ServerId,
    /// The library the item is in, by SA's own id.
    pub library: spoolframe_types::LibraryId,
    /// The item's `fed:` id.
    pub item: MediaId,
    /// SA's id of the download.
    pub remote_id: spoolframe_protocol_types::DownloadId,
    /// The wire's `DownloadState`, as JSON.
    pub state: String,
    /// The wire's `DownloadFile`, as JSON.
    pub file: Option<String>,
    pub expected_size: Option<i64>,
    pub unavailable_at: Option<i64>,
    /// Bumped by every write of the row: what an answer is kept against.
    pub revision: i64,
}

/// A download to keep, as SA answered its preparation.
#[derive(Debug, Clone, Copy)]
pub struct NewRemoteDownload<'a> {
    pub principal: &'a Principal,
    /// The paired server's ServerId.
    pub origin: &'a ServerId,
    /// The library the item is in, by SA's own id.
    pub library: &'a LibraryId,
    /// The item's `fed:` id.
    pub item: &'a MediaId,
    pub remote_id: &'a spoolframe_protocol_types::DownloadId,
    pub state: &'a str,
    pub file: Option<&'a str>,
    pub expected_size: Option<u64>,
}

macro_rules! columns {
    () => {
        "id, principal, origin, library, item, remote_id, state, file, expected_size, \
         unavailable_at, revision"
    };
}

fn size(n: Option<u64>) -> Option<i64> {
    n.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
}

/// The most downloads one user keeps here of one paired server's items
/// (G8-02): each SA id is a row, and a paired server could answer each
/// preparation with a new one. Past it, the user's of that server's
/// updated longest ago go.
pub const MAX_REMOTE_DOWNLOADS: u32 = 1_000;

impl Store {
    /// Keep `new`: the user's same download of SA's (by SA's id, which
    /// names it on that origin alone) keeps its id here, and is available
    /// again. Past [`MAX_REMOTE_DOWNLOADS`] of the user's from that origin,
    /// those updated longest ago go, in the same write.
    pub async fn put_remote_download(
        &self,
        new: NewRemoteDownload<'_>,
    ) -> Result<RemoteDownloadRow, StoreError> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut tx = self.begin_write().await?;
        let kept: RemoteDownloadRow = sqlx::query_as(concat!(
            "INSERT INTO federation_downloads \
                 (id, principal, origin, library, item, remote_id, state, file, expected_size, \
                  created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10) \
             ON CONFLICT (principal, origin, remote_id) DO UPDATE SET \
                 library = excluded.library, item = excluded.item, \
                 state = excluded.state, file = COALESCE(excluded.file, file), \
                 expected_size = COALESCE(excluded.expected_size, expected_size), \
                 unavailable_at = NULL, updated_at = excluded.updated_at, \
                 revision = revision + 1 \
             RETURNING ",
            columns!()
        ))
        .bind(&id)
        .bind(new.principal)
        .bind(new.origin)
        .bind(new.library)
        .bind(new.item)
        .bind(new.remote_id)
        .bind(new.state)
        .bind(new.file)
        .bind(size(new.expected_size))
        .bind(self.now())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM federation_downloads WHERE id IN ( \
                 SELECT id FROM federation_downloads \
                 WHERE principal = ?1 AND origin = ?2 AND id != ?3 \
                 ORDER BY updated_at DESC, id LIMIT -1 OFFSET ?4)",
        )
        .bind(new.principal)
        .bind(new.origin)
        .bind(&kept.id)
        .bind(MAX_REMOTE_DOWNLOADS - 1)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(kept)
    }

    /// `principal`'s downloads of paired servers' items among `ids`.
    pub async fn remote_downloads(
        &self,
        principal: &crate::principal::Principal,
        ids: &[spoolframe_protocol_types::DownloadId],
    ) -> Result<Vec<RemoteDownloadRow>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(ids).expect("ids are JSON");
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_downloads \
             WHERE principal = ?1 AND id IN (SELECT value FROM json_each(?2))"
        ))
        .bind(principal)
        .bind(ids)
        .fetch_all(&self.pool)
        .await?)
    }

    /// `principal`'s download `id` of a paired server's item.
    pub async fn remote_download(
        &self,
        principal: &crate::principal::Principal,
        id: &spoolframe_protocol_types::DownloadId,
    ) -> Result<Option<RemoteDownloadRow>, StoreError> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_downloads WHERE principal = ?1 AND id = ?2"
        ))
        .bind(principal)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The downloads of `origin` whose SA id is `remote_id`, whoever's: what
    /// SA's `DownloadChanged` is told to.
    pub async fn remote_downloads_by_remote_id(
        &self,
        origin: &ServerId,
        remote_id: &spoolframe_protocol_types::DownloadId,
    ) -> Result<Vec<RemoteDownloadRow>, StoreError> {
        Ok(sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM federation_downloads WHERE origin = ?1 AND remote_id = ?2"
        ))
        .bind(origin)
        .bind(remote_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Download `id`'s state and file as SA told them now, unless it is no
    /// longer available, or was written since `revision`, the one the
    /// answer was asked under (G8-02): an answer that raced a newer
    /// preparation or answer is older than it, and moves nothing back.
    /// Whether it was kept.
    pub async fn set_remote_download_state(
        &self,
        id: &spoolframe_protocol_types::DownloadId,
        revision: i64,
        state: &str,
        file: Option<&str>,
        expected_size: Option<u64>,
    ) -> Result<bool, StoreError> {
        let kept = sqlx::query(
            "UPDATE federation_downloads SET state = ?2, file = COALESCE(?3, file), \
                 expected_size = COALESCE(?4, expected_size), updated_at = ?5, \
                 revision = revision + 1 \
             WHERE id = ?1 AND revision = ?6 AND unavailable_at IS NULL",
        )
        .bind(id)
        .bind(state)
        .bind(file)
        .bind(size(expected_size))
        .bind(self.now())
        .bind(revision)
        .execute(&self.pool)
        .await?;
        Ok(kept.rows_affected() == 1)
    }

    /// Delete `principal`'s download `id`: whether there was one.
    pub async fn delete_remote_download(
        &self,
        principal: &crate::principal::Principal,
        id: &spoolframe_protocol_types::DownloadId,
    ) -> Result<Option<RemoteDownloadRow>, StoreError> {
        Ok(sqlx::query_as(concat!(
            "DELETE FROM federation_downloads WHERE principal = ?1 AND id = ?2 RETURNING ",
            columns!()
        ))
        .bind(principal)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// `origin`'s downloads, of `library` alone if given, are no longer
    /// available: it stopped sharing it, or the pair ended. How many.
    pub async fn remote_downloads_unavailable(
        &self,
        origin: &ServerId,
        library: Option<&spoolframe_types::LibraryId>,
    ) -> Result<u64, StoreError> {
        self.remote_downloads_unavailable_bound(origin, library)
            .await
    }

    /// [`Store::remote_downloads_unavailable`], the library bound as
    /// `library`: a `LibraryId`, or the text of a cached library whose id
    /// this build cannot read.
    pub(super) async fn remote_downloads_unavailable_bound<'q, L>(
        &self,
        origin: &ServerId,
        library: Option<L>,
    ) -> Result<u64, StoreError>
    where
        L: sqlx::Encode<'q, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + 'q,
    {
        Ok(sqlx::query(
            "UPDATE federation_downloads SET unavailable_at = ?3 \
             WHERE origin = ?1 AND (?2 IS NULL OR library = ?2) AND unavailable_at IS NULL",
        )
        .bind(origin)
        .bind(library)
        .bind(self.now())
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Forget the downloads that ended `kept` ago or more: no longer
    /// available, or failed, since. A made one stays until the device
    /// cancels it, as its file does there. How many.
    pub async fn prune_remote_downloads(
        &self,
        kept: std::time::Duration,
    ) -> Result<u64, StoreError> {
        let before = self.now() - i64::try_from(kept.as_secs()).unwrap_or(i64::MAX);
        Ok(sqlx::query(
            "DELETE FROM federation_downloads \
             WHERE unavailable_at < ?1 \
                OR (json_extract(state, '$.type') = 'failed' AND updated_at < ?1)",
        )
        .bind(before)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{parsed, test_store};
    use super::*;

    fn new<'a>(remote_id: &'a str, library: &str) -> NewRemoteDownload<'a> {
        NewRemoteDownload {
            principal: parsed("local:00000000-0000-0000-0000-000000000007"),
            origin: parsed("mzxw6ytbojtg633c"),
            library: parsed(library),
            item: parsed("fed:movie:mzxw6ytbojtg633c:plex:1"),
            remote_id: parsed(remote_id),
            state: r#"{"type":"waiting"}"#,
            file: None,
            expected_size: Some(10),
        }
    }

    /// G8-02: past [`MAX_REMOTE_DOWNLOADS`] of a user's from one paired
    /// server, the one updated longest ago goes as another is kept; the
    /// user's from another server stay.
    #[tokio::test]
    async fn past_the_most_of_one_origin_the_oldest_download_goes() {
        let store = test_store("fed-downloads-most").await;
        let other = store
            .put_remote_download(NewRemoteDownload {
                origin: &"cccccccccccccccc".parse().unwrap(),
                item: parsed("fed:movie:cccccccccccccccc:plex:9"),
                ..new("c1", "plex:9")
            })
            .await
            .unwrap();
        let ids: Vec<String> = (0..MAX_REMOTE_DOWNLOADS).map(|n| format!("r{n}")).collect();
        let mut kept = Vec::new();
        for id in &ids {
            store.clock().advance(std::time::Duration::from_secs(1));
            kept.push(store.put_remote_download(new(id, "plex:1")).await.unwrap());
        }
        let principal = &kept[0].principal;
        assert!(
            store
                .remote_download(principal, &kept[0].id)
                .await
                .unwrap()
                .is_some(),
            "at the most, none goes"
        );
        store.clock().advance(std::time::Duration::from_secs(1));
        let last = store
            .put_remote_download(new("one-more", "plex:1"))
            .await
            .unwrap();
        for (id, there) in [
            (&kept[0].id, false),
            (&kept[1].id, true),
            (&last.id, true),
            (&other.id, true),
        ] {
            assert_eq!(
                store
                    .remote_download(principal, id)
                    .await
                    .unwrap()
                    .is_some(),
                there,
                "{id}"
            );
        }
    }

    /// G8-02, as the fourth Codex pass asked: with every download kept at
    /// one time, the one kept last stays and exactly the most are kept;
    /// one asked for again at the most is the same row, and nothing goes.
    #[tokio::test]
    async fn at_one_time_the_most_still_holds_and_a_repeat_takes_no_room() {
        let store = test_store("fed-downloads-most-tied").await;
        let ids: Vec<String> = (0..MAX_REMOTE_DOWNLOADS).map(|n| format!("r{n}")).collect();
        let mut kept = Vec::new();
        for id in &ids {
            kept.push(store.put_remote_download(new(id, "plex:1")).await.unwrap());
        }
        let principal = kept[0].principal;
        let count = || async {
            let ids: Vec<spoolframe_protocol_types::DownloadId> =
                kept.iter().map(|r| r.id.clone()).collect();
            store
                .remote_downloads(&principal, &ids)
                .await
                .unwrap()
                .len()
        };
        let again = store
            .put_remote_download(new("r0", "plex:1"))
            .await
            .unwrap();
        assert_eq!(again.id, kept[0].id);
        assert_eq!(count().await, MAX_REMOTE_DOWNLOADS as usize);
        let last = store
            .put_remote_download(new("one-more", "plex:1"))
            .await
            .unwrap();
        assert!(
            store
                .remote_download(&principal, &last.id)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(count().await, MAX_REMOTE_DOWNLOADS as usize - 1);
    }

    /// An answer asked under an older revision of the row is not kept: a
    /// status answer that raced a newer preparation moves nothing back.
    #[tokio::test]
    async fn a_stale_answer_leaves_a_newer_state_alone() {
        let store = test_store("fed-downloads-stale").await;
        let asked = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        // Prepared again while the status was being asked.
        let again = store
            .put_remote_download(NewRemoteDownload {
                state: r#"{"type":"ready","size":1,"sha256":"00"}"#,
                ..new("r1", "plex:1")
            })
            .await
            .unwrap();
        assert_eq!(again.id, asked.id);
        let kept = store
            .set_remote_download_state(
                &asked.id,
                asked.revision,
                r#"{"type":"waiting"}"#,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(!kept);
        let row = store
            .remote_download(&asked.principal, &asked.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, again.state);
        let kept = store
            .set_remote_download_state(&row.id, row.revision, r#"{"type":"waiting"}"#, None, None)
            .await
            .unwrap();
        assert!(kept, "an answer to the current row is kept");
    }

    /// Downloads that ended a while ago are forgotten: no longer available,
    /// or failed. A made one, or one being made, stays.
    #[tokio::test]
    async fn ended_remote_downloads_are_forgotten_after_a_while() {
        let store = test_store("fed-downloads-prune").await;
        let made = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        store
            .set_remote_download_state(
                &made.id,
                made.revision,
                r#"{"type":"ready","size":1,"sha256":"00"}"#,
                None,
                None,
            )
            .await
            .unwrap();
        let making = store
            .put_remote_download(new("r2", "plex:1"))
            .await
            .unwrap();
        let failed = store
            .put_remote_download(new("r3", "plex:1"))
            .await
            .unwrap();
        store
            .set_remote_download_state(
                &failed.id,
                failed.revision,
                r#"{"type":"failed","reason":"no room","cause":"other"}"#,
                None,
                None,
            )
            .await
            .unwrap();
        let gone = store
            .put_remote_download(new("r4", "plex:2"))
            .await
            .unwrap();
        store
            .remote_downloads_unavailable(
                &gone.origin,
                Some(crate::store::test_helpers::parsed("plex:2")),
            )
            .await
            .unwrap();
        let kept = std::time::Duration::from_secs(30 * 86_400);
        assert_eq!(
            store.prune_remote_downloads(kept).await.unwrap(),
            0,
            "not yet"
        );
        store
            .clock()
            .advance(kept + std::time::Duration::from_secs(1));
        assert_eq!(store.prune_remote_downloads(kept).await.unwrap(), 2);
        let principal = &made.principal;
        assert!(
            store
                .remote_download(principal, &made.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .remote_download(principal, &making.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .remote_download(principal, &failed.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .remote_download(principal, &gone.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The same download of SA's keeps its id here; another is another.
    /// A library no longer shared makes its downloads unavailable alone,
    /// and preparing one again makes it available.
    #[tokio::test]
    async fn a_remote_download_keeps_its_id_and_goes_unavailable_with_its_library() {
        let store = test_store("fed-downloads").await;
        let one = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        let again = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        assert_eq!(one.id, again.id);
        assert_eq!(again.expected_size, Some(10));
        let two = store
            .put_remote_download(new("r2", "plex:2"))
            .await
            .unwrap();
        assert_ne!(one.id, two.id);
        assert_eq!(
            store
                .remote_downloads_unavailable(
                    &"mzxw6ytbojtg633c".parse().unwrap(),
                    Some(crate::store::test_helpers::parsed("plex:1"))
                )
                .await
                .unwrap(),
            1
        );
        let rows = store
            .remote_downloads(&one.principal, &[one.id.clone(), two.id.clone()])
            .await
            .unwrap();
        let of = |id: &str| rows.iter().find(|r| r.id == id).unwrap().unavailable_at;
        assert!(of(one.id.as_str()).is_some());
        assert!(of(two.id.as_str()).is_none());
        let back = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        assert_eq!(
            (back.id.as_str(), back.unavailable_at),
            (one.id.as_str(), None)
        );
        assert!(
            store
                .delete_remote_download(&one.principal, &one.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .remote_download(&one.principal, &one.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// F8-13: SA's id names a download only on SA. The same id from two
    /// paired servers is two downloads here, each with its own id, item
    /// and library, told to and made unavailable with its own origin
    /// alone; one origin's never takes the other's row over.
    #[tokio::test]
    async fn the_same_remote_id_from_two_origins_is_two_downloads() {
        let store = test_store("fed-downloads-origins").await;
        let alice_s = store
            .put_remote_download(new("r1", "plex:1"))
            .await
            .unwrap();
        let carol_s = store
            .put_remote_download(NewRemoteDownload {
                origin: &"cccccccccccccccc".parse().unwrap(),
                item: parsed("fed:movie:cccccccccccccccc:plex:9"),
                ..new("r1", "plex:9")
            })
            .await
            .unwrap();
        assert_ne!(alice_s.id, carol_s.id);
        let ids = [alice_s.id.clone(), carol_s.id.clone()];
        let rows = store
            .remote_downloads(&alice_s.principal, &ids)
            .await
            .unwrap();
        let row = |id: &str| rows.iter().find(|r| r.id == id).unwrap().clone();
        assert_eq!(row(alice_s.id.as_str()), alice_s);
        assert_eq!(
            (
                row(carol_s.id.as_str()).origin.as_str(),
                &*row(carol_s.id.as_str()).item.to_string()
            ),
            ("cccccccccccccccc", "fed:movie:cccccccccccccccc:plex:9")
        );
        let told = store
            .remote_downloads_by_remote_id(&"mzxw6ytbojtg633c".parse().unwrap(), &"r1".into())
            .await
            .unwrap();
        assert_eq!(told, std::slice::from_ref(&alice_s));
        assert_eq!(
            store
                .remote_downloads_unavailable(&"cccccccccccccccc".parse().unwrap(), None)
                .await
                .unwrap(),
            1
        );
        let alice_s_now = store
            .remote_download(&alice_s.principal, &alice_s.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(alice_s_now.unavailable_at, None);
    }

    /// Migration 0057 keeps the downloads 0056 made, as they were, and a
    /// second paired server's same id is a download of its own after it.
    #[tokio::test]
    async fn the_migration_keeps_every_download_and_widens_its_key() {
        let dir = super::super::test_helpers::state_dir("fed-downloads-by-origin").await;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.as_ref().join(super::super::DB_FILE))
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::pool::PoolOptions::<sqlx::Sqlite>::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let mut before = crate::store::migrator();
        before.migrations = before
            .iter()
            .filter(|m| m.version < 57)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        before.run(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO federation_downloads (id, principal, origin, library, item, \
               remote_id, state, file, expected_size, created_at, updated_at, \
               unavailable_at) VALUES \
               ('d1', 'local:00000000-0000-0000-0000-000000000007', 'mzxw6ytbojtg633c', \
                'plex:1', 'fed:movie:mzxw6ytbojtg633c:plex:1', 'r1', '{\"type\":\"waiting\"}', \
                NULL, 10, 5, 6, 7);",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let store = Store::open(dir.as_ref()).await.unwrap();
        let principal = "local:00000000-0000-0000-0000-000000000007";
        let kept = store
            .remote_download(
                crate::store::test_helpers::parsed(principal),
                &spoolframe_protocol::DownloadId::from("d1"),
            )
            .await
            .unwrap();
        assert_eq!(
            kept,
            Some(RemoteDownloadRow {
                id: "d1".into(),
                principal: *crate::store::test_helpers::parsed::<Principal>(principal),
                origin: "mzxw6ytbojtg633c".parse().unwrap(),
                library: crate::store::test_helpers::parsed::<spoolframe_types::LibraryId>(
                    "plex:1"
                )
                .clone(),
                item: "fed:movie:mzxw6ytbojtg633c:plex:1".parse().unwrap(),
                remote_id: "r1".into(),
                state: r#"{"type":"waiting"}"#.into(),
                file: None,
                expected_size: Some(10),
                unavailable_at: Some(7),
                revision: 0,
            })
        );
        let other = store
            .put_remote_download(NewRemoteDownload {
                origin: &"nbswy3dpo5xxe3de".parse().unwrap(),
                ..new("r1", "plex:1")
            })
            .await
            .unwrap();
        assert_ne!(other.id, "d1");
        assert!(
            store
                .remote_download(
                    crate::store::test_helpers::parsed(principal),
                    &spoolframe_protocol::DownloadId::from("d1")
                )
                .await
                .unwrap()
                .is_some()
        );
    }
}
