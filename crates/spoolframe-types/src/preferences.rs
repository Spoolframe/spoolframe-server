//! How a viewer wants tracks chosen. Kept per user on the server,
//! so a TV and a laptop choose the same.

use serde::{Deserialize, Serialize};

use crate::media::AudioRole;

/// A language code that stands for the item's original language: the
/// language of the file's default audio track.
pub const ORIGINAL_LANGUAGE: &str = "original";

/// A language code that stands for the device's language: the one the
/// connection's `Hello.language` says, at each choosing. Kept as it is, so
/// a viewer's one setting means each of their devices' own language. Left
/// out where the client says none.
pub const DEVICE_LANGUAGE: &str = "device";

/// Every field is required on the wire: a peer that leaves one out
/// is refused, not filled in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct TrackPreferences {
    pub audio: AudioPreferences,
    pub subtitles: SubtitlePreferences,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct AudioPreferences {
    /// ISO 639 codes in order of preference, or [`ORIGINAL_LANGUAGE`] or
    /// [`DEVICE_LANGUAGE`]. Empty: the file's default track.
    pub languages: Vec<String>,
    /// Roles never chosen while another track is left.
    pub avoid: Vec<AudioRole>,
}

impl Default for AudioPreferences {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            avoid: vec![AudioRole::AudioDescription, AudioRole::Commentary],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct SubtitlePreferences {
    pub mode: SubtitleMode,
    /// ISO 639 codes in order of preference, or [`DEVICE_LANGUAGE`].
    /// Empty: the audio's language. A list of only [`DEVICE_LANGUAGE`] on
    /// a device that says none matches nothing, and is not empty.
    pub languages: Vec<String>,
    pub sdh: SdhPreference,
    /// How picture subtitles (PGS, VobSub, DVB) are shown when the app
    /// leaves it to the server; `None` leaves it to the server's
    /// `subtitles.ocr`. On the wire `None` is `"server"`, which a peer
    /// before it reads as `Text` ([`BitmapPreference`]'s fallback). It has
    /// no effect on a server that does not read them as text.
    #[serde(with = "server_default")]
    pub bitmap: Option<BitmapPreference>,
    /// Forced subtitles (only the parts in another language) among a
    /// subtitle search's results. Playback follows `mode`.
    pub forced: ForcedPreference,
}

/// When subtitles are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum SubtitleMode {
    /// Always, in a preferred language.
    Always,
    /// Only when the audio is not in a preferred subtitle language.
    ForeignOnly,
    Off,
    /// Only forced subtitles (foreign parts, signs) in the audio's
    /// language. Also any mode this build does not know. (Last, as serde
    /// wants of `other`.)
    #[default]
    #[serde(other)]
    ForcedOnly,
}

/// What to do with subtitles for the deaf and hard of hearing: in
/// playback, which track is chosen; in a subtitle search, the
/// results' order, or which are listed at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum SdhPreference {
    /// SDH before plain subtitles.
    Prefer,
    /// Never SDH: a search lists none.
    Avoid,
    /// Only SDH: no subtitles where there is none, and a search lists no
    /// plain ones. An older peer that does not know it reads it as
    /// `Accept`.
    Only,
    /// Plain subtitles first, SDH when there are none. Also any value this
    /// build does not know. (Last, as serde wants of `other`.)
    #[default]
    #[serde(other)]
    Accept,
}

/// What to do with forced subtitles (only the parts in another language:
/// signs, a foreign line) in a subtitle search's results: the
/// same four ways as [`SdhPreference`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum ForcedPreference {
    /// Forced ones before the rest.
    Prefer,
    /// None forced.
    Avoid,
    /// Only forced ones.
    Only,
    /// The rest first, forced ones after. Also any value this build does
    /// not know. (Last, as serde wants of `other`.)
    #[default]
    #[serde(other)]
    Accept,
}

