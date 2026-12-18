//! The catalog's service called with no handler before it (RFC-016
//! §3.9): each call enters the person's scope itself.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use spoolframe_catalog::{
    Browsing, Catalog, CatalogError, Facts, Found, Image, ItemFile, ItemPage, ItemQuery,
    ItemWithChildren, Page, PreviewFrames, Reach, SearchQuery, Walk,
};
use spoolframe_protocol::playlists::{EntryId, Kinds, PlaySettings};
use spoolframe_protocol::{FlushTarget, NextMode, Selection, SessionId};
use spoolframe_server::principal::Who;
use spoolframe_server::store::sessions::SessionUser;
use spoolframe_server::test_support::{library, movie, show};
use spoolframe_services::context::{Caller, ClientInfo, Negotiated};
use spoolframe_types::{
    ArtworkId, EpisodeOrder, Item, ItemFilterValues, Library, LibraryId, MediaId, MediaKind,
    Namespace, PersonId, Platform, Role,
};

use crate::support::{TestServer, search};

/// Every call of the catalog's service that reads the catalog, made in
/// no scope at all: one that did not enter the caller's own would read
/// the fake catalog as no one's, which panics in a test build. What each
/// call answers is not the point; that it names whose read it is, is.
///
/// Each read of the service's own catalog is checked ([`Strict`]); the
/// engines it calls (watch state, playlists) read the fake, which asks
/// for its item lookups. Not called: those that only write or read the
/// store, which never reach the catalog (pins, settings, preferences,
/// the Plex import, which this server has no Plex for). Some calls here
/// are refused before any read on this server (a flush with no Plex, a
/// subtitle search with no provider): they are kept, to be caught once
/// they read. A call added that reads the catalog belongs here too.
#[tokio::test]
async fn every_catalog_call_enters_the_caller_s_scope_itself() {
    let server = TestServer::start("catalog-service-scoped").await;
    let user = server
        .store
        .add_user("alice", None, "phc", Role::Consumer)
        .await
        .unwrap();
    let caller = Caller {
        who: Who::Local(SessionUser {
            user,
            username: "alice".into(),
            display_name: "alice".into(),
            role: Role::Consumer,
            pin_required: false,
            authenticated_at: 0,
            signed_in_with: None,
            password_change_only: false,
        }),
        session: SessionId::from("session"),
        device: iroh::SecretKey::from_bytes(&[7; 32]).public(),
        origin: spoolframe_server::connection_id::ConnectionId::next(),
        unlocked: true,
        client: ClientInfo {
            platform: Platform::Ios,
            device_name: None,
            client_name: "test".into(),
            language: None,
        },
        negotiated: Negotiated::default(),
        hidden: Arc::default(),
    };
    // The service's own catalog asks whose each read is, whatever it is.
    let mut services = (*server.services).clone();
    services.catalog = Arc::new(Strict(services.catalog.clone()));
    let service = services.catalog_service();
    let (service, caller) = (&service, &caller);
    let film = movie().id().clone();
    let shown = show().id().clone();
    let library = library().id;
    let person = PersonId::new(Namespace::Plex, "1").unwrap();
    let flushed = FlushTarget::Item { id: film.clone() };
    let kinds = Kinds {
        movies: true,
        episodes: true,
        tracks: true,
    };
    let personal = || spoolframe_protocol::playlists::Visibility::Personal;
    // Made in a scope of the test's own: the calls below are the test.
    let playlist = spoolframe_server::catalog::scope::as_person(server.playlists.create(
        &caller.who.actor(),
        "Road trip",
        kinds,
        personal(),
    ))
    .await
    .unwrap();
    let id = playlist.id.as_str();
    let entry = || -> EntryId { 1 };
    let calls: Vec<(&str, BoxFuture<'_, ()>)> = vec![
        ("libraries", ignore(service.libraries(caller))),
        (
            "items",
            ignore(service.items(caller, library.clone(), 0, 10, None, None)),
        ),
        (
            "item_filter_values",
            ignore(service.item_filter_values(caller, library.clone(), None)),
        ),
        (
            "next_episode",
            ignore(service.next_episode(caller, shown.clone(), NextMode::InOrder, false)),
        ),
        (
            "show_next",
            ignore(service.show_next(caller, shown.clone())),
        ),
        (
            "episode_order",
            ignore(service.episode_order(caller, shown.clone())),
        ),
        (
            "show_episodes",
            ignore(service.show_episodes(caller, shown.clone())),
        ),
        (
            "set_episode_order",
            ignore(service.set_episode_order(caller, shown.clone(), EpisodeOrder::Absolute)),
        ),
        ("item", ignore(service.item(caller, film.clone(), |_| {}))),
        (
            "person_items",
            ignore(service.person_items(caller, person, 0, 10)),
        ),
        ("search", ignore(service.search(caller, search("film")))),
        ("flush", ignore(service.flush(caller, &flushed))),
        (
            "create_playlist",
            ignore(service.create_playlist(caller, "Another", kinds, personal())),
        ),
        ("list_playlists", ignore(service.list_playlists(caller))),
        ("playlist", ignore(service.playlist(caller, id, 0, 10))),
        (
            "edit_playlist",
            ignore(service.edit_playlist(
                caller,
                id,
                playlist.revision,
                vec![spoolframe_protocol::playlists::PlaylistEdit::Add {
                    id: film.clone(),
                    before: None,
                }],
            )),
        ),
        (
            "play_playlist",
            ignore(service.play_playlist(caller, id, None, PlaySettings::default())),
        ),
        (
            "next_in_playlist",
            ignore(service.next_in_playlist(caller, id, entry())),
        ),
        (
            "upcoming_in_playlist",
            ignore(service.upcoming_in_playlist(caller, id, 10)),
        ),
        (
            "like",
            ignore(service.like(caller, std::slice::from_ref(&film))),
        ),
        (
            "unlike",
            ignore(service.unlike(caller, std::slice::from_ref(&film))),
        ),
        (
            "recently_played_row",
            ignore(service.recently_played_row(caller, 10)),
        ),
        ("tracks", ignore(service.tracks(caller, film.clone()))),
        (
            "search_subtitles",
            ignore(service.search_subtitles(caller, film.clone(), None)),
        ),
        (
            "download_subtitle",
            ignore(service.download_subtitle(caller, film.clone(), "1".into())),
        ),
        (
            "remove_subtitle_download",
            ignore(service.remove_subtitle_download(caller, film.clone(), "1".into())),
        ),
        (
            "sync_subtitle",
            ignore(service.sync_subtitle(caller, film.clone(), 0)),
        ),
        (
            "use_original_subtitle_timing",
            ignore(service.use_original_subtitle_timing(caller, film.clone(), 0)),
        ),
        (
            "set_subtitle_offset",
            ignore(service.set_subtitle_offset(caller, film.clone(), 0, 100)),
        ),
        (
            "set_track_override",
            ignore(service.set_track_override(caller, film.clone(), Selection::default())),
        ),
        (
            "clear_track_override",
            ignore(service.clear_track_override(caller, film.clone())),
        ),
        (
            "set_play_from",
            ignore(service.set_play_from(caller, film.clone(), None)),
        ),
        (
            "recently_played",
            ignore(service.recently_played(caller, None, 0, 10)),
        ),
        (
            "update_watch_progress",
            ignore(service.update_watch_progress(caller, film.clone(), 1_000)),
        ),
        (
            "save_position",
            ignore(service.save_position(caller, film.clone(), 1_000, 0)),
        ),
        ("mark", ignore(service.mark(caller, film.clone(), true))),
        (
            "hide_from_continue_watching",
            ignore(service.hide_from_continue_watching(caller, film.clone(), true)),
        ),
        (
            "hide_show_from_next_up",
            ignore(service.hide_show_from_next_up(caller, shown.clone(), true)),
        ),
        (
            "block_show_from_next_up",
            ignore(service.block_show_from_next_up(caller, shown.clone(), true)),
        ),
        ("home", ignore(service.home(caller))),
        (
            "delete_playlist",
            ignore(service.delete_playlist(caller, id)),
        ),
    ];
    let mut unscoped = Vec::new();
    for (name, call) in calls {
        if AssertUnwindSafe(call).catch_unwind().await.is_err() {
            unscoped.push(name);
        }
    }
    assert!(
        unscoped.is_empty(),
        "read the catalog as no one's: {unscoped:?}"
    );
    server.stop().await;
}

