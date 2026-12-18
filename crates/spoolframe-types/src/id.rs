//! Identifiers. On the wire each one is a namespaced string, for example
//! `plex:movie:12345`.
//!
//! Clients treat them as opaque: they compare them and send them back, and
//! never take them apart. The namespace is part of the ID so that `native:`
//! IDs (and, with federation, IDs from another server) can be added without
//! a format change. Only the server reads the parts, through the accessors.
//!
//! A paired server's item is in [`Namespace::Federated`]: its key
//! is the origin's server id, then the id the origin knows it by without
//! the kind, which the federated id carries already
//! (`fed:movie:mzxw6ytbojtg633c:plex:12`). The origin is the server id,
//! not its endpoint key, so a rotated key keeps every id.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::ServerId;
use crate::model::LibraryKind;

/// Why a string is not a valid identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("{0:?} is not a known ID namespace")]
    UnknownNamespace(String),
    #[error("{0:?} is not a known media kind")]
    UnknownKind(String),
    #[error("{0:?} has no key")]
    MissingKey(String),
}

/// Which catalog an ID belongs to. Ordered only so ids go in sorted
/// sets; the order means nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Namespace {
    /// An item in the Plex library; the key is its Plex `ratingKey`.
    Plex,
    /// Something the server made itself rather than a catalog: a sheet of
    /// frame previews, an [`ArtworkId`] like `preview:<set>/<n>`.
    Preview,
    /// An image the server keeps or draws itself: a playlist's
    /// uploaded cover (`image:playlist/<hash>`), its mosaic, a built-in
    /// playlist's tile. Only ever an [`ArtworkId`].
    Image,
    /// A paired server's, as this server caches it: the key is the
    /// origin's server id and the id the origin knows it by
    /// (`fed:movie:<origin>:plex:12`, `fed:<origin>:plex:2`).
    Federated,
    /// One of the three meta libraries (P9-12): `meta:movies`,
    /// `meta:shows`, `meta:music`. Only ever a [`LibraryId`], and only to
    /// a client that named `spoolframe:meta-libraries`; each one merges
    /// the sources of its kind the person may see.
    Meta,
}

impl Namespace {
    fn as_str(self) -> &'static str {
        match self {
            Namespace::Plex => "plex",
            Namespace::Preview => "preview",
            Namespace::Image => "image",
            Namespace::Federated => "fed",
            Namespace::Meta => "meta",
        }
    }
}

/// A federated key's origin and the rest, if it is one: an origin that
/// is no server id names no paired server.
fn split_origin(key: &str) -> Option<(ServerId, &str)> {
    let (origin, rest) = key.split_once(':').filter(|(_, rest)| !rest.is_empty())?;
    Some((ServerId::parse(origin).ok()?, rest))
}

impl FromStr for Namespace {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, IdError> {
        match s {
            "plex" => Ok(Namespace::Plex),
            "preview" => Ok(Namespace::Preview),
            "image" => Ok(Namespace::Image),
            "fed" => Ok(Namespace::Federated),
            "meta" => Ok(Namespace::Meta),
            other => Err(IdError::UnknownNamespace(other.to_owned())),
        }
    }
}

/// What kind of item a [`MediaId`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Movie,
    Show,
    Season,
    Episode,
    Artist,
    Album,
    Track,
}

impl MediaKind {
    /// Its name in an id (`movie` in `plex:movie:12`).
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Show => "show",
            MediaKind::Season => "season",
            MediaKind::Episode => "episode",
            MediaKind::Artist => "artist",
            MediaKind::Album => "album",
            MediaKind::Track => "track",
        }
    }

    /// Whether an item of this kind plays: a movie, an episode or a
    /// track, never a show, a season, an artist or an album.
    pub fn plays(self) -> bool {
        matches!(
            self,
            MediaKind::Movie | MediaKind::Episode | MediaKind::Track
        )
    }
}

impl FromStr for MediaKind {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, IdError> {
        Ok(match s {
            "movie" => MediaKind::Movie,
            "show" => MediaKind::Show,
            "season" => MediaKind::Season,
            "episode" => MediaKind::Episode,
            "artist" => MediaKind::Artist,
            "album" => MediaKind::Album,
            "track" => MediaKind::Track,
            other => return Err(IdError::UnknownKind(other.to_owned())),
        })
    }
}

/// A key must be non-empty; it may contain `:` (only the leading parts are
/// split off).
fn key(whole: &str, key: Option<&str>) -> Result<String, IdError> {
    match key {
        Some(k) if !k.is_empty() => Ok(k.to_owned()),
        _ => Err(IdError::MissingKey(whole.to_owned())),
    }
}

