//! Shared track policy; the server supplies persistence and probed tracks.
pub use spoolframe_policy::tracks::*;

use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_types::{Item, MediaId, MediaKind};

/// What a track override for `id` applies to: its show for an episode,
/// so a pick carries to the rest of the series; else `id` itself.
pub async fn override_scope(catalog: &dyn Catalog, id: &MediaId) -> Result<MediaId, CatalogError> {
    if id.kind() != MediaKind::Episode {
        return Ok(id.clone());
    }
    Ok(scope_of(&catalog.item(id).await?.item))
}

/// [`override_scope`] of `item`, already read.
pub fn scope_of(item: &Item) -> MediaId {
    match item {
        Item::Episode(e) => e.show_id.clone(),
        other => other.id().clone(),
    }
}

/// A subtitle picked, as a log line shows it: its place in the item's
/// track list (what a client sends), its language, forced, and its
/// title; `off` for none. Read beside an app's own log, a mix-up of the
/// server's list and the player's tracks shows.
pub fn subtitle_logged(
    subtitles: &[spoolframe_media::SubtitleStream],
    index: Option<u32>,
) -> String {
    let Some(index) = index else {
        return "off".to_owned();
    };
    let track = subtitles
        .get(index as usize)
        .map(|t| (t.language.as_deref(), t.forced, t.title.as_deref()));
    track_logged(index, track)
}

/// An audio track picked, as [`subtitle_logged`] shows a subtitle: its
/// place, language and title; `none` for none.
pub fn audio_logged(audio: &[spoolframe_media::AudioStream], index: Option<u32>) -> String {
    let Some(index) = index else {
        return "none".to_owned();
    };
    let track = audio
        .get(index as usize)
        .map(|t| (t.language.as_deref(), false, t.title.as_deref()));
    track_logged(index, track)
}

/// Track `index` as both logs show it, from its (language, forced,
/// title); `None` is a place the list has no track at.
fn track_logged(index: u32, track: Option<(Option<&str>, bool, Option<&str>)>) -> String {
    use std::fmt::Write as _;
    let Some((language, forced, title)) = track else {
        return format!("#{index} (no such track)");
    };
    let mut line = format!("#{index} {}", language.unwrap_or("und"));
    if forced {
        line.push_str(" forced");
    }
    if let Some(title) = title {
        let _ = write!(line, " {title:?}");
    }
    line
}

