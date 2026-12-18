//! The watch state of the account the PMS serves this catalog as (PX-04).
//!
//! Without a token, a LAN client of a PMS that allows it acts as the
//! server's owner; with one, as the token's account. Either way it is one
//! account. Plex only lists what that account has watched or started, so
//! reading it needs no scan of the whole library. Each user's own account
//! is a catalog with that account's token ([`PlexCatalog::with_token`],
//! P3-12).

use std::collections::HashSet;

use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_types::{LibraryKind, MediaId, MediaKind};

use crate::convert;
use crate::wire::Metadata;
use crate::{Call, PlexCatalog, plex_key};

/// How many items one listing call asks for.
const PAGE: u32 = 500;

/// What Plex's library plugin is called in its watch-state endpoints.
const IDENTIFIER: &str = "com.plexapp.plugins.library";

/// One movie or episode the account has watched or started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlexWatch {
    /// `plex:movie:…` or `plex:episode:…`.
    pub id: MediaId,
    /// An episode's show.
    pub show: Option<MediaId>,
    /// Watched to the end at least once.
    pub watched: bool,
    /// Where it stopped, when it is in progress.
    pub position_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    /// When it was last viewed, Unix seconds.
    pub last_viewed_at: Option<i64>,
    /// Plex's guid and the agents' ids, as the catalog reports them.
    pub external_ids: Vec<spoolframe_types::ExternalId>,
    /// For people: `Banshee S3E8 All the Wisdom I Got Left`, `Mutiny`.
    pub title: String,
    /// The key of the library section it is in: what says which way it
    /// syncs (P3-12).
    pub section: String,
}

impl PlexCatalog {
    /// Every movie and episode the account has watched or has in
    /// progress, in the movie and show sections with these keys, or with
    /// `None` in every one, served or not: which ones sync is the caller's
    /// to say (P3-12).
    pub async fn watch_states(
        &self,
        sections: Option<&HashSet<String>>,
    ) -> Result<Vec<PlexWatch>, CatalogError> {
        let mut found: Vec<PlexWatch> = Vec::new();
        for library in self.unrestricted().libraries().await? {
            let (kind, plex_type) = match library.kind {
                LibraryKind::Movies => (MediaKind::Movie, "1"),
                LibraryKind::Shows => (MediaKind::Episode, "4"),
                _ => continue,
            };
            let section = plex_key(library.id.namespace(), library.id.key(), &library.id)?;
            if sections.is_some_and(|wanted| !wanted.contains(section)) {
                continue;
            }
            for filter in [("unwatched", "0"), ("inProgress", "1")] {
                for m in self.listing(section, plex_type, filter).await? {
                    let watch = self.watch(kind, section, &m)?;
                    // A rewatch in progress is in both lists.
                    match found.iter_mut().find(|w| w.id == watch.id) {
                        Some(seen) => {
                            seen.watched |= watch.watched;
                            seen.position_ms = seen.position_ms.or(watch.position_ms);
                        }
                        None => found.push(watch),
                    }
                }
            }
        }
        Ok(found)
    }

    /// One filtered listing of a section, page by page, and whole
    /// ([`PlexCatalog::walk_pages`]): the sync takes an item it leaves out as
    /// marked unwatched.
    async fn listing(
        &self,
        section: &str,
        plex_type: &str,
        filter: (&str, &str),
    ) -> Result<Vec<Metadata>, CatalogError> {
        let asked = [("includeGuids", "1"), filter];
        self.walk_pages(section, plex_type, &asked, true).await
    }

    /// A section's items of `plex_type` (`10`: tracks) that pass
    /// `filters`, page by page.
    pub(crate) async fn listed(
        &self,
        section: &str,
        plex_type: &str,
        filters: &[(&str, &str)],
    ) -> Result<Vec<Metadata>, CatalogError> {
        let asked = [&[("includeGuids", "1")], filters].concat();
        self.walked(section, plex_type, &asked).await
    }

