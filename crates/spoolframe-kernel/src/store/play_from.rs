//! The server each user plays a title from (P8-05), by the title's kind
//! and external ids: what `SetPlayFrom` keeps, and a search's hits and an
//! item's copies read.

use spoolframe_types::{ExternalId, MediaKind, ServerId};

use super::{Store, StoreError};

/// What the user chose for a title: this server (`None`), or a paired
/// server by its server id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayFrom {
    pub server: Option<ServerId>,
    /// Unix seconds.
    pub chosen_at: i64,
}

/// One of a user's choices, as kept: under one id of a title of `kind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub kind: String,
    pub external_id: ExternalId,
    pub choice: PlayFrom,
}

impl Store {
    /// `principal` plays the title of `kind` with `title_ids` from `server`
    /// (a paired server's id, or `None` for this one), in place of any
    /// earlier choice under those ids.
    pub async fn set_play_from(
        &self,
        principal: &crate::principal::Principal,
        kind: MediaKind,
        title_ids: &[ExternalId],
        server: Option<&ServerId>,
    ) -> Result<(), StoreError> {
        // One statement: it takes the writer when it starts.
        sqlx::query(
            "INSERT INTO federation_play_from (principal, kind, external_id, server, chosen_at) \
             SELECT ?1, ?2, value, ?3, ?4 FROM json_each(?5) WHERE true \
             ON CONFLICT (principal, kind, external_id) DO UPDATE SET \
                 server = excluded.server, chosen_at = excluded.chosen_at",
        )
        .bind(principal)
        .bind(kind.as_str())
        // This server's own is kept as the empty text.
        .bind(server.map_or("", ServerId::as_str))
        .bind(self.now())
        .bind(serde_json::to_string(title_ids).expect("strings serialize"))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Every choice `principal` made: read once for a search or an item,
    /// and each title takes the newest of its own ([`chosen`]). A user
    /// chooses by hand, title by title, so they are few.
    pub async fn play_from_choices(
        &self,
        principal: &crate::principal::Principal,
    ) -> Result<Vec<Chosen>, StoreError> {
        let rows: Vec<(String, ExternalId, String, i64)> = sqlx::query_as(
            "SELECT kind, external_id, server, chosen_at FROM federation_play_from \
             WHERE principal = ?1",
        )
        .bind(principal)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(kind, external_id, server, chosen_at)| {
                // The empty text is this server's own; text that is no
                // server id names no pair, and plays from here too.
                let server = ServerId::parse(&server).ok();
                Chosen {
                    kind,
                    external_id,
                    choice: PlayFrom { server, chosen_at },
                }
            })
            .collect())
    }
}

/// The newest of `choices` kept for a title of `kind` under one of
/// `title`'s ids.
pub fn chosen<'a>(
    choices: &'a [Chosen],
    kind: MediaKind,
    title: &[ExternalId],
) -> Option<&'a PlayFrom> {
    choices
        .iter()
        .filter(|c| c.kind == kind.as_str() && title.contains(&c.external_id))
        .map(|c| &c.choice)
        .max_by_key(|choice| choice.chosen_at)
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::test_store;
    use super::*;

    fn ids(ids: &[&str]) -> Vec<ExternalId> {
        ids.iter().map(|s| ExternalId::from(*s)).collect()
    }

    /// A choice is the user's own, found by any of the title's ids, and a
    /// later one under any of them replaces it.
    #[tokio::test]
    async fn a_title_plays_from_the_server_last_chosen_for_it() {
        let store = test_store("play-from").await;
        let title = ids(&["tmdb://348", "imdb://tt0078748"]);
        store
            .set_play_from(
                crate::store::test_helpers::parsed("local:00000000-0000-0000-0000-000000000b0b"),
                MediaKind::Movie,
                &title,
                Some(&"aaaaaaaaaaaaaaaa".parse().unwrap()),
            )
            .await
            .unwrap();
        let choices = store
            .play_from_choices(crate::store::test_helpers::parsed(
                "local:00000000-0000-0000-0000-000000000b0b",
            ))
            .await
            .unwrap();
        assert_eq!(
            chosen(&choices, MediaKind::Movie, &ids(&["imdb://tt0078748"]))
                .and_then(|c| c.server.as_ref().map(ServerId::as_str)),
            Some("aaaaaaaaaaaaaaaa")
        );
        assert!(
            store
                .play_from_choices(crate::store::test_helpers::parsed(
                    "local:00000000-0000-0000-0000-0000000a11ce"
                ))
                .await
                .unwrap()
                .is_empty()
        );
        store
            .set_play_from(
                crate::store::test_helpers::parsed("local:00000000-0000-0000-0000-000000000b0b"),
                MediaKind::Movie,
                &title,
                None,
            )
            .await
            .unwrap();
        let choices = store
            .play_from_choices(crate::store::test_helpers::parsed(
                "local:00000000-0000-0000-0000-000000000b0b",
            ))
            .await
            .unwrap();
        assert_eq!(
            chosen(&choices, MediaKind::Movie, &title).map(|c| c.server.clone()),
            Some(None)
        );
    }

    /// TMDB numbers films and shows apart: a film's choice is not the
    /// show's with the same number, and the show's does not replace it.
    #[tokio::test]
    async fn a_film_and_a_show_with_one_number_choose_apart() {
        let store = test_store("play-from-kind").await;
        let title = ids(&["tmdb://348"]);
        store
            .set_play_from(
                crate::store::test_helpers::parsed("local:00000000-0000-0000-0000-000000000b0b"),
                MediaKind::Movie,
                &title,
                Some(&"aaaaaaaaaaaaaaaa".parse().unwrap()),
            )
            .await
            .unwrap();
        store
            .set_play_from(
                crate::store::test_helpers::parsed("local:00000000-0000-0000-0000-000000000b0b"),
                MediaKind::Show,
                &title,
                Some(&"bbbbbbbbbbbbbbbb".parse().unwrap()),
            )
            .await
            .unwrap();
        let choices = store
            .play_from_choices(crate::store::test_helpers::parsed(
                "local:00000000-0000-0000-0000-000000000b0b",
            ))
            .await
            .unwrap();
        let server = |kind| chosen(&choices, kind, &title).and_then(|c| c.server.clone());
        assert_eq!(
            server(MediaKind::Movie).as_ref().map(ServerId::as_str),
            Some("aaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            server(MediaKind::Show).as_ref().map(ServerId::as_str),
            Some("bbbbbbbbbbbbbbbb")
        );
        assert_eq!(server(MediaKind::Episode), None);
    }
}
