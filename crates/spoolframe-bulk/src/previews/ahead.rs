//! Previews made ahead of any play (`previews.when = "ahead"`): what is
//! being watched first, then what is newest, then everything else, while
//! the cache has room ([`super::cache::Cache::has_room`]).
//!
//! There is no scan of the files: the catalog is asked. The newest items
//! and those in progress are looked at every [`NEWEST_EVERY`], so a film
//! added to Plex has its previews soon after; every library is walked at
//! start, when `ahead` is turned on, and every [`ALL_EVERY`].

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use spoolframe_catalog::Catalog;

use super::{Previews, When};
use crate::store::Store;

/// How often the newest and in-progress items are queued.
pub const NEWEST_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often every library is walked.
pub const ALL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How often the sweep looks at whether one is due.
const TICK: Duration = Duration::from_secs(30);

use crate::ahead::FIRST;
use crate::ahead::{LibraryEpisodes, candidates};

/// Queue previews ahead, as the sweeps fall due, for as long as
/// `previews` exist and are not stopped.
pub fn spawn(
    previews: &Arc<Previews>,
    catalog: Arc<dyn Catalog>,
    episodes: Option<Arc<dyn LibraryEpisodes>>,
    store: Store,
) {
    let previews = Arc::downgrade(previews);
    tokio::spawn(crate::catalog::scope::whole(
        "previews made ahead sweep every library",
        async move { sweep_loop(previews, catalog, episodes, store).await },
    ));
}