/// A movie, show, season, episode, artist, album or track:
/// `<namespace>:<kind>:<key>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MediaId {
    namespace: Namespace,
    kind: MediaKind,
    key: String,
}

impl MediaId {
    /// Build an ID. The server does this; clients only receive them.
    pub fn new(
        namespace: Namespace,
        kind: MediaKind,
        key: impl Into<String>,
    ) -> Result<Self, IdError> {
        let key = key.into();
        if key.is_empty() {
            return Err(IdError::MissingKey(format!(
                "{}:{}:",
                namespace.as_str(),
                kind.as_str()
            )));
        }
        Ok(Self {
            namespace,
            kind,
            key,
        })
    }

    /// For the server: which catalog resolves this ID.
    pub fn namespace(&self) -> Namespace {
        self.namespace
    }

    /// For the server: what kind of item this is.
    pub fn kind(&self) -> MediaKind {
        self.kind
    }

    /// Whether it is a show's id.
    pub fn is_show(&self) -> bool {
        self.kind == MediaKind::Show
    }

    /// For the server: the catalog's own key for the item.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// `remote`, an item of the server whose server id is `origin`, as
    /// this server names it: `fed:<kind>:<origin>:<namespace>:<key>`.
    pub fn federated(origin: &ServerId, remote: &MediaId) -> Self {
        Self {
            namespace: Namespace::Federated,
            kind: remote.kind,
            key: format!("{origin}:{}:{}", remote.namespace.as_str(), remote.key),
        }
    }

    /// For a federated id: the origin's server id, and the id the origin
    /// knows the item by. `None` for any other id, or one that does not
    /// read as one.
    pub fn remote(&self) -> Option<(ServerId, MediaId)> {
        if self.namespace != Namespace::Federated {
            return None;
        }
        let (origin, rest) = split_origin(&self.key)?;
        let (namespace, key) = rest.split_once(':')?;
        Some((
            origin,
            Self::new(namespace.parse().ok()?, self.kind, key).ok()?,
        ))
    }

    /// The server id of the paired server a federated id's item is on;
    /// `None` for this server's own, as [`MediaId::remote`] reads it.
    pub fn origin(&self) -> Option<ServerId> {
        self.remote().map(|(origin, _)| origin)
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.namespace.as_str(),
            self.kind.as_str(),
            self.key
        )
    }
}

/// Ordered as its text is: no namespace or kind name is a prefix of
/// another, so comparing the parts in turn orders the ids as their
/// strings did, which sorted lists of them kept.
impl Ord for MediaId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.namespace.as_str(),
            self.kind.as_str(),
            self.key.as_str(),
        )
            .cmp(&(
                other.namespace.as_str(),
                other.kind.as_str(),
                other.key.as_str(),
            ))
    }
}

impl PartialOrd for MediaId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for MediaId {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, IdError> {
        let mut parts = s.splitn(3, ':');
        let namespace = parts.next().unwrap_or_default().parse()?;
        let kind = parts.next().unwrap_or_default().parse()?;
        let key = key(s, parts.next())?;
        Ok(Self {
            namespace,
            kind,
            key,
        })
    }
}

/// Defines an ID made of a namespace and a key: `<namespace>:<key>`.
/// Ordered by namespace, in [`Namespace`]'s
/// order, then key, as it always was; [`MediaId`] alone is ordered as its
/// text is, because it took the place of text in lists kept sorted.
macro_rules! namespaced_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name {
            namespace: Namespace,
            key: String,
        }

        impl $name {
            /// Build an ID. The server does this; clients only receive them.
            pub fn new(namespace: Namespace, key: impl Into<String>) -> Result<Self, IdError> {
                let key = key.into();
                if key.is_empty() {
                    return Err(IdError::MissingKey(format!("{}:", namespace.as_str())));
                }
                Ok(Self { namespace, key })
            }

            /// For the server: which catalog resolves this ID.
            pub fn namespace(&self) -> Namespace {
                self.namespace
            }

            /// For the server: the catalog's own key.
            pub fn key(&self) -> &str {
                &self.key
            }

            /// `remote`, of the server whose server id is `origin`, as
            /// this server names it: `fed:<origin>:<remote>`.
            pub fn federated(origin: &ServerId, remote: &$name) -> Self {
                Self {
                    namespace: Namespace::Federated,
                    key: format!("{origin}:{remote}"),
                }
            }

            /// For a federated id: the origin's server id, and the id the
            /// origin knows it by. `None` for any other id, or one that
            /// does not read as one.
            pub fn remote(&self) -> Option<(ServerId, $name)> {
                if self.namespace != Namespace::Federated {
                    return None;
                }
                let (origin, rest) = split_origin(&self.key)?;
                Some((origin, rest.parse().ok()?))
            }

            /// The server id of the paired server a federated id is
            /// on; `None` for this server's own, as `remote` reads it.
            pub fn origin(&self) -> Option<ServerId> {
                self.remote().map(|(origin, _)| origin)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}:{}", self.namespace.as_str(), self.key)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, IdError> {
                let mut parts = s.splitn(2, ':');
                let namespace = parts.next().unwrap_or_default().parse()?;
                let key = key(s, parts.next())?;
                Ok(Self { namespace, key })
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(s: String) -> Result<Self, IdError> {
                s.parse()
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.to_string()
            }
        }
    };
}