/// `call`, its answer dropped.
fn ignore<'a, T: Send + 'a>(call: impl Future<Output = T> + Send + 'a) -> BoxFuture<'a, ()> {
    Box::pin(call.map(drop))
}

/// A catalog that asks whose each read is before passing it on, as the
/// live catalog does: one read in no scope panics in a test build.
struct Strict(Arc<dyn Catalog>);

impl Strict {
    fn inner(&self) -> &dyn Catalog {
        let _ = spoolframe_server::catalog::scope::seen_now();
        self.0.as_ref()
    }
}

#[async_trait::async_trait]
impl Catalog for Strict {
    async fn libraries(&self) -> Result<Vec<Library>, CatalogError> {
        self.inner().libraries().await
    }
    async fn items(&self, library: &LibraryId, page: Page) -> Result<ItemPage, CatalogError> {
        self.inner().items(library, page).await
    }
    async fn items_with_facts(
        &self,
        library: &LibraryId,
        page: Page,
    ) -> Result<(ItemPage, Vec<Facts>), CatalogError> {
        self.inner().items_with_facts(library, page).await
    }
    async fn details(
        &self,
        id: &MediaId,
    ) -> Result<(Vec<spoolframe_types::ExternalId>, Facts), CatalogError> {
        self.inner().details(id).await
    }
    async fn browsing(&self, library: &Library) -> Result<Browsing, CatalogError> {
        self.inner().browsing(library).await
    }
    async fn filter_values(&self, library: &Library) -> Result<ItemFilterValues, CatalogError> {
        self.inner().filter_values(library).await
    }
    async fn query_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
        page: Page,
    ) -> Result<ItemPage, CatalogError> {
        self.inner().query_items(library, query, page).await
    }
    async fn walk_items(
        &self,
        library: &LibraryId,
        query: &ItemQuery,
    ) -> Result<Walk, CatalogError> {
        self.inner().walk_items(library, query).await
    }
    async fn items_by_id(&self, ids: &[MediaId]) -> Result<Vec<Item>, CatalogError> {
        self.inner().items_by_id(ids).await
    }
    async fn item(&self, id: &MediaId) -> Result<ItemWithChildren, CatalogError> {
        self.inner().item(id).await
    }
    async fn episodes(&self, show: &MediaId) -> Result<Vec<Item>, CatalogError> {
        self.inner().episodes(show).await
    }
    async fn numbered_episodes(
        &self,
        show: &MediaId,
    ) -> Result<(Vec<Item>, HashMap<MediaId, u32>), CatalogError> {
        self.inner().numbered_episodes(show).await
    }
    async fn tracks(&self, library: &LibraryId) -> Result<Vec<Item>, CatalogError> {
        self.inner().tracks(library).await
    }
    async fn external_ids(
        &self,
        id: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        self.inner().external_ids(id).await
    }
    async fn find_external(
        &self,
        kind: MediaKind,
        external_ids: &[spoolframe_types::ExternalId],
    ) -> Result<Option<MediaId>, CatalogError> {
        self.inner().find_external(kind, external_ids).await
    }
    async fn library_of(&self, id: &MediaId) -> Result<Option<LibraryId>, CatalogError> {
        self.inner().library_of(id).await
    }
    async fn item_kept(&self, id: &MediaId) -> Result<(ItemWithChildren, Reach), CatalogError> {
        self.inner().item_kept(id).await
    }
    async fn items_kept(&self, ids: &[MediaId]) -> Vec<Result<(Item, Reach), CatalogError>> {
        self.inner().items_kept(ids).await
    }
    async fn search(&self, query: &SearchQuery) -> Result<Found, CatalogError> {
        self.inner().search(query).await
    }
    async fn person_items(&self, id: &PersonId) -> Result<Vec<Item>, CatalogError> {
        self.inner().person_items(id).await
    }
    async fn media_path(&self, id: &MediaId) -> Result<PathBuf, CatalogError> {
        self.inner().media_path(id).await
    }
    async fn items_with_files(&self, ids: &[MediaId]) -> HashMap<MediaId, ItemFile> {
        self.inner().items_with_files(ids).await
    }
    async fn recently_added(&self, limit: u32) -> Result<Vec<Item>, CatalogError> {
        self.inner().recently_added(limit).await
    }
    async fn authorize_artwork(&self, id: &ArtworkId) -> Result<(), CatalogError> {
        self.inner().authorize_artwork(id).await
    }
    async fn artwork(&self, id: &ArtworkId) -> Result<Image, CatalogError> {
        self.inner().artwork(id).await
    }
    async fn preview_frames(&self, id: &MediaId) -> Result<Option<PreviewFrames>, CatalogError> {
        self.inner().preview_frames(id).await
    }
}
