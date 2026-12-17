//! Browsing: the libraries, a page of one, its filter values, an item,
//! a show's episodes and what is next in it, a person's items, search.

use std::sync::Arc;

use spoolframe_catalog::{Catalog, Page};
use spoolframe_protocol::NextMode;
use spoolframe_protocol::playlists::{Liked, PlaylistRef};
use spoolframe_protocol::search::{Copies, SearchHit, SearchRequest, SearchResults};
use spoolframe_types::{
    EpisodeOrder, Item, ItemFilter, ItemFilterValues, Library, LibraryId, LibrarySource, Markers,
    MediaId, MediaKind, MetaScope, PersonId, ShowEpisodes, ShowType,
};

use super::{CatalogService, CatalogServiceError, MAX_PAGE, not_a_show, scoped};
use crate::context::Caller;
use crate::federation::Federation;
use crate::metrics::stage::Stage;
use crate::principal::{Actor, Principal};
use crate::store::Store;

/// A page of items: a library's, a person's, or what was played.
#[derive(Debug)]
pub struct ItemsPage {
    pub items: Vec<Item>,
    /// How many there are in all.
    pub total: u32,
    /// Items listed that cannot be had now.
    pub unavailable: Vec<MediaId>,
    /// The sources left out because their server is down, as the meta
    /// library lists them to this person.
    pub unavailable_sources: Vec<LibrarySource>,
}

impl ItemsPage {
    pub(super) fn of(items: Vec<Item>, total: u32) -> Self {
        Self {
            items,
            total,
            unavailable: Vec::new(),
            unavailable_sources: Vec::new(),
        }
    }
}

/// An item, as its details show it.
#[derive(Debug)]
pub struct ItemDetails {
    pub item: Item,
    pub children: Vec<Item>,
    pub markers: Markers,
    /// The playlists holding it that who asks sees.
    pub playlists: Vec<PlaylistRef>,
    pub liked: Option<Liked>,
    pub liked_children: Vec<MediaId>,
    /// The title's copies on the paired servers (P8-05).
    pub copies: Option<Copies>,
    /// A show's type, for a client that lists it so.
    pub show_type: Option<ShowType>,
}

/// What a search found: this server's alone, or, with federation, the
/// paired servers' too, a title on several servers one hit.
#[derive(Debug)]
pub enum Searched {
    Results(SearchResults),
    Hits(SearchResults<SearchHit>),
}