#[cfg(test)]
use spoolframe_protocol::{ChosenTracks, Selection, TrackReason};
#[cfg(test)]
use spoolframe_types::preferences::{DEVICE_LANGUAGE, ORIGINAL_LANGUAGE};
#[cfg(test)]
use spoolframe_types::{
    AudioRole, AudioTrack, MediaTracks, SdhPreference, SubtitleMode, SubtitleRole, SubtitleTrack,
    TrackPreferences,
};

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use spoolframe_types::{AudioPreferences, SubtitlePreferences};

    use super::*;

    use std::path::PathBuf;

    use spoolframe_types::{Container, VideoCodec, VideoTrack};

    use crate::principal::Principal;
    use crate::store::test_helpers::test_store;
    use crate::store::users::LocalUserId;
    use crate::test_support::{FakeCatalog, episode};

    fn stream(
        language: Option<&str>,
        forced: bool,
        title: Option<&str>,
    ) -> spoolframe_media::SubtitleStream {
        spoolframe_media::SubtitleStream {
            source: spoolframe_media::SubtitleSource::Embedded { index: 3 },
            codec: "subrip".into(),
            kind: spoolframe_media::SubtitleKind::Text,
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
            forced,
            default: false,
            role: if forced {
                SubtitleRole::Forced
            } else {
                SubtitleRole::Full
            },
        }
    }

    /// A picked subtitle is logged by its place in the list, its
    /// language, forced, and title; none as "off".
    #[test]
    fn a_picked_subtitle_is_logged_by_place_language_forced_and_title() {
        let list = [
            stream(Some("eng"), false, None),
            stream(Some("eng"), true, Some("Signs")),
        ];
        assert_eq!(subtitle_logged(&list, Some(1)), "#1 eng forced \"Signs\"");
        assert_eq!(subtitle_logged(&list, Some(0)), "#0 eng");
        assert_eq!(subtitle_logged(&list, None), "off");
        assert_eq!(subtitle_logged(&list, Some(5)), "#5 (no such track)");
    }

    /// As a device that says no language.
    fn choose(
        tracks: &MediaTracks,
        preferences: &TrackPreferences,
        override_: Option<&TrackOverride>,
    ) -> ChosenTracks {
        super::choose(tracks, preferences, override_, None)
    }

    const ALICE: Principal = Principal::LocalUser(LocalUserId::from_uuid(uuid::Uuid::from_u128(1)));

    /// Brooklyn Nine-Nine S07E01's tracks, from the recorded probe.
    fn b99() -> MediaTracks {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../spoolframe-media/tests/fixtures/b99-s07e01.json"
        );
        let probe = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        spoolframe_media::MediaDescriptor::from_probe(&probe).tracks()
    }

    fn english(mode: SubtitleMode, sdh: SdhPreference) -> TrackPreferences {
        TrackPreferences {
            audio: AudioPreferences {
                languages: vec!["eng".into()],
                ..AudioPreferences::default()
            },
            subtitles: SubtitlePreferences {
                mode,
                languages: vec!["eng".into()],
                sdh,
                ..SubtitlePreferences::default()
            },
        }
    }

    fn sdh_position(tracks: &MediaTracks) -> u32 {
        tracks
            .subtitles
            .iter()
            .position(|s| s.role == SubtitleRole::Sdh)
            .unwrap() as u32
    }

    #[test]
    fn b99_plays_the_main_english_track_not_the_description_nor_portuguese() {
        let tracks = b99();
        let chosen = choose(
            &tracks,
            &english(SubtitleMode::Off, SdhPreference::Accept),
            None,
        );
        // Stream 3: the third audio track, position 2.
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::Preferences);
        assert_eq!(tracks.audio[2].channels, Some(6));
    }

    #[test]
    fn b99_with_default_preferences_still_avoids_the_description() {
        let chosen = choose(&b99(), &TrackPreferences::default(), None);
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
    }

    #[test]
    fn b99_always_english_shows_the_sdh_track_because_it_is_the_only_one() {
        let tracks = b99();
        let chosen = choose(
            &tracks,
            &english(SubtitleMode::Always, SdhPreference::Accept),
            None,
        );
        assert_eq!(chosen.selection.subtitle, Some(sdh_position(&tracks)));
        assert_eq!(chosen.subtitle, TrackReason::Preferences);
    }

    #[test]
    fn b99_avoiding_sdh_shows_none() {
        let chosen = choose(
            &b99(),
            &english(SubtitleMode::Always, SdhPreference::Avoid),
            None,
        );
        assert_eq!(chosen.selection.subtitle, None);
        assert_eq!(chosen.subtitle, TrackReason::NoneMatched);
    }

    #[test]
    fn foreign_only_shows_nothing_for_english_audio() {
        let chosen = choose(
            &b99(),
            &english(SubtitleMode::ForeignOnly, SdhPreference::Accept),
            None,
        );
        assert_eq!(chosen.selection.subtitle, None);
        assert_eq!(chosen.subtitle, TrackReason::NotWanted);
    }

    #[test]
    fn forced_only_follows_the_audio_language() {
        let tracks = b99();
        let mut german = TrackPreferences::default();
        german.audio.languages = vec!["deu".into()];
        let chosen = choose(&tracks, &german, None);
        let audio = &tracks.audio[chosen.selection.audio.unwrap() as usize];
        assert_eq!(audio.language.as_deref(), Some("ger"));
        let subtitle = &tracks.subtitles[chosen.selection.subtitle.unwrap() as usize];
        assert_eq!(
            (subtitle.language.as_deref(), subtitle.role),
            (Some("ger"), SubtitleRole::Forced)
        );
    }

    #[test]
    fn original_means_the_default_track_s_language() {
        let mut p = TrackPreferences::default();
        p.audio.languages = vec![ORIGINAL_LANGUAGE.into(), "por".into()];
        let chosen = choose(&b99(), &p, None);
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::Preferences);
    }

    #[test]
    fn an_avoided_role_is_kept_when_it_is_all_there_is() {
        let tracks = MediaTracks {
            audio: vec![AudioTrack {
                language: Some("eng".into()),
                title: Some("Commentary".into()),
                channels: Some(2),
                default: false,
                role: AudioRole::Commentary,
            }],
            ..MediaTracks::default()
        };
        let chosen = choose(&tracks, &TrackPreferences::default(), None);
        assert_eq!(chosen.selection.audio, Some(0));
        assert_eq!(chosen.subtitle, TrackReason::NoTracks);
    }

    fn subtitle(language: &str, role: SubtitleRole) -> SubtitleTrack {
        SubtitleTrack {
            language: Some(language.into()),
            title: None,
            forced: role == SubtitleRole::Forced,
            default: false,
            external: false,
            role,
            timing: None,
            download: None,
        }
    }

    #[test]
    fn a_series_override_follows_language_and_role_to_another_position() {
        let e01 = b99();
        let picked = Selection {
            audio: Some(2),
            subtitle: Some(sdh_position(&e01)),
        };
        let remembered = TrackOverride::from_selection(&e01, picked);

        // E05: the same tracks with one more subtitle in front.
        let mut e05 = e01.clone();
        e05.subtitles.insert(0, subtitle("ara", SubtitleRole::Full));
        let chosen = choose(&e05, &TrackPreferences::default(), Some(&remembered));
        assert_eq!(chosen.selection.subtitle, Some(sdh_position(&e05)));
        assert_ne!(chosen.selection.subtitle, picked.subtitle);
        assert_eq!(chosen.subtitle, TrackReason::Override);
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::Override);
    }

    #[test]
    fn subtitles_turned_off_stay_off_for_the_series() {
        let e01 = b99();
        let remembered = TrackOverride::from_selection(
            &e01,
            Selection {
                audio: None,
                subtitle: None,
            },
        );
        let chosen = choose(
            &e01,
            &english(SubtitleMode::Always, SdhPreference::Accept),
            Some(&remembered),
        );
        assert_eq!(chosen.selection.subtitle, None);
        assert_eq!(chosen.subtitle, TrackReason::Override);
        // Audio was not picked, so it follows the preferences.
        assert_eq!(chosen.audio, TrackReason::Preferences);
    }

    #[test]
    fn an_override_with_no_match_falls_back_to_the_preferences() {
        let remembered = TrackOverride {
            audio: Some(AudioKey {
                language: Some("kor".into()),
                role: AudioRole::Main,
            }),
            subtitle: None,
        };
        let chosen = choose(&b99(), &TrackPreferences::default(), Some(&remembered));
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
    }

    #[test]
    fn subtitle_languages_match_across_spellings() {
        let tracks = MediaTracks {
            subtitles: vec![
                subtitle("fr", SubtitleRole::Full),
                subtitle("en", SubtitleRole::Full),
            ],
            ..MediaTracks::default()
        };
        let chosen = choose(
            &tracks,
            &english(SubtitleMode::Always, SdhPreference::Accept),
            None,
        );
        assert_eq!(chosen.selection.subtitle, Some(1));
    }

    #[test]
    fn sdh_preferred_comes_before_full() {
        let tracks = MediaTracks {
            subtitles: vec![
                subtitle("eng", SubtitleRole::Full),
                subtitle("eng", SubtitleRole::Sdh),
                subtitle("eng", SubtitleRole::Commentary),
            ],
            ..MediaTracks::default()
        };
        let pick = |sdh| {
            choose(&tracks, &english(SubtitleMode::Always, sdh), None)
                .selection
                .subtitle
        };
        assert_eq!(pick(SdhPreference::Prefer), Some(1));
        assert_eq!(pick(SdhPreference::Accept), Some(0));
        assert_eq!(pick(SdhPreference::Avoid), Some(0));
        assert_eq!(pick(SdhPreference::Only), Some(1));
    }

    /// Only SDH: where there is none, no subtitles rather than plain ones.
    #[test]
    fn only_sdh_shows_nothing_without_an_sdh_track() {
        let tracks = MediaTracks {
            subtitles: vec![subtitle("eng", SubtitleRole::Full)],
            ..MediaTracks::default()
        };
        let chosen = choose(
            &tracks,
            &english(SubtitleMode::Always, SdhPreference::Only),
            None,
        );
        assert_eq!(chosen.selection.subtitle, None);
    }

    /// The B99 file's container and picture, as a client's track list
    /// says them.
    #[test]
    fn the_tracks_say_what_the_file_and_its_picture_are() {
        let tracks = b99();
        assert_eq!(tracks.container, Some(Container::Matroska));
        assert_eq!(tracks.bit_rate, Some(11_473_194));
        assert_eq!(
            tracks.video,
            Some(VideoTrack {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                bit_depth: 8,
                hdr: None,
                bit_rate: Some(4_934_228),
            })
        );
    }

    /// A user who never set preferences has the defaults: the main audio,
    /// not the description, and no subtitle (forced only, and B99 has no
    /// English forced one).
    #[tokio::test]
    async fn a_new_user_gets_the_main_audio_and_no_description() {
        let store = test_store("tracks-defaults").await;
        let preferences = store.track_preferences(ALICE).await.unwrap();
        let chosen = choose(&b99(), &preferences, None);
        assert_eq!(chosen.selection.audio, Some(2));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
        assert_eq!(chosen.selection.subtitle, None);
        assert_eq!(chosen.subtitle, TrackReason::NoneMatched);
    }

    /// Saw: its default track is the Italian dub, with English subtitles
    /// of both kinds and Italian forced ones.
    fn saw() -> MediaTracks {
        let audio = |language: &str, default| AudioTrack {
            language: Some(language.into()),
            title: None,
            channels: Some(6),
            default,
            role: AudioRole::Main,
        };
        MediaTracks {
            audio: vec![audio("ita", true), audio("eng", false)],
            subtitles: vec![
                subtitle("eng", SubtitleRole::Full),
                subtitle("eng", SubtitleRole::Sdh),
                subtitle("ita", SubtitleRole::Forced),
                subtitle("ita", SubtitleRole::Full),
            ],
            ..MediaTracks::default()
        }
    }

    fn wanting(audio: &[&str], mode: SubtitleMode, subtitles: &[&str]) -> TrackPreferences {
        let mut preferences = TrackPreferences::default();
        preferences.audio.languages = audio.iter().map(|&l| l.into()).collect();
        preferences.subtitles.mode = mode;
        preferences.subtitles.languages = subtitles.iter().map(|&l| l.into()).collect();
        preferences
    }

    /// The tracks for a viewer wanting `preferences` on a device in `tag`.
    fn on_device(preferences: &TrackPreferences, tag: Option<&str>) -> ChosenTracks {
        super::choose(&saw(), preferences, None, tag)
    }

    /// The film as it was made, in the viewer's language beneath it, the
    /// kind of subtitles their SDH setting asks.
    #[test]
    fn original_audio_with_device_subtitles_on_saw_is_italian_with_english() {
        let mut preferences = wanting(
            &[ORIGINAL_LANGUAGE],
            SubtitleMode::ForeignOnly,
            &[DEVICE_LANGUAGE],
        );
        for (sdh, subtitle) in [(SdhPreference::Accept, 0), (SdhPreference::Prefer, 1)] {
            preferences.subtitles.sdh = sdh;
            let chosen = on_device(&preferences, Some("en-US"));
            assert_eq!(chosen.selection.audio, Some(0));
            assert_eq!(chosen.audio, TrackReason::Preferences);
            assert_eq!(chosen.selection.subtitle, Some(subtitle), "{sdh:?}");
        }
    }

    #[test]
    fn device_audio_on_saw_on_an_english_tv_is_english() {
        let preferences = wanting(&[DEVICE_LANGUAGE], SubtitleMode::Off, &[]);
        let chosen = on_device(&preferences, Some("en-US"));
        assert_eq!(chosen.selection.audio, Some(1));
        assert_eq!(chosen.audio, TrackReason::Preferences);
    }

    /// `device` is not "the audio's language": with no language it can
    /// match nothing, though the Italian subtitles are there.
    #[test]
    fn device_subtitles_with_no_language_sent_show_none() {
        for mode in [SubtitleMode::Always, SubtitleMode::ForeignOnly] {
            for tag in [None, Some("und")] {
                let chosen = on_device(&wanting(&[], mode, &[DEVICE_LANGUAGE]), tag);
                assert_eq!(chosen.selection.subtitle, None, "{mode:?}, {tag:?}");
                assert_eq!(chosen.subtitle, TrackReason::NoneMatched);
            }
        }
    }

    /// A list that says nothing is still the audio's language.
    #[test]
    fn empty_subtitle_languages_stay_the_audio_s_on_any_device() {
        let chosen = on_device(&wanting(&[], SubtitleMode::Always, &[]), Some("en-US"));
        assert_eq!(chosen.selection.subtitle, Some(3));
    }

    /// `device` with no language is skipped, as `original` is, and the
    /// next one counts.
    #[test]
    fn device_audio_with_no_language_goes_on_to_the_next() {
        let preferences = wanting(&[DEVICE_LANGUAGE, "eng"], SubtitleMode::Off, &[]);
        assert_eq!(on_device(&preferences, None).selection.audio, Some(1));
    }

    /// Each falls back by itself: German the file lacks leaves its default
    /// audio, and the subtitles still go by the device, or the reverse.
    #[test]
    fn audio_and_subtitles_fall_back_apart() {
        let chosen = on_device(
            &wanting(&["ger"], SubtitleMode::Always, &[DEVICE_LANGUAGE]),
            Some("en-US"),
        );
        assert_eq!(chosen.selection.audio, Some(0));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
        assert_eq!(chosen.selection.subtitle, Some(0));
        let chosen = on_device(
            &wanting(&[DEVICE_LANGUAGE], SubtitleMode::Always, &["eng"]),
            Some("de-DE"),
        );
        assert_eq!(chosen.selection.audio, Some(0));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
        assert_eq!(chosen.selection.subtitle, Some(0));
    }

    /// A device's `und` is no language, and no match for a track's `und`.
    #[test]
    fn a_tag_that_names_no_language_matches_no_track() {
        let mut tracks = saw();
        tracks.audio[1].language = Some("und".into());
        let preferences = wanting(&[DEVICE_LANGUAGE], SubtitleMode::Off, &[]);
        let chosen = super::choose(&tracks, &preferences, None, Some("und"));
        assert_eq!(chosen.selection.audio, Some(0));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
    }

    /// A foreign film with an English commentary: the viewer who avoids
    /// commentaries hears the film, whichever language they prefer.
    #[test]
    fn a_language_only_an_avoided_role_speaks_is_passed_over() {
        let mut tracks = saw();
        tracks.audio[1].role = AudioRole::Commentary;
        let chosen = choose(&tracks, &wanting(&["eng"], SubtitleMode::Off, &[]), None);
        assert_eq!(chosen.selection.audio, Some(0));
        assert_eq!(chosen.audio, TrackReason::FileDefault);
    }

    /// A pick on episode 12 is kept for its show, so episode 13 (the same
    /// tracks) is chosen by it, until it is cleared from either episode.
    #[tokio::test]
    async fn a_pick_on_one_episode_carries_to_the_next_until_cleared() {
        crate::catalog::scope::as_person(async move {
            let store = test_store("tracks-override").await;
            let catalog = FakeCatalog::new(PathBuf::from("/nonexistent/movie.mkv"));
            let (e12, e13) = (episode("12", "11", 1, 1), episode("13", "11", 1, 2));
            let (e12, e13) = (e12.id(), e13.id());
            let always = english(SubtitleMode::Always, SdhPreference::Accept);
            store.set_track_preferences(ALICE, &always).await.unwrap();
            // On episode 12 the viewer turns subtitles off.
            let picked = Selection {
                audio: Some(2),
                subtitle: None,
            };
            let scope = override_scope(&catalog, e12).await.unwrap();
            let remembered = TrackOverride::from_selection(&b99(), picked);
            store
                .set_track_override(ALICE, &scope, &remembered)
                .await
                .unwrap();

            let chosen_for = async |id| {
                let scope = override_scope(&catalog, id).await.unwrap();
                let preferences = store.track_preferences(ALICE).await.unwrap();
                let remembered = store.track_override(ALICE, &scope).await.unwrap();
                choose(&b99(), &preferences, remembered.as_ref())
            };
            let next = chosen_for(e13).await;
            assert_eq!(next.selection.subtitle, None);
            assert_eq!(next.subtitle, TrackReason::Override);
            assert_eq!(next.audio, TrackReason::Override);

            let scope = override_scope(&catalog, e13).await.unwrap();
            store.clear_track_override(ALICE, &scope).await.unwrap();
            assert_eq!(chosen_for(e13).await.subtitle, TrackReason::Preferences);
        })
        .await
    }

    #[tokio::test]
    async fn an_override_of_anything_but_an_episode_is_its_own() {
        crate::catalog::scope::as_person(async move {
            let catalog = FakeCatalog::new(PathBuf::from("/nonexistent/movie.mkv"));
            let movie = crate::test_support::movie();
            assert_eq!(
                override_scope(&catalog, movie.id()).await.unwrap(),
                *movie.id()
            );
            let e15 = episode("15", "14", 2, 1);
            assert_eq!(
                override_scope(&catalog, e15.id()).await.unwrap(),
                "plex:show:10".parse::<MediaId>().unwrap()
            );
        })
        .await
    }
}