/// How a viewer wants picture subtitles shown: read as text by the
/// server, so any device shows them styled and sized, or as the pictures
/// they are, or as pictures only where the device draws them. A server
/// whose `subtitles.ocr` is `never` reads none: every choice is
/// `Pictures` there.
///
/// A peer before 0.20 knows only `pictures` and `text`, and reads any
/// other value (`if_not_supported`, `as_text`, `server`) as `text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum BitmapPreference {
    /// Drawn by the device if it can, else burned into the video.
    Pictures,
    /// Drawn by a device that draws the track's format; read as text for
    /// any other device, when the server can read the track; else burned
    /// in.
    IfNotSupported,
    /// Read as text when the server can read the track, even on a device
    /// that draws its format; else as `Pictures`. On the wire `as_text`:
    /// the old `text` meant "not chosen" as often as "chosen".
    AsText,
    /// compat(0.19): the deprecated `text`, as an app before 0.20 writes
    /// it. Never kept nor sent: the server merges it with the choice it
    /// keeps (that choice stays, but `Pictures` becomes no choice: the
    /// old app's toggle away from pictures), and reads a kept `text` as
    /// no choice. Not a choice an app offers.
    #[serde(rename = "text")]
    LegacyText,
}

impl BitmapPreference {
    /// What an app's write of `self` leaves kept, `kept` being what was:
    /// the old `text` keeps it, but turns `Pictures` into no choice.
    pub fn merged(written: Option<Self>, kept: Option<Self>) -> Option<Self> {
        match (written, kept) {
            (Some(Self::LegacyText), Some(Self::Pictures | Self::LegacyText)) => None,
            (Some(Self::LegacyText), kept) => kept,
            (written, _) => written,
        }
    }

    /// `choice` as kept: the old `text` is no choice.
    pub fn kept(choice: Option<Self>) -> Option<Self> {
        choice.filter(|c| *c != Self::LegacyText)
    }
}

/// [`SubtitlePreferences::bitmap`] on the wire: `None` as
/// [`server_default::SERVER`], so a peer that requires the field and
/// knows only the values reads it (as its fallback, `text`). `null` and
/// any value this build does not know are read as `None` too; the
/// deprecated `text` as [`BitmapPreference::LegacyText`].
pub mod server_default {
    use serde::de::IntoDeserializer;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::BitmapPreference;

    /// The wire value for "the server's mode decides".
    pub const SERVER: &str = "server";

    /// compat(0.19): the old "read as text", which every save wrote
    /// whether or not the person had chosen, and an app before 0.20
    /// still writes: read as [`BitmapPreference::LegacyText`], which the
    /// server merges on a write and reads as no choice when kept. No
    /// migration: a stored row keeps it until it is next written.
    pub const DEPRECATED_TEXT: &str = "text";

    pub fn serialize<S: Serializer>(
        value: &Option<BitmapPreference>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(preference) => preference.serialize(serializer),
            None => serializer.serialize_str(SERVER),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<BitmapPreference>, D::Error> {
        match Option::<String>::deserialize(deserializer)?.as_deref() {
            None | Some(SERVER) => Ok(None),
            Some(DEPRECATED_TEXT) => Ok(Some(BitmapPreference::LegacyText)),
            Some(name) => {
                let name: serde::de::value::StrDeserializer<'_, D::Error> =
                    name.into_deserializer();
                // A value from a newer peer: as no choice, rather than
                // refusing the whole preferences.
                Ok(BitmapPreference::deserialize(name).ok())
            }
        }
    }
}

/// How the user's music shows in Home's "Recently played" row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum RecentMusicMode {
    /// By where each play was started: the playlist, the album, or the
    /// track when it was queued by hand. A play with no source (one from
    /// before sources were kept) shows its album.
    #[default]
    Sources,
    /// Each track played, its own card.
    Tracks,
    /// Each track played folded into its album, whatever its source.
    Albums,
    /// No music in the row.
    Hidden,
    /// A choice this build does not know: read as [`Self::Sources`].
    #[serde(other)]
    Unknown,
}

