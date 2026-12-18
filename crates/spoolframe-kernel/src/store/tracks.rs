//! Track preferences and overrides (P1-20), and the Home "Recently
//! played" row's preferences. The choosing is in `crate::tracks` and
//! `crate::playlists`; this is storage.

use spoolframe_types::{BitmapPreference, MediaId, RecentlyPlayedPreferences, TrackPreferences};

use super::{Store, StoreError};
use crate::principal::Principal;
use spoolframe_policy::tracks::TrackOverride;

/// A stored document that does not parse. Only this build writes them, so
/// it is a bug or a hand edit; reading falls back to the defaults.
fn parse<T: serde::de::DeserializeOwned>(what: &str, json: &str) -> Option<T> {
    serde_json::from_str(json)
        .inspect_err(|e| tracing::warn!(what, error = %e, "ignoring an unreadable stored document"))
        .ok()
}

/// The tables that keep a principal's preferences as one JSON document,
/// each read over its type's defaults ([`parse_over_defaults`]).
#[derive(Debug, Clone, Copy)]
enum PreferenceTable {
    Tracks,
    RecentlyPlayed,
}

impl PreferenceTable {
    fn name(self) -> &'static str {
        match self {
            Self::Tracks => "track_preferences",
            Self::RecentlyPlayed => "recently_played_preferences",
        }
    }
}

/// A stored preferences document of `what`, which may be from a build
/// before some of its fields existed (PX-13's `subtitles.bitmap`, for
/// one), laid over `T::default()`.
///
/// The wire types have no serde defaults (PX-15), so the row is laid over
/// the defaults first: each key the row has wins, each it lacks takes
/// `T::default()`'s. This keeps the defaults in one place, the `Default`
/// impls, rather than in a migration's JSON literal or in a second set of
/// structs that must follow every new field. Rows are written whole, so a
/// read rewrites nothing.
fn parse_over_defaults<T>(what: &str, json: &str) -> Option<T>
where
    T: Default + serde::Serialize + serde::de::DeserializeOwned,
{
    let stored: serde_json::Value = parse(what, json)?;
    let mut full = serde_json::to_value(T::default()).expect("preferences always serialize");
    overlay(&mut full, stored);
    serde_json::from_value(full)
        .inspect_err(|e| tracing::warn!(what, error = %e, "ignoring an unreadable stored document"))
        .ok()
}

