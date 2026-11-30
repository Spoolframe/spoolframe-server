//! How a show's episodes are listed (follow-up to P9-12): its type, set
//! by an admin per show, and the order each person reads an anime in.
//!
//! Both are kept by the show's item id, not by anything of Plex's, so a
//! show of Spoolframe's own catalog (P9-06) takes them as it is.

use serde::{Deserialize, Serialize};

use crate::{Item, MediaId};

/// A show's type: how its episodes are listed. Regular until an admin
/// sets another.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum ShowType {
    /// By season and episode number.
    #[default]
    Regular,
    /// Date-based (a daily show): by air date, a tab per year, newest
    /// first.
    Periodic,
    /// By season, or in one absolute order across seasons, as the
    /// person chooses ([`EpisodeOrder`]).
    Anime,
    /// A type this build does not know: read as Regular.
    #[serde(other)]
    Unknown,
}

/// The order a person reads an anime's episodes in. Seasons until they
/// choose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum EpisodeOrder {
    /// Season by season.
    #[default]
    Seasons,
    /// One running number across the regular seasons, specials left out.
    Absolute,
    /// An order this build does not know: `InvalidInput` when set.
    #[serde(other)]
    Unknown,
}

/// Every episode of a show, specials too, and the absolute number of
/// each regular one: what a show's page lists by air date (Periodic) or
/// in absolute order (Anime).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ShowEpisodes {
    /// In no order promised, as the catalog lists them.
    pub episodes: Vec<Item>,
    /// The absolute number of each episode that has one: every regular
    /// episode, never a special.
    pub absolute: Vec<AbsoluteNumber>,
    /// Where the numbers come from.
    pub numbered_by: Numbering,
    /// The order the person reads the show in, so its page needs no
    /// second request.
    #[serde(default)]
    pub order: EpisodeOrder,
}

/// An episode's number across the show's regular seasons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct AbsoluteNumber {
    pub episode: MediaId,
    pub number: u32,
}

/// Where a show's absolute numbers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum Numbering {
    /// The catalog's own, for every regular episode: Plex's
    /// `absoluteIndex`, which it gives a show in absolute order.
    Plex,
    /// Counted by the server: one running number across the regular
    /// seasons in order, from 1, specials left out.
    Counted,
    /// A source this build does not know.
    #[serde(other)]
    Unknown,
}

impl ShowType {
    /// Its name, as the wire, the database and the CLI write it.
    pub fn as_str(self) -> &'static str {
        match self {
            ShowType::Regular => "regular",
            ShowType::Periodic => "periodic",
            ShowType::Anime => "anime",
            ShowType::Unknown => "unknown",
        }
    }

    /// The type named `name`; `None` for one this build does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        [ShowType::Regular, ShowType::Periodic, ShowType::Anime]
            .into_iter()
            .find(|t| t.as_str() == name)
    }
}

impl EpisodeOrder {
    /// Its name, as the wire and the database write it.
    pub fn as_str(self) -> &'static str {
        match self {
            EpisodeOrder::Seasons => "seasons",
            EpisodeOrder::Absolute => "absolute",
            EpisodeOrder::Unknown => "unknown",
        }
    }

    /// The order named `name`; `None` for one this build does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        [EpisodeOrder::Seasons, EpisodeOrder::Absolute]
            .into_iter()
            .find(|o| o.as_str() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_the_wire_and_read_back() {
        for t in [ShowType::Regular, ShowType::Periodic, ShowType::Anime] {
            assert_eq!(
                serde_json::to_value(t).unwrap(),
                serde_json::json!(t.as_str())
            );
            assert_eq!(ShowType::from_name(t.as_str()), Some(t));
        }
        for o in [EpisodeOrder::Seasons, EpisodeOrder::Absolute] {
            assert_eq!(
                serde_json::to_value(o).unwrap(),
                serde_json::json!(o.as_str())
            );
            assert_eq!(EpisodeOrder::from_name(o.as_str()), Some(o));
        }
        let newer: ShowType = serde_json::from_str(r#""soap""#).unwrap();
        assert_eq!(newer, ShowType::Unknown);
        assert_eq!(ShowType::from_name("unknown"), None);
    }
}