/// How the user's shows show in Home's "Recently played" row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum RecentShowsMode {
    /// One card for the show, at its latest episode played.
    Show,
    /// One card for each season played.
    Season,
    /// Each episode played, its own card.
    #[default]
    Episode,
    /// No shows in the row.
    Hidden,
    /// A choice this build does not know: read as [`Self::Episode`].
    #[serde(other)]
    Unknown,
}

/// How the user's films show in Home's "Recently played" row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum RecentMoviesMode {
    /// Each film played, its own card.
    #[default]
    Movie,
    /// No films in the row.
    Hidden,
    /// A choice this build does not know: read as [`Self::Movie`].
    #[serde(other)]
    Unknown,
}

/// How each kind shows in a user's Home "Recently played" row, kept on
/// the server for every device of theirs (`RecentlyPlayedPreferences` and
/// `SetRecentlyPlayedPreferences` in `spoolframe-protocol`). It only
/// changes what the row shows: every play is recorded and counted
/// whatever it says. Every field is required on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct RecentlyPlayedPreferences {
    pub music: RecentMusicMode,
    pub shows: RecentShowsMode,
    pub movies: RecentMoviesMode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_user_follows_the_file_avoids_description_and_shows_only_forced() {
        let p = TrackPreferences::default();
        assert!(p.audio.languages.is_empty());
        assert_eq!(
            p.audio.avoid,
            [AudioRole::AudioDescription, AudioRole::Commentary]
        );
        assert_eq!(p.subtitles.mode, SubtitleMode::ForcedOnly);
    }

    /// The defaults as JSON, with `edit` applied.
    fn full(edit: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
        let mut json = serde_json::to_value(TrackPreferences::default()).unwrap();
        edit(&mut json);
        json
    }

    /// A new person leaves picture subtitles to the server, sent as
    /// "server"; each choice reads by its name.
    #[test]
    fn picture_subtitles_are_the_servers_until_the_viewer_chooses() {
        assert_eq!(TrackPreferences::default().subtitles.bitmap, None);
        assert_eq!(full(|_| {})["subtitles"]["bitmap"], "server");
        for (name, wanted) in [
            ("server", None),
            ("pictures", Some(BitmapPreference::Pictures)),
            ("if_not_supported", Some(BitmapPreference::IfNotSupported)),
            ("as_text", Some(BitmapPreference::AsText)),
        ] {
            let p: TrackPreferences =
                serde_json::from_value(full(|j| j["subtitles"]["bitmap"] = name.into())).unwrap();
            assert_eq!(p.subtitles.bitmap, wanted, "{name}");
            assert_eq!(
                serde_json::to_value(&p).unwrap()["subtitles"]["bitmap"],
                name
            );
        }
        let p: TrackPreferences =
            serde_json::from_value(full(|j| j["subtitles"]["bitmap"] = serde_json::Value::Null))
                .unwrap();
        assert_eq!(p.subtitles.bitmap, None);
    }

    /// compat(0.19): "text", stored by every save before 0.20 and still
    /// written by an older app, reads as its own marker, kept as no
    /// choice.
    #[test]
    fn the_deprecated_text_reads_as_its_marker_and_is_kept_as_no_choice() {
        let p: TrackPreferences =
            serde_json::from_value(full(|j| j["subtitles"]["bitmap"] = "text".into())).unwrap();
        assert_eq!(p.subtitles.bitmap, Some(BitmapPreference::LegacyText));
        assert_eq!(BitmapPreference::kept(p.subtitles.bitmap), None);
    }

    /// An old app's "text" keeps the choice kept, but turns pictures
    /// into no choice: its toggle away from pictures. A current value
    /// replaces what was kept.
    #[test]
    fn an_old_apps_text_keeps_the_choice_but_pictures() {
        use BitmapPreference as P;
        let text = Some(P::LegacyText);
        for (kept, wanted) in [
            (Some(P::AsText), Some(P::AsText)),
            (Some(P::IfNotSupported), Some(P::IfNotSupported)),
            (None, None),
            (Some(P::Pictures), None),
        ] {
            assert_eq!(P::merged(text, kept), wanted, "{kept:?}");
        }
        assert_eq!(
            P::merged(Some(P::Pictures), Some(P::AsText)),
            Some(P::Pictures)
        );
        assert_eq!(P::merged(None, Some(P::AsText)), None);
    }

    #[test]
    fn a_picture_subtitle_preference_this_build_does_not_know_is_no_choice() {
        let p: TrackPreferences =
            serde_json::from_value(full(|j| j["subtitles"]["bitmap"] = "hologram".into())).unwrap();
        assert_eq!(p.subtitles.bitmap, None);
    }

    /// A peer before 0.20 reads every new value as its fallback, `text`,
    /// as it reads any value it does not know.
    #[test]
    fn a_peer_before_them_reads_the_new_values_as_text() {
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "snake_case")]
        enum Before {
            Pictures,
            #[serde(other)]
            Text,
        }
        for value in [
            None,
            Some(BitmapPreference::IfNotSupported),
            Some(BitmapPreference::AsText),
        ] {
            let mut p = TrackPreferences::default();
            p.subtitles.bitmap = value;
            let wire = serde_json::to_value(&p).unwrap()["subtitles"]["bitmap"].clone();
            assert_eq!(
                serde_json::from_value::<Before>(wire).unwrap(),
                Before::Text
            );
        }
    }

    #[test]
    fn every_field_round_trips() {
        let p: TrackPreferences = serde_json::from_value(full(|_| {})).unwrap();
        assert_eq!(p, TrackPreferences::default());
    }

    #[test]
    fn only_sdh_reads_and_an_unknown_sdh_preference_is_accept() {
        let p: TrackPreferences =
            serde_json::from_value(full(|j| j["subtitles"]["sdh"] = "only".into())).unwrap();
        assert_eq!(p.subtitles.sdh, SdhPreference::Only);
        let p: TrackPreferences =
            serde_json::from_value(full(|j| j["subtitles"]["sdh"] = "sometimes".into())).unwrap();
        assert_eq!(p.subtitles.sdh, SdhPreference::Accept);
    }

    #[test]
    fn a_forced_preference_reads_by_name_and_an_unknown_one_is_accept() {
        assert_eq!(
            TrackPreferences::default().subtitles.forced,
            ForcedPreference::Accept
        );
        for (name, wanted) in [
            ("prefer", ForcedPreference::Prefer),
            ("avoid", ForcedPreference::Avoid),
            ("only", ForcedPreference::Only),
            ("accept", ForcedPreference::Accept),
            ("hologram", ForcedPreference::Accept),
        ] {
            let p: TrackPreferences =
                serde_json::from_value(full(|j| j["subtitles"]["forced"] = name.into())).unwrap();
            assert_eq!(p.subtitles.forced, wanted, "{name}");
        }
    }

    /// Preferences without the forced preference, as a peer before the
    /// reset to revision 1 could send them, are refused.
    #[test]
    fn preferences_without_the_forced_preference_are_refused() {
        let error = serde_json::from_value::<TrackPreferences>(full(|j| {
            j["subtitles"].as_object_mut().unwrap().remove("forced");
        }))
        .unwrap_err();
        assert!(
            error.to_string().contains("missing field `forced`"),
            "{error}"
        );
    }

    /// Each field in turn, by its JSON path, left out of the defaults.
    /// (Not `subtitles.forced`, which a peer before it leaves out.)
    #[test]
    fn preferences_missing_any_field_are_refused() {
        for (section, field) in [
            (None, "audio"),
            (None, "subtitles"),
            (Some("audio"), "languages"),
            (Some("audio"), "avoid"),
            (Some("subtitles"), "mode"),
            (Some("subtitles"), "languages"),
            (Some("subtitles"), "sdh"),
            (Some("subtitles"), "bitmap"),
        ] {
            let json = full(|j| {
                let object = match section {
                    Some(section) => &mut j[section],
                    None => j,
                };
                object.as_object_mut().unwrap().remove(field);
            });
            let error = serde_json::from_value::<TrackPreferences>(json).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("missing field `{field}`")),
                "{section:?}.{field}: {error}"
            );
        }
    }
}