    /// A section's items of `plex_type`, page by page, with `query` asked
    /// of each page.
    pub(crate) async fn walked(
        &self,
        section: &str,
        plex_type: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<Metadata>, CatalogError> {
        self.walk_pages(section, plex_type, query, false).await
    }

    /// [`PlexCatalog::walked`]. When the listing must be `whole`, one that
    /// ends short of the total Plex gave, or whose total changes between
    /// pages (offset paging may then have skipped an item), is an error.
    async fn walk_pages(
        &self,
        section: &str,
        plex_type: &str,
        query: &[(&str, &str)],
        whole: bool,
    ) -> Result<Vec<Metadata>, CatalogError> {
        let mut all = Vec::new();
        let mut first_total: Option<Option<u32>> = None;
        let not_whole = |message: String| CatalogError::Backend {
            url: self.base.clone(),
            call: format!("GET /library/sections/{section}/all"),
            item: None,
            message,
        };
        loop {
            let mut call = Call::get(format!("/library/sections/{section}/all"));
            call.query = vec![("type", plex_type)];
            call.query.extend_from_slice(query);
            call.headers = vec![
                ("X-Plex-Container-Start", all.len().to_string()),
                ("X-Plex-Container-Size", PAGE.to_string()),
            ];
            let container = self.fetch(&call).await?;
            let first = *first_total.get_or_insert(container.total_size);
            if whole && container.total_size != first {
                return Err(not_whole(format!(
                    "the listing changed while it was read (total {first:?}, then {:?})",
                    container.total_size
                )));
            }
            let got = container.metadata.len();
            all.extend(container.metadata);
            match container.total_size.map(|t| t as usize) {
                Some(total) if all.len() >= total => return Ok(all),
                Some(total) if got < PAGE as usize && whole => {
                    return Err(not_whole(format!(
                        "the listing ended at {} of {total} items",
                        all.len()
                    )));
                }
                _ if got < PAGE as usize => return Ok(all),
                _ => {}
            }
        }
    }

    fn watch(
        &self,
        kind: MediaKind,
        section: &str,
        m: &Metadata,
    ) -> Result<PlexWatch, CatalogError> {
        let id = |kind, key: &str| {
            convert::media_id(kind, key).map_err(|e| CatalogError::Backend {
                url: self.base.clone(),
                call: "list watch state".into(),
                item: Some(format!("ratingKey {key}")),
                message: e.message,
            })
        };
        Ok(PlexWatch {
            id: id(kind, &m.rating_key)?,
            show: match (kind, &m.grandparent_rating_key) {
                (MediaKind::Episode, Some(show)) => Some(id(MediaKind::Show, show)?),
                _ => None,
            },
            watched: m.view_count.unwrap_or(0) > 0,
            position_ms: m.view_offset.filter(|&o| o > 0),
            duration_ms: m.duration,
            last_viewed_at: m.last_viewed_at,
            external_ids: convert::external_ids(m),
            title: match (&m.grandparent_title, m.parent_index, m.index) {
                (Some(show), Some(season), Some(episode)) => {
                    format!("{show} S{season}E{episode} {}", m.title)
                }
                _ => m.title.clone(),
            },
            section: section.to_owned(),
        })
    }

    /// `id` as the account has it now, read by its key: its ids, and
    /// whether it is watched or started, as a listing would give them.
    /// `NotFound` when the key is gone, or is an item of another kind's
    /// now (Plex's keys are one sequence for all kinds).
    pub async fn watch_state(&self, id: &MediaId) -> Result<PlexWatch, CatalogError> {
        let key = plex_key(id.namespace(), id.key(), id)?;
        let call = Call::get(format!("/library/metadata/{key}"))
            .about(id)
            .named(crate::Called::ExternalIds);
        let container = self.fetch(&call).await?;
        let Some(m) = container.metadata.first() else {
            return Err(CatalogError::NotFound(id.to_string()));
        };
        if convert::media_kind(&m.kind) != Some(id.kind()) {
            return Err(CatalogError::NotFound(id.to_string()));
        }
        let section = container
            .section_of(m)
            .map(|s| s.0.clone())
            .unwrap_or_default();
        self.watch(id.kind(), &section, m)
    }

    /// Mark `id` watched or unwatched for the account.
    pub async fn set_watched(&self, id: &MediaId, watched: bool) -> Result<(), CatalogError> {
        let key = plex_key(id.namespace(), id.key(), id)?;
        let path = if watched {
            "/:/scrobble"
        } else {
            "/:/unscrobble"
        };
        let mut call = Call::get(path).about(id);
        call.query = vec![("identifier", IDENTIFIER), ("key", key)];
        self.get_bytes(&call, "application/json", crate::MAX_JSON_BYTES)
            .await?;
        Ok(())
    }

    /// Set where the account stopped in `id`.
    pub async fn set_position(&self, id: &MediaId, position_ms: u64) -> Result<(), CatalogError> {
        let key = plex_key(id.namespace(), id.key(), id)?;
        let time = position_ms.to_string();
        let mut call = Call::get("/:/progress").about(id);
        call.query = vec![
            ("identifier", IDENTIFIER),
            ("key", key),
            ("time", &time),
            ("state", "stopped"),
        ];
        self.get_bytes(&call, "application/json", crate::MAX_JSON_BYTES)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn films(from: usize, n: usize) -> Vec<serde_json::Value> {
        (from..from + n)
            .map(|k| serde_json::json!({ "ratingKey": k.to_string(), "type": "movie", "title": "Film" }))
            .collect()
    }

    async fn page(pms: &MockServer, start: usize, total: usize, metadata: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/library/sections/1/all"))
            .and(header("X-Plex-Container-Start", start.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "MediaContainer": { "totalSize": total, "Metadata": metadata }
            })))
            .mount(pms)
            .await;
    }

    /// A page shorter than the listing's total says more remain: the
    /// listing is not whole, and taken as whole it would make the sync
    /// clear every item it left out.
    #[tokio::test]
    async fn a_listing_shorter_than_its_total_is_an_error() {
        let pms = MockServer::start().await;
        page(&pms, 0, 5, films(1, 3)).await;
        let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
        assert!(plex.listing("1", "1", ("unwatched", "0")).await.is_err());
    }

    /// The listing changed between pages (its total moved): offset paging
    /// may have skipped an item, so it is an error, not a listing.
    #[tokio::test]
    async fn a_listing_whose_total_moves_between_pages_is_an_error() {
        let pms = MockServer::start().await;
        page(&pms, 0, 501, films(1, 500)).await;
        page(&pms, 500, 500, Vec::new()).await;
        let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
        assert!(plex.listing("1", "1", ("unwatched", "0")).await.is_err());
    }

    #[tokio::test]
    async fn a_whole_watch_listing_is_read_page_by_page() {
        let pms = MockServer::start().await;
        page(&pms, 0, 502, films(1, 500)).await;
        page(&pms, 500, 502, films(501, 2)).await;
        let plex = PlexCatalog::new(pms.uri().parse().unwrap(), None).unwrap();
        assert_eq!(
            plex.listing("1", "1", ("unwatched", "0"))
                .await
                .unwrap()
                .len(),
            502
        );
    }
}