impl CatalogService<'_> {
    /// The libraries who asks sees: with the meta libraries in place of
    /// this server's own, for a client that names them, and what the
    /// paired servers share.
    pub async fn libraries(&self, caller: &Caller) -> Result<Vec<Library>, CatalogServiceError> {
        scoped(caller, "libraries", async {
            let mut libraries = self.services.catalog.libraries().await?;
            // P9-12: the meta libraries, each with its sources this
            // person may see, for a client that names them.
            if caller.negotiated.meta_libraries {
                libraries = self.meta_libraries(&libraries).await;
            }
            // Experimental (P8-02): what the paired servers share, from
            // the cache, each with its server.
            if let Some(federation) = self.federation(caller) {
                libraries.extend(federation.libraries().await?);
            }
            Ok(libraries)
        })
        .await
    }

    /// A page of `library`, sorted and filtered as asked.
    pub async fn items(
        &self,
        caller: &Caller,
        library: LibraryId,
        offset: u32,
        limit: u32,
        sort: Option<spoolframe_types::ItemSort>,
        filter: Option<ItemFilter>,
    ) -> Result<ItemsPage, CatalogServiceError> {
        scoped(caller, "items", async {
            let catalog = &self.services.catalog;
            let principal = caller.principal();
            let federation = self.federation(caller);
            let page = Page {
                offset,
                limit: limit.min(MAX_PAGE),
            };
            // A meta library none of whose sources they may see is
            // not one (P9-12).
            let mut filter = filter;
            // The sources a request names, limited as any other part
            // of a filter; a scope fills in more on the server.
            if filter
                .as_ref()
                .is_some_and(|f| f.sources.len() > spoolframe_types::browse::MAX_FILTER_VALUES)
            {
                return Err(CatalogServiceError::Invalid(
                    spoolframe_types::browse::BrowseError::TooMany("sources").to_string(),
                ));
            }
            let metrics = &self.services.metrics;
            let meta = match library.meta_kind() {
                Some(_) => match metrics
                    .stage(
                        Stage::Scope,
                        self.scope_meta_request(&library, filter, federation),
                    )
                    .await?
                {
                    Some((meta, scoped)) => {
                        filter = scoped;
                        Some(meta)
                    }
                    // It keeps no source: an empty page.
                    None => return Ok(ItemsPage::of(Vec::new(), 0)),
                },
                None => None,
            };
            let mut page = if sort.is_none() && filter.is_none() {
                metrics
                    .stage(Stage::Page, catalog.items(&library, page))
                    .await?
            } else {
                let named;
                let library = match &meta {
                    Some(meta) => meta,
                    None => {
                        named = metrics
                            .stage(Stage::Library, self.library_named(federation, &library))
                            .await?;
                        &named
                    }
                };
                metrics
                    .stage(
                        Stage::Browse,
                        self.services
                            .watch
                            .browse(principal, library, sort, filter, page),
                    )
                    .await?
            };
            metrics
                .stage(Stage::Fill, self.fill(principal, page.items.iter_mut()))
                .await?;
            // The sources left out because their server is down, as
            // the meta library lists them to this person.
            let unavailable_sources = meta
                .map(|meta| meta.sources)
                .unwrap_or_default()
                .into_iter()
                .filter(|source| page.left_out.contains(&source.id))
                .collect();
            Ok(ItemsPage {
                unavailable_sources,
                ..ItemsPage::of(page.items, page.total)
            })
        })
        .await
    }

    /// The values `library`'s items may be filtered by, in `scope` for a
    /// meta library.
    pub async fn item_filter_values(
        &self,
        caller: &Caller,
        library: LibraryId,
        scope: Option<MetaScope>,
    ) -> Result<ItemFilterValues, CatalogServiceError> {
        scoped(caller, "item_filter_values", async {
            let federation = self.federation(caller);
            let metrics = &self.services.metrics;
            let mut library = metrics
                .stage(Stage::Library, self.library_named(federation, &library))
                .await?;
            let meta = library.id.meta_kind().is_some();
            if meta {
                library = metrics
                    .stage(Stage::Scope, self.meta_in_scope(library, scope, federation))
                    .await?;
            } else if scope.is_some() {
                return Err(CatalogServiceError::Invalid(
                    "only a meta library has a scope".into(),
                ));
            }
            // A scope that takes in no source (Federated with no
            // paired library of its kind) has no values, as its page
            // has no items: the catalog gives none for a meta library
            // listing no source.
            let mut values = metrics
                .stage(
                    Stage::FilterValues,
                    self.services.watch.filter_values(&library),
                )
                .await?;
            // A meta library's Source part: the sources it lists to
            // them, so only those they may see.
            values.sources = library.sources;
            // Home, Federated and All, where there are pairs to take
            // in (follow-up to P9-12).
            if meta && federation.is_some() {
                values.filters.push(spoolframe_types::FilterPart::Scope);
            }
            Ok(values)
        })
        .await
    }

    /// The episode after episode `item`: the next, or the first not
    /// watched.
    pub async fn next_episode(
        &self,
        caller: &Caller,
        item: MediaId,
        mode: NextMode,
        specials: bool,
    ) -> Result<Option<Item>, CatalogServiceError> {
        scoped(caller, "next_episode", async {
            if item.kind() != MediaKind::Episode {
                return Err(CatalogServiceError::Invalid(format!(
                    "{item} is not an episode"
                )));
            }
            let principal = caller.principal();
            let unwatched = mode == NextMode::FirstUnwatched;
            let next = self
                .services
                .watch
                .episode_after(principal, &item, unwatched, specials)
                .await?;
            self.filled_next(principal, &self.actor(caller), next).await
        })
        .await
    }

    /// What to play next of `show`.
    pub async fn show_next(
        &self,
        caller: &Caller,
        show: MediaId,
    ) -> Result<Option<Item>, CatalogServiceError> {
        scoped(caller, "show_next", async {
            not_a_show(&show)?;
            let principal = caller.principal();
            let next = self.services.watch.show_next(principal, &show).await?;
            self.filled_next(principal, &self.actor(caller), next).await
        })
        .await
    }

    /// The order who asks watches `show` in.
    pub async fn episode_order(
        &self,
        caller: &Caller,
        show: MediaId,
    ) -> Result<EpisodeOrder, CatalogServiceError> {
        scoped(caller, "episode_order", async {
            not_a_show(&show)?;
            Ok(self
                .services
                .auth
                .store()
                .episode_order(caller.principal(), &show)
                .await?)
        })
        .await
    }

    /// `show`'s episodes, numbered, with who asks's watch state and order.
    pub async fn show_episodes(
        &self,
        caller: &Caller,
        show: MediaId,
    ) -> Result<ShowEpisodes, CatalogServiceError> {
        scoped(caller, "show_episodes", async {
            not_a_show(&show)?;
            let principal = caller.principal();
            let ((mut episodes, plex), order) = futures_util::future::try_join(
                async {
                    self.services
                        .catalog
                        .numbered_episodes(&show)
                        .await
                        .map_err(CatalogServiceError::from)
                },
                async {
                    self.services
                        .auth
                        .store()
                        .episode_order(principal, &show)
                        .await
                        .map_err(CatalogServiceError::from)
                },
            )
            .await?;
            self.fill(principal, episodes.iter_mut()).await?;
            let (absolute, numbered_by) = crate::shows::absolute_numbers(&episodes, &plex);
            Ok(ShowEpisodes {
                episodes,
                absolute,
                numbered_by,
                order,
            })
        })
        .await
    }

    /// Keep the order who asks watches `show` in.
    pub async fn set_episode_order(
        &self,
        caller: &Caller,
        show: MediaId,
        order: EpisodeOrder,
    ) -> Result<(), CatalogServiceError> {
        set_episode_order(
            self.services.catalog.as_ref(),
            self.services.auth.store(),
            caller,
            show,
            order,
        )
        .await
    }

    /// Item `id` with its children, as its details show them.
    ///
    /// `on_found` is called with the item as soon as it is looked up,
    /// inside the request's scope and before anything else is read for it:
    /// work a handler starts for an item opened (its read-ahead) starts
    /// whether or not the rest of its details can be had.
    pub async fn item(
        &self,
        caller: &Caller,
        id: MediaId,
        on_found: impl FnOnce(&Item),
    ) -> Result<ItemDetails, CatalogServiceError> {
        scoped(caller, "item", async {
            let catalog = &self.services.catalog;
            let principal = caller.principal();
            let actor = self.actor(caller);
            let federation = self.federation(caller);
            // A show's type, for a client that lists it so (follow-up
            // to P9-12), read beside the item.
            let typed = id.is_show() && caller.negotiated.meta_libraries;
            let (mut found, show_type) = futures_util::future::try_join(
                async { catalog.item(&id).await.map_err(CatalogServiceError::from) },
                async {
                    if typed {
                        self.services
                            .auth
                            .store()
                            .show_type(&id)
                            .await
                            .map(Some)
                            .map_err(CatalogServiceError::from)
                    } else {
                        Ok(None)
                    }
                },
            )
            .await?;
            on_found(&found.item);
            // The one place a client looks at a single item: bring over
            // any state it had under an earlier key.
            let title = self.services.watch.title_key(&found).await;
            self.services.watch.relink(principal, &id, &title).await?;
            self.fill(
                principal,
                std::iter::once(&mut found.item).chain(found.children.iter_mut()),
            )
            .await?;
            // Where the title was left, whichever server's copy played.
            if federation.is_some() {
                self.services
                    .watch
                    .fill_title(principal, &mut found.item, &title)
                    .await?;
            }
            {
                let mut items: Vec<&mut Item> = std::iter::once(&mut found.item)
                    .chain(found.children.iter_mut())
                    .collect();
                self.services
                    .watch
                    .fill_last_viewed(principal, &mut items)
                    .await?;
                self.services
                    .watch
                    .fill_plays(principal, &mut items)
                    .await?;
            }
            let playlists = self
                .services
                .playlists
                .holding(&actor, &found.item, &found.children)
                .await?;
            // PX-43: the hearts.
            let (liked, liked_children) = self
                .services
                .playlists
                .liked(&actor, &found.item, &found.children)
                .await?;
            // P8-05: the title's copies, for a client that takes them.
            let copies = match federation {
                Some(federation) => Some(
                    federation
                        .viewer(principal)
                        .await?
                        .item_copies(catalog.as_ref(), &found, &title)
                        .await?,
                ),
                None => None,
            };
            Ok(ItemDetails {
                item: found.item,
                children: found.children,
                markers: found.markers.into(),
                playlists,
                liked,
                liked_children: liked_children.unwrap_or_default(),
                copies,
                show_type,
            })
        })
        .await
    }

    /// The items `person` is in, a page of them.
    pub async fn person_items(
        &self,
        caller: &Caller,
        person: PersonId,
        offset: u32,
        limit: u32,
    ) -> Result<ItemsPage, CatalogServiceError> {
        scoped(caller, "person_items", async {
            // A person is in few items: the catalog lists them all,
            // and the page is cut here.
            let all = self.services.catalog.person_items(&person).await?;
            let total = u32::try_from(all.len()).unwrap_or(u32::MAX);
            let mut items: Vec<_> = all
                .into_iter()
                .skip(usize::try_from(offset).unwrap_or(usize::MAX))
                .take(usize::try_from(limit.min(MAX_PAGE)).unwrap_or(usize::MAX))
                .collect();
            self.fill(caller.principal(), items.iter_mut()).await?;
            Ok(ItemsPage::of(items, total))
        })
        .await
    }

    /// `search` of this server's catalog, and with federation of the
    /// paired servers' cache too.
    pub async fn search(
        &self,
        caller: &Caller,
        mut search: SearchRequest,
    ) -> Result<Searched, CatalogServiceError> {
        scoped(caller, "search", async {
            let catalog = &self.services.catalog;
            let principal = caller.principal();
            search.limit = search.limit.min(MAX_PAGE);
            let Some(federation) = self.federation(caller) else {
                let mut results =
                    crate::search::search(catalog.as_ref(), &search, crate::search::this_year())
                        .await?;
                self.fill(principal, crate::search::items_mut(&mut results))
                    .await?;
                crate::search::log_found(&search, &results);
                return Ok(Searched::Results(results));
            };
            // Experimental (P8-02, P8-05): the paired servers' cache
            // too, a title on several servers one hit.
            let viewer = federation.viewer(principal).await?;
            let cache = federation.peer_catalog();
            let peers = crate::search::Peers {
                cache: cache.as_ref(),
                preferred: &viewer,
            };
            let mut searched = crate::search::search_with(
                catalog.as_ref(),
                Some(&peers),
                &search,
                crate::search::this_year(),
            )
            .await?;
            self.fill(principal, crate::search::items_mut(&mut searched.results))
                .await?;
            crate::search::log_found(&search, &searched.results);
            viewer
                .fill_titles(&self.services.watch, &mut searched)
                .await?;
            Ok(Searched::Hits(viewer.hits(searched)))
        })
        .await
    }

    /// `NextEpisode`'s answer of `next`: filled as `Item`'s children are,
    /// and none for an episode `actor` may not see.
    async fn filled_next(
        &self,
        principal: Principal,
        actor: &Actor,
        next: Option<Item>,
    ) -> Result<Option<Item>, CatalogServiceError> {
        let Some(mut item) = next.filter(|item| self.services.playlists.may_see(actor, item))
        else {
            return Ok(None);
        };
        self.fill(principal, std::iter::once(&mut item)).await?;
        Ok(Some(item))
    }

    /// Library `id` as the client sees it listed: this server's, or, with
    /// `federation`, a paired server's from the cache. Not listed is
    /// `NotFound`, as `Items` of it is.
    pub(super) async fn library_named(
        &self,
        federation: Option<&Arc<Federation>>,
        id: &LibraryId,
    ) -> Result<Library, CatalogServiceError> {
        // P9-12: a meta library, while it has a source they may see.
        if id.meta_kind().is_some() {
            let own = self.services.catalog.libraries().await?;
            return self
                .meta_libraries(&own)
                .await
                .into_iter()
                .find(|l| l.id == *id)
                .ok_or_else(|| CatalogServiceError::NotFound(id.to_string()));
        }
        let mut libraries = if id.namespace() == spoolframe_types::Namespace::Federated {
            match federation {
                Some(federation) => federation.libraries().await?,
                None => Vec::new(),
            }
        } else {
            self.services.catalog.libraries().await?
        };
        let at = libraries
            .iter()
            .position(|l| l.id == *id)
            .ok_or_else(|| CatalogServiceError::NotFound(id.to_string()))?;
        Ok(libraries.swap_remove(at))
    }

    /// The meta libraries of `own`, the libraries of this server's a
    /// person may see (P9-12): Movies, Shows and Music, each listing its
    /// sources, one with none left out.
    async fn meta_libraries(&self, own: &[Library]) -> Vec<Library> {
        use spoolframe_types::LibraryKind;
        let sharing = &self.services.sharing;
        let (names, first) =
            futures_util::future::join(sharing.server_names(), sharing.first_server_name()).await;
        let first = first.unwrap_or_default();
        [LibraryKind::Movies, LibraryKind::Shows, LibraryKind::Music]
            .into_iter()
            .filter_map(|kind| {
                let sources: Vec<LibrarySource> = crate::catalog::meta::sources(own, kind)
                    .into_iter()
                    .map(|source| {
                        let server = names
                            .get(&source.id)
                            .cloned()
                            .unwrap_or_else(|| first.clone());
                        LibrarySource::of(source, server)
                    })
                    .collect();
                (!sources.is_empty()).then(|| Library {
                    id: LibraryId::meta(kind),
                    title: crate::catalog::meta::title(kind).to_owned(),
                    kind,
                    server: None,
                    sources,
                })
            })
            .collect()
    }

    /// Meta library `meta` as `scope` takes it in (follow-up to P9-12):
    /// its own sources in Home (or `None`), the paired servers' libraries
    /// of its kind in Federated, both in All, each named with its
    /// server. Federated and All need the client to have named
    /// federation, and to be one of this server's own accounts.
    async fn meta_in_scope(
        &self,
        mut meta: Library,
        scope: Option<MetaScope>,
        federation: Option<&Arc<Federation>>,
    ) -> Result<Library, CatalogServiceError> {
        let scope = scope.unwrap_or_default();
        if scope == MetaScope::Home {
            return Ok(meta);
        }
        if scope == MetaScope::Unknown {
            return Err(CatalogServiceError::Invalid(
                "unknown scope in the filter".into(),
            ));
        }
        let Some(federation) = federation else {
            return Err(CatalogServiceError::Invalid(
                "a meta library's Federated and All scopes need federation".into(),
            ));
        };
        let theirs = federation
            .libraries()
            .await?
            .into_iter()
            .filter(|l| l.kind == meta.kind)
            .map(|mut l| {
                let server = l.server.take().map(|s| s.name).unwrap_or_default();
                LibrarySource::of(l, server)
            });
        if scope == MetaScope::Federated {
            meta.sources.clear();
        }
        meta.sources.extend(theirs);
        Ok(meta)
    }

    /// `Items` on meta library `library` as the catalog takes it
    /// (follow-up to P9-12): the person's library in `filter`'s scope,
    /// and `filter` with its scope gone and its sources resolved once
    /// ([`crate::catalog::meta::resolve_sources`]); an empty filter is
    /// none. `None` when it keeps no source: an empty page.
    async fn scope_meta_request(
        &self,
        library: &LibraryId,
        mut filter: Option<ItemFilter>,
        federation: Option<&Arc<Federation>>,
    ) -> Result<Option<(Library, Option<ItemFilter>)>, CatalogServiceError> {
        use crate::catalog::meta::{SourceSel, resolve_sources};
        let meta = self.library_named(federation, library).await?;
        let scope = filter.as_ref().and_then(|f| f.scope);
        let meta = self.meta_in_scope(meta, scope, federation).await?;
        if let Some(f) = filter.as_mut() {
            let scoped = f.scope.take().is_some_and(|s| s != MetaScope::Home);
            match resolve_sources(&meta.sources, scoped, &f.sources) {
                SourceSel::All => {}
                SourceSel::Only(ids) if ids.is_empty() => return Ok(None),
                SourceSel::Only(ids) => f.sources = ids,
            }
        }
        Ok(Some((meta, filter.filter(|f| !f.is_empty()))))
    }
}

/// [`CatalogService::set_episode_order`], of the catalog and store it
/// reads: a test builds only those.
pub(crate) async fn set_episode_order(
    catalog: &dyn Catalog,
    store: &Store,
    caller: &Caller,
    show: MediaId,
    order: EpisodeOrder,
) -> Result<(), CatalogServiceError> {
    scoped(caller, "set_episode_order", async {
        not_a_show(&show)?;
        if order == EpisodeOrder::Unknown {
            return Err(CatalogServiceError::Invalid("unknown episode order".into()));
        }
        // Only a show they see: no row is written for an id of
        // anything else, or one hidden from them (review of PR
        // #80).
        catalog.item(&show).await?;
        store
            .set_episode_order(caller.principal(), &show, order)
            .await?;
        Ok(())
    })
    .await
}
