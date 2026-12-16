//! The items work done ahead is for, in order: previews' made ahead
//! (`spoolframe_server::previews::ahead`) and the walk of [`super::AheadWalk`] ask
//! the catalog for them alike.

use std::collections::HashSet;

use async_trait::async_trait;
use spoolframe_catalog::{Browse, Catalog, CatalogError, Inspect, Page};
use spoolframe_types::{Item, LibraryId, LibraryKind, MediaId, MediaKind};

/// The target of the lines `previews::ahead` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const PREVIEWS_TARGET: &str = "spoolframe_server::previews::ahead";

/// How many newest and in-progress items are queued first.
pub const FIRST: u32 = 100;
/// Items asked for per page of a library.
const PAGE: u32 = 200;

/// A catalog that lists a library's episodes in pages, as one listing,
/// without asking for each show and each season: a TV library of 300
/// shows is a few pages, not some 2000 item fetches (review 2026-10-11
/// M12).
#[async_trait]
pub trait LibraryEpisodes: Send + Sync {
    /// One page of `library`'s episodes: their ids, and how many it has.
    async fn episodes(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(Vec<MediaId>, u32), CatalogError>;
}

#[async_trait]
impl LibraryEpisodes for crate::catalog::LiveCatalog {
    async fn episodes(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(Vec<MediaId>, u32), CatalogError> {
        let Some(composite) = self.composite() else {
            return Err(CatalogError::NotSetUp);
        };
        let rows = composite
            .browse(
                library,
                &Browse {
                    kinds: vec![MediaKind::Episode],
                    text: None,
                    filter: None,
                    page,
                },
            )
            .await?;
        let ids = rows
            .rows
            .into_iter()
            .filter(|r| matches!(r.item, Item::Episode(_)))
            .map(|r| r.item.id().clone())
            .collect();
        Ok((ids, rows.total))
    }
}

/// The items to make previews for, in order, each once: `in_progress`,
/// then the catalog's newest, then (with `everything`) every movie and
/// episode of every library. A TV library's episodes come from
/// `episodes` in pages where there is one, else show by show.
pub async fn candidates(
    catalog: &dyn Catalog,
    episodes: Option<&dyn LibraryEpisodes>,
    in_progress: Vec<MediaId>,
    everything: bool,
) -> Vec<MediaId> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add = |id: MediaId| {
        if seen.insert(id.clone()) {
            out.push(id);
        }
    };
    for id in in_progress {
        add(id);
    }
    match catalog.recently_added(FIRST).await {
        Ok(items) => items.into_iter().for_each(|i| add(i.id().clone())),
        Err(e) => {
            tracing::debug!(target: PREVIEWS_TARGET, error = %e, "no newest items for previews")
        }
    }
    if !everything {
        return out;
    }
    let libraries = match catalog.libraries().await {
        Ok(libraries) => libraries,
        Err(e) => {
            tracing::debug!(target: PREVIEWS_TARGET, error = %e, "no libraries for previews");
            return out;
        }
    };
    for library in libraries {
        if let (Some(episodes), LibraryKind::Shows) = (episodes, library.kind) {
            let mut offset = 0;
            loop {
                let page = Page {
                    offset,
                    limit: PAGE,
                };
                match episodes.episodes(&library.id, page).await {
                    Ok((ids, total)) => {
                        let got = ids.len() as u32;
                        ids.into_iter().for_each(&mut add);
                        offset += got;
                        if got == 0 || offset >= total {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::debug!(target: PREVIEWS_TARGET, library = %library.id, error = %e, "a library's episodes are not listed for previews");
                        break;
                    }
                }
            }
            continue;
        }
        let mut offset = 0;
        loop {
            let page = match catalog
                .items(
                    &library.id,
                    Page {
                        offset,
                        limit: PAGE,
                    },
                )
                .await
            {
                Ok(page) => page,
                Err(e) => {
                    tracing::debug!(target: PREVIEWS_TARGET, library = %library.id, error = %e, "a library is not walked for previews");
                    break;
                }
            };
            let got = page.items.len() as u32;
            for item in page.items {
                match item {
                    Item::Movie(_) | Item::Episode(_) => add(item.id().clone()),
                    Item::Show(show) => {
                        for episode in show_episodes(catalog, &show.id).await {
                            add(episode);
                        }
                    }
                    // Music has no pictures to preview.
                    _ => {}
                }
            }
            offset += got;
            if got == 0 || offset >= page.total {
                break;
            }
        }
    }
    out
}

/// A show's episodes, season by season.
async fn show_episodes(catalog: &dyn Catalog, show: &MediaId) -> Vec<MediaId> {
    let Ok(show) = catalog.item(show).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for season in show.children {
        if let Ok(season) = catalog.item(season.id()).await {
            out.extend(
                season
                    .children
                    .into_iter()
                    .filter(|e| matches!(e, Item::Episode(_)))
                    .map(|e| e.id().clone()),
            );
        }
    }
    out
}
