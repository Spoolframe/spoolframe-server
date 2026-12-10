//! Meta libraries (P9-12, `spoolframe:meta-libraries`).
//!
//! A server lists three libraries, Movies, Shows and Music
//! (`meta:movies`, `meta:shows`, `meta:music`), to a client that named
//! the feature. Each one is made of sources: libraries of the server's
//! Plex servers, each with the id an older client knows it by
//! (`plex:2`). A meta library lists only the sources the person may see
//! ([`spoolframe_types::Library::sources`]), and its items are theirs
//! merged: in title order, each total the sum of the sources'.
//!
//! A client that did not name the feature gets the sources as libraries,
//! as before, only those it may see; a `meta:` id from it is `NotFound`
//! ([`names_meta`]). A paired server's libraries are still their own
//! rows in `libraries`, one per server.
//!
//! `ItemFilter.sources` keeps a meta library's items from any of the
//! sources it names, OR'd as genres are. With `federation` named too,
//! `ItemFilter.scope` ([`spoolframe_types::MetaScope`]) takes in the
//! paired servers' libraries of its kind: `Home` (or `None`) is this
//! server's own sources, `Federated` the paired servers' only, `All`
//! both. A request whose filter names `sources` or `scope` needs the
//! feature, as a `meta:` id does.

use spoolframe_types::{LibraryId, Namespace};

use crate::Request;

/// Whether `request` names a meta library in one of its library ids:
/// what a server refuses from a client that did not name the feature,
/// at one boundary. Only fields typed as a library id count (review of
/// P9-12), so text that only reads like one, a search for
/// "meta:movies", is not refused. A request that comes to carry a
/// library id names it here.
pub fn names_meta(request: &Request) -> bool {
    let meta = |id: &LibraryId| id.namespace() == Namespace::Meta;
    match request {
        Request::Items {
            library, filter, ..
        } => {
            meta(library)
                || filter
                    .as_ref()
                    .is_some_and(|f| !f.sources.is_empty() || f.scope.is_some())
        }
        Request::ItemFilterValues { library, scope } => meta(library) || scope.is_some(),
        Request::Search(search) => search.library.as_ref().is_some_and(meta),
        Request::ShareLibraries(share) => share.libraries.iter().any(meta),
        Request::FlushCatalog {
            target: crate::FlushTarget::Library { id },
        } => meta(id),
        _ => false,
    }
}

/// Whether `text` is a meta library's id.
pub fn meta_id(text: &str) -> bool {
    text.starts_with("meta:")
        && text
            .parse::<LibraryId>()
            .is_ok_and(|id| id.namespace() == Namespace::Meta)
}

#[cfg(test)]
mod tests {
    use spoolframe_types::LibraryKind;

    use super::*;
    use crate::Request;

    #[test]
    fn a_request_for_a_meta_library_names_one() {
        let request = Request::Items {
            library: LibraryId::meta(LibraryKind::Movies),
            offset: 0,
            limit: 10,
            sort: None,
            filter: None,
        };
        assert!(names_meta(&request));
    }

    /// A Source filter is a meta library's, whatever library it names.
    #[test]
    fn a_source_filter_names_one() {
        let request = Request::Items {
            library: "plex:2".parse().unwrap(),
            offset: 0,
            limit: 10,
            sort: None,
            filter: Some(spoolframe_types::ItemFilter {
                sources: vec!["plex:2".parse().unwrap()],
                ..Default::default()
            }),
        };
        assert!(names_meta(&request));
    }

    #[test]
    fn a_request_for_a_source_names_none() {
        let request = Request::Items {
            library: "plex:2".parse().unwrap(),
            offset: 0,
            limit: 10,
            sort: None,
            filter: None,
        };
        assert!(!names_meta(&request));
        assert!(!names_meta(&Request::Libraries));
    }

    /// Review of P9-12: an older client searching for the text
    /// "meta:movies" is not refused; one searching within a meta library
    /// is.
    #[test]
    fn only_a_library_id_names_a_meta_library() {
        let search = |text: &str, library: Option<LibraryId>| {
            Request::Search(crate::search::SearchRequest {
                query: text.to_owned(),
                limit: 10,
                scope: spoolframe_types::SearchScope::All,
                kind: None,
                library,
            })
        };
        assert!(!names_meta(&search("meta:movies", None)));
        assert!(names_meta(&search(
            "alien",
            Some(LibraryId::meta(LibraryKind::Movies))
        )));
    }

    #[test]
    fn only_a_meta_namespace_is_a_meta_id() {
        assert!(meta_id("meta:shows"));
        assert!(!meta_id("metadata"));
        assert!(!meta_id("plex:meta:1"));
        assert!(!meta_id("meta:"));
    }

    /// A page that left a source out names it, with its server; a page
    /// that left none out says nothing, so an older client reads it as
    /// ever.
    #[test]
    fn an_offline_source_is_named_on_its_page() {
        let kids = spoolframe_types::LibrarySource {
            id: "plex:cabin:2".parse().unwrap(),
            title: "Kids".into(),
            server: "Cabin".into(),
        };
        let page = crate::Reply::Items {
            items: Vec::new(),
            total: 0,
            unavailable: Vec::new(),
            unavailable_sources: vec![kids.clone()],
        };
        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(
            json["unavailable_sources"],
            serde_json::json!([{"id": "plex:cabin:2", "title": "Kids", "server": "Cabin"}])
        );
        let read: crate::Reply = serde_json::from_value(json).unwrap();
        assert_eq!(read, page);
    }
}