/// `top` over `base`: objects merge key by key, anything else replaces.
fn overlay(base: &mut serde_json::Value, top: serde_json::Value) {
    match (base, top) {
        (serde_json::Value::Object(base), serde_json::Value::Object(top)) => {
            for (key, value) in top {
                match base.get_mut(&key) {
                    Some(slot) => overlay(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, top) => *base = top,
    }
}

impl Store {
    /// `principal`'s document in `table` (one of [`PreferenceTable`]),
    /// laid over the defaults; the defaults if they set none.
    async fn preference_doc<T>(
        &self,
        table: PreferenceTable,
        principal: Principal,
    ) -> Result<T, StoreError>
    where
        T: Default + serde::Serialize + serde::de::DeserializeOwned,
    {
        let json: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT preferences FROM {} WHERE principal = ?1",
            table.name()
        )))
        .bind(principal.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(json
            .and_then(|j| parse_over_defaults(table.name(), &j))
            .unwrap_or_default())
    }

    /// Keep `doc` whole as `principal`'s in `table`.
    async fn set_preference_doc<T: serde::Serialize>(
        &self,
        table: PreferenceTable,
        principal: Principal,
        doc: &T,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(doc).expect("preferences always serialize");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} (principal, preferences, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT (principal) DO UPDATE SET \
               preferences = excluded.preferences, updated_at = excluded.updated_at",
            table.name()
        )))
        .bind(principal.to_string())
        .bind(json)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The principal's preferences; the defaults if they set none. A
    /// picture subtitle choice kept as the deprecated `text` (every save
    /// before 0.20 wrote it) is no choice.
    pub async fn track_preferences(
        &self,
        principal: Principal,
    ) -> Result<TrackPreferences, StoreError> {
        let mut preferences: TrackPreferences = self
            .preference_doc(PreferenceTable::Tracks, principal)
            .await?;
        preferences.subtitles.bitmap = BitmapPreference::kept(preferences.subtitles.bitmap);
        Ok(preferences)
    }

    /// Keep `preferences`, from any app or the web. compat(0.19): an app
    /// before 0.20 writes its picture subtitle choice as `text`, whatever
    /// it shows; the choice kept stays, but pictures becomes no choice
    /// ([`BitmapPreference::merged`]).
    pub async fn set_track_preferences(
        &self,
        principal: Principal,
        preferences: &TrackPreferences,
    ) -> Result<(), StoreError> {
        let mut preferences = preferences.clone();
        if preferences.subtitles.bitmap == Some(BitmapPreference::LegacyText) {
            let kept = self.track_preferences(principal).await?.subtitles.bitmap;
            preferences.subtitles.bitmap =
                BitmapPreference::merged(preferences.subtitles.bitmap, kept);
        }
        self.set_preference_doc(PreferenceTable::Tracks, principal, &preferences)
            .await
    }

    /// How each kind shows in `principal`'s Home "Recently played" row;
    /// the defaults if they set none.
    pub async fn recently_played_preferences(
        &self,
        principal: Principal,
    ) -> Result<RecentlyPlayedPreferences, StoreError> {
        self.preference_doc(PreferenceTable::RecentlyPlayed, principal)
            .await
    }

    pub async fn set_recently_played_preferences(
        &self,
        principal: Principal,
        preferences: &RecentlyPlayedPreferences,
    ) -> Result<(), StoreError> {
        self.set_preference_doc(PreferenceTable::RecentlyPlayed, principal, preferences)
            .await
    }

    /// What the principal picked for `scope` (a show or a movie), if
    /// anything.
    pub async fn track_override(
        &self,
        principal: Principal,
        scope: &MediaId,
    ) -> Result<Option<TrackOverride>, StoreError> {
        let json: Option<String> = sqlx::query_scalar(
            "SELECT override FROM track_overrides WHERE principal = ?1 AND scope = ?2",
        )
        .bind(principal.to_string())
        .bind(scope)
        .fetch_optional(&self.pool)
        .await?;
        Ok(json.and_then(|j| parse("a track override", &j)))
    }

    pub async fn set_track_override(
        &self,
        principal: Principal,
        scope: &MediaId,
        override_: &TrackOverride,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(override_).expect("overrides always serialize");
        sqlx::query(
            "INSERT INTO track_overrides (principal, scope, override, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (principal, scope) DO UPDATE SET \
               override = excluded.override, updated_at = excluded.updated_at",
        )
        .bind(principal.to_string())
        .bind(scope)
        .bind(json)
        .bind(self.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Change the principal's override for `scope` with `change`, given
    /// what is kept (the default if nothing is): read and written in one
    /// IMMEDIATE transaction, so two changes at once (a subtitle and an
    /// audio pick on two playbacks of one show) each see the other's,
    /// rather than the last write dropping the first. Nothing is written
    /// when `change` leaves it as it was; whether it was written.
    pub async fn change_track_override(
        &self,
        principal: Principal,
        scope: &MediaId,
        change: impl FnOnce(&TrackOverride) -> TrackOverride,
    ) -> Result<bool, StoreError> {
        let mut tx = self.begin_write().await?;
        let json: Option<String> = sqlx::query_scalar(
            "SELECT override FROM track_overrides WHERE principal = ?1 AND scope = ?2",
        )
        .bind(principal.to_string())
        .bind(scope)
        .fetch_optional(&mut *tx)
        .await?;
        let kept: TrackOverride = json
            .and_then(|j| parse("a track override", &j))
            .unwrap_or_default();
        let changed = change(&kept);
        if changed == kept {
            return Ok(false);
        }
        let json = serde_json::to_string(&changed).expect("overrides always serialize");
        sqlx::query(
            "INSERT INTO track_overrides (principal, scope, override, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (principal, scope) DO UPDATE SET \
               override = excluded.override, updated_at = excluded.updated_at",
        )
        .bind(principal.to_string())
        .bind(scope)
        .bind(json)
        .bind(self.now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Every override the principal has, most recently made first: the
    /// scope (a show's or a movie's id) and what was picked.
    pub async fn track_overrides(
        &self,
        principal: Principal,
    ) -> Result<Vec<(MediaId, TrackOverride)>, StoreError> {
        let rows: Vec<(MediaId, String)> = sqlx::query_as(
            "SELECT scope, override FROM track_overrides WHERE principal = ?1 \
             ORDER BY updated_at DESC, scope",
        )
        .bind(principal.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(scope, json)| Some((scope, parse("a track override", &json)?)))
            .collect())
    }

    pub async fn clear_track_override(
        &self,
        principal: Principal,
        scope: &MediaId,
    ) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM track_overrides WHERE principal = ?1 AND scope = ?2")
            .bind(principal.to_string())
            .bind(scope)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_types::{SubtitleMode, SubtitleRole};

    use super::super::test_helpers::test_store;
    use super::*;
    use crate::store::users::LocalUserId;
    use spoolframe_policy::tracks::SubtitleChoice;

    const ALICE: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(1)));
    const BOB: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(2)));

    /// A subtitle pick and an audio pick for one show at once: the second
    /// waits for the first's write and keeps it. The first change is held
    /// inside its transaction until the second has begun, which, read
    /// outside one, would read the row before either and drop the other's
    /// pick.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_picks_at_once_keep_each_other() {
        let store = std::sync::Arc::new(test_store("track-override-race").await);
        let (inside_tx, inside_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let first = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .change_track_override(ALICE, &"plex:show:1".parse().unwrap(), move |kept| {
                        inside_tx.send(()).unwrap();
                        go_rx.recv().unwrap();
                        TrackOverride {
                            subtitle: Some(SubtitleChoice::Off),
                            ..kept.clone()
                        }
                    })
                    .await
                    .unwrap()
            })
        };
        tokio::task::spawn_blocking(move || inside_rx.recv().unwrap())
            .await
            .unwrap();
        let second = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .change_track_override(ALICE, &"plex:show:1".parse().unwrap(), |kept| {
                        TrackOverride {
                            audio: Some(spoolframe_policy::tracks::AudioKey {
                                language: Some("fr".into()),
                                role: spoolframe_types::AudioRole::Commentary,
                            }),
                            ..kept.clone()
                        }
                    })
                    .await
                    .unwrap()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        go_tx.send(()).unwrap();
        assert!(first.await.unwrap() && second.await.unwrap());
        let kept = store
            .track_override(ALICE, &"plex:show:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.subtitle, Some(SubtitleChoice::Off));
        assert!(kept.audio.is_some(), "{kept:?}");
    }

    #[tokio::test]
    async fn preferences_are_per_principal_with_defaults() {
        let store = test_store("track-preferences").await;
        let mut always = TrackPreferences::default();
        always.subtitles.mode = SubtitleMode::Always;
        store.set_track_preferences(ALICE, &always).await.unwrap();
        assert_eq!(store.track_preferences(ALICE).await.unwrap(), always);
        assert_eq!(
            store.track_preferences(BOB).await.unwrap(),
            TrackPreferences::default()
        );
    }

    /// Put `json` in `principal`'s row as an older build wrote it.
    async fn plant_preferences(store: &Store, principal: Principal, json: &str) {
        sqlx::query(
            "INSERT INTO track_preferences (principal, preferences, updated_at) \
             VALUES (?1, ?2, 0)",
        )
        .bind(principal.to_string())
        .bind(json)
        .execute(&store.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_row_from_before_picture_subtitles_reads_with_the_new_default() {
        let store = test_store("track-preferences-pre-px13").await;
        // PX-13 added `subtitles.bitmap`; a row written before it has none.
        plant_preferences(
            &store,
            ALICE,
            r#"{"audio":{"languages":["jpn"],"avoid":[]},
                "subtitles":{"mode":"always","languages":["eng"],"sdh":"avoid"}}"#,
        )
        .await;
        let mut expected = TrackPreferences::default();
        expected.audio.languages = vec!["jpn".into()];
        expected.audio.avoid = vec![];
        expected.subtitles.mode = SubtitleMode::Always;
        expected.subtitles.languages = vec!["eng".into()];
        expected.subtitles.sdh = spoolframe_types::SdhPreference::Avoid;
        assert_eq!(store.track_preferences(ALICE).await.unwrap(), expected);
    }

    /// compat(0.19): a row saved before 0.20 has picture subtitles as
    /// "text", which every save wrote whether or not the person chose
    /// it: it is read as no choice, so the server's mode decides (its
    /// default, pictures where the device draws them), not always text.
    /// What the mode makes of no choice is the subtitles' test
    /// `no_choice_of_picture_subtitles_is_the_servers_mode`.
    #[tokio::test]
    async fn a_stored_text_choice_is_left_to_the_servers_mode() {
        let store = test_store("track-preferences-stored-text").await;
        plant_preferences(
            &store,
            ALICE,
            r#"{"audio":{"languages":[],"avoid":[]},
                "subtitles":{"mode":"always","languages":["eng"],"sdh":"accept",
                             "bitmap":"text","forced":"accept"}}"#,
        )
        .await;
        let read = store.track_preferences(ALICE).await.unwrap();
        assert_eq!(read.subtitles.bitmap, None);
    }

    /// compat(0.19): an app before 0.20 saving its preferences writes
    /// "text" whatever it shows: the choice kept stays (as text, if not
    /// supported, the server's), except pictures, which becomes the
    /// server's (the old app's toggle away from pictures).
    #[tokio::test]
    async fn an_old_apps_text_keeps_the_choice_but_pictures() {
        use spoolframe_types::BitmapPreference as P;
        let store = test_store("track-preferences-old-text").await;
        for (kept, wanted) in [
            (Some(P::AsText), Some(P::AsText)),
            (Some(P::IfNotSupported), Some(P::IfNotSupported)),
            (None, None),
            (Some(P::Pictures), None),
        ] {
            let mut preferences = TrackPreferences::default();
            preferences.subtitles.bitmap = kept;
            store
                .set_track_preferences(ALICE, &preferences)
                .await
                .unwrap();
            preferences.subtitles.bitmap = Some(P::LegacyText);
            preferences.subtitles.languages = vec!["jpn".into()];
            store
                .set_track_preferences(ALICE, &preferences)
                .await
                .unwrap();
            let read = store.track_preferences(ALICE).await.unwrap();
            assert_eq!(read.subtitles.bitmap, wanted, "{kept:?}");
            // The rest of the write is kept as it came.
            assert_eq!(read.subtitles.languages, ["jpn"]);
        }
    }

    #[tokio::test]
    async fn a_partial_row_keeps_what_it_has_and_takes_the_rest_from_the_defaults() {
        let store = test_store("track-preferences-partial").await;
        plant_preferences(&store, ALICE, r#"{"audio":{"languages":["eng"]}}"#).await;
        plant_preferences(&store, BOB, "{}").await;
        let mut expected = TrackPreferences::default();
        expected.audio.languages = vec!["eng".into()];
        assert_eq!(store.track_preferences(ALICE).await.unwrap(), expected);
        assert_eq!(
            store.track_preferences(BOB).await.unwrap(),
            TrackPreferences::default()
        );
    }

    #[tokio::test]
    async fn a_row_that_is_not_preferences_reads_as_the_defaults() {
        let store = test_store("track-preferences-garbage").await;
        plant_preferences(&store, ALICE, r#"{"audio":"loud"}"#).await;
        assert_eq!(
            store.track_preferences(ALICE).await.unwrap(),
            TrackPreferences::default()
        );
    }

    #[tokio::test]
    async fn an_override_is_kept_cleared_and_scoped() {
        let store = test_store("track-overrides").await;
        let sdh = TrackOverride {
            audio: None,
            subtitle: Some(SubtitleChoice::Track {
                language: Some("eng".into()),
                role: SubtitleRole::Sdh,
            }),
        };
        let show: &MediaId = &"plex:show:10".parse().unwrap();
        store.set_track_override(ALICE, show, &sdh).await.unwrap();
        assert_eq!(
            store.track_override(ALICE, show).await.unwrap(),
            Some(sdh.clone())
        );
        assert_eq!(store.track_override(BOB, show).await.unwrap(), None);
        assert_eq!(
            store
                .track_override(ALICE, &"plex:movie:1".parse().unwrap())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store.track_overrides(ALICE).await.unwrap(),
            [(show.clone(), sdh)]
        );
        assert_eq!(store.track_overrides(BOB).await.unwrap(), []);
        store.clear_track_override(ALICE, show).await.unwrap();
        assert_eq!(store.track_override(ALICE, show).await.unwrap(), None);
        assert_eq!(store.track_overrides(ALICE).await.unwrap(), []);
    }
}
