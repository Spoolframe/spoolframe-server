//! A title's id outside any server's keys, as `scheme://id`: Plex's own
//! (`plex://movie/…`), and its agents' (`imdb://tt0078748`, `tmdb://348`,
//! `tvdb://…`), and MusicBrainz's `mbid://…` for music.
//!
//! Opaque, as the protocol's ids are: no text is refused. A scheme this
//! build does not name is [`Provider::Other`], kept as it came, so an id a
//! newer catalog or a paired server writes still matches the same text.
//! On the wire and in a column it is the text it replaces.

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A title's id at a provider, as `scheme://id`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExternalId(String);

/// Whose id an [`ExternalId`] is, by its scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Provider {
    /// `imdb://`
    Imdb,
    /// `tmdb://`
    Tmdb,
    /// `tvdb://`
    Tvdb,
    /// `mbid://`: MusicBrainz.
    MusicBrainz,
    /// `plex://`: Plex's own.
    Plex,
    /// Any other scheme, or none.
    Other,
}

impl ExternalId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// Whose id it is, by its scheme.
    pub fn provider(&self) -> Provider {
        match self.0.split_once("://").map(|(scheme, _)| scheme) {
            Some("imdb") => Provider::Imdb,
            Some("tmdb") => Provider::Tmdb,
            Some("tvdb") => Provider::Tvdb,
            Some("mbid") => Provider::MusicBrainz,
            Some("plex") => Provider::Plex,
            _ => Provider::Other,
        }
    }

    /// `ids`, text as a pair or a catalog sent it, as external ids. Text
    /// only: an id of another kind is never an external id.
    pub fn all(ids: &[String]) -> Vec<Self> {
        ids.iter().map(|id| Self::from(id.as_str())).collect()
    }
}

impl From<String> for ExternalId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<&str> for ExternalId {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
    }
}

impl FromStr for ExternalId {
    type Err = Infallible;

    fn from_str(id: &str) -> Result<Self, Infallible> {
        Ok(Self::from(id))
    }
}

impl From<ExternalId> for String {
    fn from(id: ExternalId) -> String {
        id.0
    }
}

impl AsRef<str> for ExternalId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ExternalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for ExternalId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ExternalId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_provider_is_its_scheme() {
        let providers: Vec<Provider> = [
            "imdb://tt0078748",
            "tmdb://348",
            "tvdb://77",
            "mbid://5b11f4ce",
            "plex://movie/5d776",
            "com.plexapp.agents.none://1",
            "no scheme",
        ]
        .into_iter()
        .map(|id| ExternalId::from(id).provider())
        .collect();
        assert_eq!(
            providers,
            [
                Provider::Imdb,
                Provider::Tmdb,
                Provider::Tvdb,
                Provider::MusicBrainz,
                Provider::Plex,
                Provider::Other,
                Provider::Other,
            ]
        );
    }

    #[test]
    fn it_is_its_text_on_the_wire() {
        let id = ExternalId::from("imdb://tt0078748");
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(
            (
                json.as_str(),
                serde_json::from_str::<ExternalId>(&json).unwrap()
            ),
            ("\"imdb://tt0078748\"", id)
        );
    }
}