namespaced_id!(
    /// A library (a Plex library section today): `<namespace>:<key>`.
    LibraryId
);

namespaced_id!(
    /// A piece of artwork, fetched through the client protocol, never from
    /// Plex directly: `<namespace>:<key>`.
    ArtworkId
);

namespaced_id!(
    /// A person a search found, whose items can be listed:
    /// `<namespace>:<key>`.
    PersonId
);

impl LibraryId {
    /// The meta library of `kind` (P9-12): `meta:movies`, `meta:shows` or
    /// `meta:music`.
    pub fn meta(kind: LibraryKind) -> Self {
        let key = match kind {
            LibraryKind::Movies => "movies",
            LibraryKind::Shows => "shows",
            LibraryKind::Music => "music",
        };
        Self {
            namespace: Namespace::Meta,
            key: key.to_owned(),
        }
    }

    /// The kind of meta library this id names; `None` for a source's id,
    /// a paired server's, or a `meta:` key that names none of the three.
    pub fn meta_kind(&self) -> Option<LibraryKind> {
        if self.namespace != Namespace::Meta {
            return None;
        }
        match self.key.as_str() {
            "movies" => Some(LibraryKind::Movies),
            "shows" => Some(LibraryKind::Shows),
            "music" => Some(LibraryKind::Music),
            _ => None,
        }
    }
}

impl TryFrom<String> for MediaId {
    type Error = IdError;

    fn try_from(s: String) -> Result<Self, IdError> {
        s.parse()
    }
}

impl From<MediaId> for String {
    fn from(id: MediaId) -> String {
        id.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> ServerId {
        ServerId::parse(ORIGIN).unwrap()
    }

    #[test]
    fn a_paired_servers_library_names_its_origin() {
        let own: LibraryId = "plex:1".parse().unwrap();
        let fed = LibraryId::federated(&origin(), &own);
        assert_eq!(fed.to_string(), "fed:mzxw6ytbojtg633c:plex:1");
        assert_eq!(fed.origin(), Some(origin()));
        assert_eq!(own.origin(), None);
    }

    #[test]
    fn a_paired_servers_item_names_its_origin_and_kind() {
        let own: MediaId = "plex:episode:7".parse().unwrap();
        let fed = MediaId::federated(&origin(), &own);
        assert_eq!(
            (fed.origin(), fed.kind()),
            (Some(origin()), MediaKind::Episode)
        );
        assert_eq!(own.origin(), None);
    }

    #[test]
    fn a_media_id_prints_as_namespace_kind_key() {
        let id = MediaId::new(Namespace::Plex, MediaKind::Movie, "12345").unwrap();
        assert_eq!(id.to_string(), "plex:movie:12345");
    }

    #[test]
    fn a_media_id_survives_a_round_trip_through_its_string() {
        let id: MediaId = "plex:episode:98321".parse().unwrap();
        assert_eq!(id.to_string().parse::<MediaId>().unwrap(), id);
    }

    /// Ids sort as their text does, which the lists of them kept as
    /// strings sorted by.
    #[test]
    fn media_ids_sort_as_their_text() {
        let texts = [
            "plex:movie:12",
            "plex:movie:1",
            "fed:movie:mzxw6ytbojtg633c:plex:1",
            "plex:episode:9",
            "plex:movie:1:2",
            "plex:movie:1-2",
            "plex:show:3",
            "plex:season:3",
            "fed:album:mzxw6ytbojtg633c:plex:1",
        ];
        let mut ids: Vec<MediaId> = texts.iter().map(|t| t.parse().unwrap()).collect();
        ids.sort();
        let mut sorted = texts.to_vec();
        sorted.sort_unstable();
        assert_eq!(
            ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            sorted
        );
    }

    #[test]
    fn a_media_id_on_the_wire_is_a_plain_string() {
        let id = MediaId::new(Namespace::Plex, MediaKind::Track, "7").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), r#""plex:track:7""#);
    }