async fn sweep_loop(
    previews: Weak<Previews>,
    catalog: Arc<dyn Catalog>,
    episodes: Option<Arc<dyn LibraryEpisodes>>,
    store: Store,
) {
    let mut last_all: Option<Instant> = None;
    let mut last_newest: Option<Instant> = None;
    let mut was_ahead = false;
    loop {
        let Some(now) = previews.upgrade() else {
            return;
        };
        if now.stopped() {
            return;
        }
        let ahead = now.settings().when == When::Ahead;
        // Turned on: everything, at once.
        if ahead && !was_ahead {
            last_all = None;
        }
        was_ahead = ahead;
        let everything = last_all.is_none_or(|t| t.elapsed() >= ALL_EVERY);
        let newest = last_newest.is_none_or(|t| t.elapsed() >= NEWEST_EVERY);
        // Nothing made ahead fits a full cache: the walk of every item
        // would only ask Plex where each file is to make none.
        let everything = everything && now.cache.has_room();
        if ahead && (everything || newest) {
            let in_progress = match store.in_progress_anyone(FIRST).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot read what is in progress");
                    Vec::new()
                }
            };
            let ids = candidates(
                catalog.as_ref(),
                episodes.as_deref(),
                in_progress,
                everything,
            )
            .await;
            tracing::debug!(items = ids.len(), everything, "previews queued ahead");
            now.ahead(ids);
            last_newest = Some(Instant::now());
            if everything {
                last_all = Some(Instant::now());
            }
        }
        drop(now);
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;
    use spoolframe_catalog::{
        CatalogError, Found, Image, ItemPage, ItemWithChildren, Page, SearchQuery,
    };
    use spoolframe_types::{
        Artist, ArtworkId, Episode, Item, Library, LibraryId, LibraryKind, MediaId, MediaKind,
        Movie, Namespace, PersonId, PlaybackState, Season, Show,
    };

    use super::*;

    fn id(kind: MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    fn movie(key: &str) -> Item {
        Item::Movie(Movie {
            merge: Default::default(),
            id: id(MediaKind::Movie, key),
            title: key.into(),
            year: None,
            release_date: None,
            summary: None,
            content_rating: None,
            duration: None,
            cast: Vec::new(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    fn episode(key: &str) -> Item {
        Item::Episode(Episode {
            merge: Default::default(),
            id: id(MediaKind::Episode, key),
            show_id: id(MediaKind::Show, "s"),
            show_title: None,
            season_id: id(MediaKind::Season, "s1"),
            season: 1,
            episode: 1,
            title: key.into(),
            summary: None,
            content_rating: None,
            year: None,
            air_date: None,
            duration: None,
            cast: Vec::new(),
            artwork: Vec::new(),
            playback: PlaybackState::default(),
        })
    }

    fn library(key: &str, kind: LibraryKind) -> Library {
        Library {
            id: LibraryId::new(Namespace::Plex, key).unwrap(),
            title: key.into(),
            kind,
            server: None,
            sources: Vec::new(),
        }
    }

    /// Films: 450 movies, m0 … m449. Shows: one show of two seasons,
    /// e1 e2 and e3. Music: one artist. Newest: m7 and e2.
    struct Libraries;

    #[async_trait]
    impl Catalog for Libraries {
        async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
            Ok(vec![
                library("films", LibraryKind::Movies),
                library("shows", LibraryKind::Shows),
                library("music", LibraryKind::Music),
            ])
        }
        async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
            let all: Vec<Item> = match library.key() {
                "films" => (0..450).map(|n| movie(&format!("m{n}"))).collect(),
                "shows" => vec![Item::Show(Show {
                    merge: Default::default(),
                    id: id(MediaKind::Show, "s"),
                    title: "s".into(),
                    year: None,
                    summary: None,
                    content_rating: None,
                    season_count: None,
                    genres: Vec::new(),
                    last_aired: None,
                    cast: Vec::new(),
                    artwork: Vec::new(),
                })],
                _ => vec![Item::Artist(Artist {
                    merge: Default::default(),
                    id: id(MediaKind::Artist, "a"),
                    name: "a".into(),
                    summary: None,
                    artwork: Vec::new(),
                })],
            };
            let total = all.len() as u32;
            Ok(ItemPage {
                items: all
                    .into_iter()
                    .skip(page.offset as usize)
                    .take(page.limit as usize)
                    .collect(),
                total,
                left_out: Vec::new(),
            })
        }
        async fn item(&self, of: &MediaId) -> Result<ItemWithChildren, CatalogError> {
            let season = |key: &str| {
                Item::Season(Season {
                    id: id(MediaKind::Season, key),
                    show_id: id(MediaKind::Show, "s"),
                    show_title: None,
                    season: 1,
                    title: key.into(),
                    artwork: Vec::new(),
                })
            };
            let children = match of.key() {
                "s" => vec![season("s1"), season("s2")],
                "s1" => vec![episode("e1"), episode("e2")],
                "s2" => vec![episode("e3")],
                _ => Vec::new(),
            };
            Ok(ItemWithChildren {
                item: movie("x"),
                children,
                external_ids: Vec::new(),
                markers: Vec::new(),
            })
        }
        async fn external_ids(
            &self,
            _: &MediaId,
        ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
            unreachable!()
        }
        async fn search(&self, _: &SearchQuery) -> Result<Found, CatalogError> {
            unreachable!()
        }
        async fn person_items(&self, _: &PersonId) -> Result<Vec<Item>, CatalogError> {
            unreachable!()
        }
        async fn media_path(&self, _: &MediaId) -> Result<PathBuf, CatalogError> {
            unreachable!()
        }
        async fn recently_added(&self, _: u32) -> Result<Vec<Item>, CatalogError> {
            Ok(vec![movie("m7"), episode("e2")])
        }
        async fn authorize_artwork(
            &self,
            _id: &spoolframe_types::ArtworkId,
        ) -> Result<(), CatalogError> {
            Ok(())
        }

        async fn artwork(&self, _: &ArtworkId) -> Result<Image, CatalogError> {
            unreachable!()
        }
    }

    fn keys(ids: &[MediaId]) -> Vec<&str> {
        ids.iter().map(MediaId::key).collect()
    }

    #[tokio::test]
    async fn in_progress_first_then_newest_then_every_film_and_episode_once() {
        let in_progress = vec![id(MediaKind::Episode, "e3")];
        let all = candidates(&Libraries, None, in_progress.clone(), true).await;
        let keys = keys(&all);
        assert_eq!(keys[..3], ["e3", "m7", "e2"]);
        // Every page of films, m7 not again.
        assert_eq!(keys[3..6], ["m0", "m1", "m2"]);
        assert!(keys.contains(&"m449"));
        assert_eq!(keys.iter().filter(|k| **k == "m7").count(), 1);
        // The show's episodes, season by season; nothing of the music.
        assert_eq!(keys[keys.len() - 1], "e1");
        assert_eq!(keys.len(), 3 + 449 + 1);
        assert!(!keys.contains(&"a"));

        let first = candidates(&Libraries, None, in_progress, false).await;
        assert_eq!(super::tests::keys(&first), ["e3", "m7", "e2"]);
    }

    /// A TV library's episodes listed in pages, as one listing: no show
    /// or season is fetched (review 2026-10-11 M12).
    #[tokio::test]
    async fn a_tv_library_s_episodes_are_listed_not_walked_show_by_show() {
        struct Listed(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl LibraryEpisodes for Listed {
            async fn episodes(
                &self,
                library: &LibraryId,
                page: Page,
            ) -> Result<(Vec<MediaId>, u32), CatalogError> {
                assert_eq!(library.key(), "shows");
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let all: Vec<MediaId> = (0..250)
                    .map(|n| id(MediaKind::Episode, &format!("x{n}")))
                    .collect();
                let page: Vec<MediaId> = all
                    .into_iter()
                    .skip(page.offset as usize)
                    .take(page.limit as usize)
                    .collect();
                Ok((page, 250))
            }
        }
        /// Libraries, whose shows must not be fetched one by one.
        struct NoWalk;
        #[async_trait]
        impl Catalog for NoWalk {
            async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
                Libraries.libraries().await
            }
            async fn items(&self, l: &LibraryId, p: Page) -> Result<ItemPage, CatalogError> {
                Libraries.items(l, p).await
            }
            async fn item(&self, of: &MediaId) -> Result<ItemWithChildren, CatalogError> {
                panic!("{of} fetched: a show walked")
            }
            async fn external_ids(
                &self,
                _: &MediaId,
            ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
                unreachable!()
            }
            async fn search(&self, _: &SearchQuery) -> Result<Found, CatalogError> {
                unreachable!()
            }
            async fn person_items(&self, _: &PersonId) -> Result<Vec<Item>, CatalogError> {
                unreachable!()
            }
            async fn media_path(&self, _: &MediaId) -> Result<PathBuf, CatalogError> {
                unreachable!()
            }
            async fn recently_added(&self, n: u32) -> Result<Vec<Item>, CatalogError> {
                Libraries.recently_added(n).await
            }
            async fn authorize_artwork(&self, _: &ArtworkId) -> Result<(), CatalogError> {
                Ok(())
            }
            async fn artwork(&self, _: &ArtworkId) -> Result<Image, CatalogError> {
                unreachable!()
            }
        }
        let listed = Listed(Default::default());
        let all = candidates(&NoWalk, Some(&listed), Vec::new(), true).await;
        let keys = keys(&all);
        assert!(keys.contains(&"x0") && keys.contains(&"x249"));
        assert!(keys.contains(&"m449"));
        assert_eq!(
            listed.0.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "two pages"
        );
    }
}
