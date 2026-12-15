//! Each show's type, set by an admin, and the order each person reads
//! it in (follow-up to P9-12), by the show's item id.

use spoolframe_types::{EpisodeOrder, MediaId, ShowType};

use super::{Store, StoreError};
use crate::principal::Principal;

impl Store {
    /// `show`'s type: Regular until an admin sets another.
    pub async fn show_type(&self, show: &MediaId) -> Result<ShowType, StoreError> {
        let name: Option<String> =
            sqlx::query_scalar("SELECT show_type FROM show_types WHERE show_id = ?1")
                .bind(show.to_string())
                .fetch_optional(&self.pool)
                .await?;
        Ok(name
            .as_deref()
            .and_then(ShowType::from_name)
            .unwrap_or_default())
    }

    /// List `show` as `show_type`, as admin `by` set it.
    pub async fn set_show_type(
        &self,
        show: &MediaId,
        show_type: ShowType,
        by: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO show_types (show_id, show_type, changed_by, changed_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (show_id) DO UPDATE SET show_type = ?2, changed_by = ?3, changed_at = ?4",
        )
        .bind(show.to_string())
        .bind(show_type.as_str())
        .bind(by)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The order `principal` reads `show` in: Seasons until they choose.
    pub async fn episode_order(
        &self,
        principal: Principal,
        show: &MediaId,
    ) -> Result<EpisodeOrder, StoreError> {
        let name: Option<String> = sqlx::query_scalar(
            "SELECT episode_order FROM episode_orders WHERE principal = ?1 AND show_id = ?2",
        )
        .bind(principal.to_string())
        .bind(show.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(name
            .as_deref()
            .and_then(EpisodeOrder::from_name)
            .unwrap_or_default())
    }

    /// `principal` reads `show` in `order`.
    pub async fn set_episode_order(
        &self,
        principal: Principal,
        show: &MediaId,
        order: EpisodeOrder,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO episode_orders (principal, show_id, episode_order, changed_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (principal, show_id) DO UPDATE SET episode_order = ?3, changed_at = ?4",
        )
        .bind(principal.to_string())
        .bind(show.to_string())
        .bind(order.as_str())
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
    async fn a_show_is_regular_until_set_and_its_order_is_each_person_s() {
        let store = test_store("show-types").await;
        let show: MediaId = "plex:show:7".parse().unwrap();
        assert_eq!(store.show_type(&show).await.unwrap(), ShowType::Regular);
        store
            .set_show_type(&show, ShowType::Anime, "root")
            .await
            .unwrap();
        assert_eq!(store.show_type(&show).await.unwrap(), ShowType::Anime);
        let id = |name: &'static str| {
            let store = &store;
            async move {
                Principal::LocalUser(
                    store
                        .add_user(name, None, "phc", spoolframe_types::Role::Consumer)
                        .await
                        .unwrap(),
                )
            }
        };
        let (alice, bob) = (id("alice").await, id("bob").await);
        store
            .set_episode_order(alice, &show, EpisodeOrder::Absolute)
            .await
            .unwrap();
        assert_eq!(
            store.episode_order(alice, &show).await.unwrap(),
            EpisodeOrder::Absolute
        );
        assert_eq!(
            store.episode_order(bob, &show).await.unwrap(),
            EpisodeOrder::Seasons
        );
    }
}