    #[test]
    fn a_key_may_contain_colons() {
        let id: MediaId = "plex:movie:a:b".parse().unwrap();
        assert_eq!(id.key(), "a:b");
    }

    #[test]
    fn an_unknown_namespace_is_rejected() {
        assert_eq!(
            "nope:movie:1".parse::<MediaId>(),
            Err(IdError::UnknownNamespace("nope".into()))
        );
    }

    #[test]
    fn an_unknown_kind_is_rejected() {
        assert_eq!(
            "plex:photo:1".parse::<MediaId>(),
            Err(IdError::UnknownKind("photo".into()))
        );
    }

    #[test]
    fn an_empty_key_is_rejected() {
        assert_eq!(
            "plex:movie:".parse::<MediaId>(),
            Err(IdError::MissingKey("plex:movie:".into()))
        );
        assert!(MediaId::new(Namespace::Plex, MediaKind::Movie, "").is_err());
    }

    #[test]
    fn a_missing_key_is_rejected() {
        assert!("plex:movie".parse::<MediaId>().is_err());
    }

    #[test]
    fn deserializing_a_bad_media_id_fails() {
        assert!(serde_json::from_str::<MediaId>(r#""nope:movie:1""#).is_err());
    }

    #[test]
    fn a_library_id_round_trips_through_its_string() {
        let id = LibraryId::new(Namespace::Plex, "3").unwrap();
        assert_eq!(id.to_string(), "plex:3");
        assert_eq!("plex:3".parse::<LibraryId>().unwrap(), id);
    }

    #[test]
    fn an_artwork_id_keeps_a_path_like_key() {
        let id: ArtworkId = "plex:/library/metadata/123/thumb/1699".parse().unwrap();
        assert_eq!(id.key(), "/library/metadata/123/thumb/1699");
    }

    #[test]
    fn a_preview_sheet_s_id_is_in_a_namespace_of_its_own() {
        let id: ArtworkId = "preview:0f3a/2".parse().unwrap();
        assert_eq!(id.namespace(), Namespace::Preview);
        assert_eq!(id.key(), "0f3a/2");
        assert_eq!(id.to_string(), "preview:0f3a/2");
    }

    #[test]
    fn a_stored_image_s_id_is_in_a_namespace_of_its_own() {
        let id: ArtworkId = "image:playlist/0f3a".parse().unwrap();
        assert_eq!(id.namespace(), Namespace::Image);
        assert_eq!(id.key(), "playlist/0f3a");
        assert_eq!(id.to_string(), "image:playlist/0f3a");
    }

    const ORIGIN: &str = "mzxw6ytbojtg633c";

    /// P8-02: a paired server's item names its origin and the origin's
    /// id, reads back with the parser every id reads with, and says what
    /// it is of.
    #[test]
    fn a_federated_id_round_trips_and_names_its_origin() {
        let remote: MediaId = "plex:episode:cabin:12".parse().unwrap();
        let id = MediaId::federated(&origin(), &remote);
        assert_eq!(id.to_string(), "fed:episode:mzxw6ytbojtg633c:plex:cabin:12");
        assert_eq!(id.namespace(), Namespace::Federated);
        assert_eq!(id.kind(), MediaKind::Episode);
        let read: MediaId = id.to_string().parse().unwrap();
        assert_eq!(read, id);
        assert_eq!(read.remote(), Some((origin(), remote)));
        assert_eq!(
            serde_json::from_str::<MediaId>(&serde_json::to_string(&id).unwrap()).unwrap(),
            id
        );

        let library = LibraryId::federated(&origin(), &"plex:2".parse().unwrap());
        assert_eq!(library.to_string(), "fed:mzxw6ytbojtg633c:plex:2");
        assert_eq!(
            library.to_string().parse::<LibraryId>().unwrap().remote(),
            Some((origin(), "plex:2".parse().unwrap()))
        );
        let art: ArtworkId = "plex:/library/metadata/1/thumb/2".parse().unwrap();
        let ours = ArtworkId::federated(&origin(), &art);
        assert_eq!(
            ours.to_string(),
            "fed:mzxw6ytbojtg633c:plex:/library/metadata/1/thumb/2"
        );
        assert_eq!(ours.remote(), Some((origin(), art)));
    }

    /// The origin is a [`ServerId`] now, and the text is what it was: each
    /// federated id written as the text the `&str` origin wrote, and that
    /// text read back to the same origin and remote id.
    #[test]
    fn a_federated_id_s_text_is_what_it_was() {
        for (remote, text) in [
            ("plex:movie:12345", "fed:movie:mzxw6ytbojtg633c:plex:12345"),
            ("plex:show:7", "fed:show:mzxw6ytbojtg633c:plex:7"),
            ("plex:season:8", "fed:season:mzxw6ytbojtg633c:plex:8"),
            ("plex:episode:a:b", "fed:episode:mzxw6ytbojtg633c:plex:a:b"),
            ("plex:artist:1", "fed:artist:mzxw6ytbojtg633c:plex:1"),
            ("plex:album:2", "fed:album:mzxw6ytbojtg633c:plex:2"),
            ("plex:track:3", "fed:track:mzxw6ytbojtg633c:plex:3"),
        ] {
            let remote: MediaId = remote.parse().unwrap();
            let id = MediaId::federated(&origin(), &remote);
            assert_eq!(id.to_string(), text);
            assert_eq!(serde_json::to_string(&id).unwrap(), format!("{text:?}"));
            let read: MediaId = text.parse().unwrap();
            assert_eq!(read, id);
            assert_eq!(read.remote(), Some((origin(), remote)));
        }
        for (remote, text) in [
            ("plex:2", "fed:mzxw6ytbojtg633c:plex:2"),
            ("meta:movies", "fed:mzxw6ytbojtg633c:meta:movies"),
        ] {
            let remote: LibraryId = remote.parse().unwrap();
            let id = LibraryId::federated(&origin(), &remote);
            assert_eq!(id.to_string(), text);
            assert_eq!(
                text.parse::<LibraryId>().unwrap().remote(),
                Some((origin(), remote))
            );
        }
        let art: ArtworkId = "image:playlist/0f3a".parse().unwrap();
        let text = "fed:mzxw6ytbojtg633c:image:playlist/0f3a";
        assert_eq!(ArtworkId::federated(&origin(), &art).to_string(), text);
        assert_eq!(
            text.parse::<ArtworkId>().unwrap().remote(),
            Some((origin(), art))
        );
    }

    /// The namespaces there were read and print as they did, and are not
    /// federated.
    #[test]
    fn the_namespaces_there_were_are_unchanged() {
        for text in [
            "plex:movie:12345",
            "plex:episode:cabin:12",
            "plex:movie:a:b",
        ] {
            let id: MediaId = text.parse().unwrap();
            assert_eq!(id.to_string(), text);
            assert_eq!(id.remote(), None);
        }
        for text in ["plex:3", "preview:0f3a/2", "image:playlist/0f3a"] {
            let id: ArtworkId = text.parse().unwrap();
            assert_eq!(id.to_string(), text);
            assert_eq!(id.remote(), None);
        }
    }

    /// A federated id reads as one only with a server id for its origin
    /// and an id the origin reads: anything else is read, as text, but
    /// names no paired server's item.
    #[test]
    fn a_federated_id_needs_a_server_id_and_an_id_the_origin_reads() {
        for text in [
            "fed:movie:mzxw",
            "fed:movie:mzxw:nope:1",
            "fed:movie::plex:1",
            "fed:movie:mzxw6ytbojtg633c:nope:1",
            "fed:movie:sa:plex:1",
            "fed:movie:MZXW6YTBOJTG633C:plex:1",
        ] {
            let id: MediaId = text.parse().unwrap();
            assert_eq!(id.remote(), None, "{text}");
        }
    }

    /// P9-12: each meta library's id names its kind, and reads back.
    #[test]
    fn a_meta_library_s_id_names_its_kind() {
        for (kind, text) in [
            (LibraryKind::Movies, "meta:movies"),
            (LibraryKind::Shows, "meta:shows"),
            (LibraryKind::Music, "meta:music"),
        ] {
            let id = LibraryId::meta(kind);
            assert_eq!(id.to_string(), text);
            let read: LibraryId = text.parse().unwrap();
            assert_eq!(read, id);
            assert_eq!(read.namespace(), Namespace::Meta);
            assert_eq!(read.meta_kind(), Some(kind));
            assert_eq!(read.remote(), None);
        }
    }

    /// A source's id, and a `meta:` key that is none of the three, name
    /// no meta library.
    #[test]
    fn only_the_three_meta_ids_name_a_kind() {
        for text in [
            "plex:2",
            "plex:cabin:3",
            "meta:anime",
            "fed:mzxw6ytbojtg633c:plex:2",
        ] {
            let id: LibraryId = text.parse().unwrap();
            assert_eq!(id.meta_kind(), None, "{text}");
        }
    }

    #[test]
    fn an_artwork_id_without_a_key_is_rejected() {
        assert!("plex:".parse::<ArtworkId>().is_err());
        assert!("plex".parse::<ArtworkId>().is_err());
    }
}
