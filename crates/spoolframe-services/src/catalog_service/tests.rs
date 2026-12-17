//! The catalog's service, without a handler: it enters the person's
//! scope from the caller itself.

use std::collections::BTreeSet;
use std::sync::Arc;

use spoolframe_catalog::CatalogError;
use spoolframe_protocol::SessionId;
use spoolframe_types::{EpisodeOrder, Item, LibraryId, Namespace, Platform, Role};

use super::CatalogServiceError;
use super::browse::set_episode_order;
use crate::context::{Caller, ClientInfo, Negotiated};
use crate::principal::Who;
use crate::store::Store;
use crate::store::sessions::SessionUser;
use crate::test_support::{FakeCatalog, show};

/// A library the show is moved to, to hide it.
fn elsewhere() -> LibraryId {
    LibraryId::new(Namespace::Plex, "9").unwrap()
}

/// A catalog and a store of their own, and a caller signed in as the
/// store's one user, from whom `hidden` is hidden. The last part holds
/// the directory.
async fn harness(test: &str, hidden: Vec<LibraryId>) -> (FakeCatalog, Store, Caller, impl Sized) {
    let dir = crate::store::test_helpers::state_dir(&format!("services-catalog-{test}")).await;
    let store = Store::open(dir.as_ref())
        .await
        .unwrap()
        .with_clock(spoolframe_kernel::clock::Clock::frozen());
    let catalog = FakeCatalog::new(dir.join("media").join("movie.mkv"));
    let user = store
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
        session: SessionId("session".into()),
        device: iroh::SecretKey::from_bytes(&[7; 32]).public(),
        origin: spoolframe_session::connection_id::ConnectionId::next(),
        unlocked: true,
        client: ClientInfo {
            platform: Platform::Ios,
            device_name: None,
            client_name: "test".into(),
            language: None,
        },
        negotiated: Negotiated::default(),
        hidden: Arc::new(hidden.into_iter().collect::<BTreeSet<_>>()),
    };
    (catalog, store, caller, dir)
}

fn show_id() -> spoolframe_types::MediaId {
    let Item::Show(show) = show() else {
        unreachable!()
    };
    show.id
}

/// A show in a library hidden from who asks is not theirs to order: the
/// service reads the catalog without it, even inside a scope that sees
/// every library (where a handler entering none of its own would leave
/// it), and keeps no row.
#[tokio::test]
async fn a_show_in_a_library_hidden_from_the_caller_takes_no_order() {
    let (catalog, store, caller, _dir) = harness("hidden-show", vec![elsewhere()]).await;
    catalog.move_to(&show_id(), elsewhere());
    let set = crate::catalog::scope::as_person(set_episode_order(
        &catalog,
        &store,
        &caller,
        show_id(),
        EpisodeOrder::Absolute,
    ))
    .await;
    assert!(
        matches!(
            set,
            Err(CatalogServiceError::Catalog(CatalogError::NotServed(_)))
        ),
        "{set:?}"
    );
    let kept = store
        .episode_order(caller.principal(), &show_id())
        .await
        .unwrap();
    assert_eq!(kept, EpisodeOrder::Seasons, "no row for a hidden show");
}

/// A show who asks sees keeps the order they chose. Called in no scope
/// at all: the service enters the caller's, or the catalog read would
/// name no one and panic in a test build.
#[tokio::test]
async fn a_show_the_caller_sees_keeps_its_order() {
    let (catalog, store, caller, _dir) = harness("seen-show", vec![elsewhere()]).await;
    set_episode_order(&catalog, &store, &caller, show_id(), EpisodeOrder::Absolute)
        .await
        .unwrap();
    let kept = store
        .episode_order(caller.principal(), &show_id())
        .await
        .unwrap();
    assert_eq!(kept, EpisodeOrder::Absolute);
}

/// An id that is not a show is refused before the catalog is asked.
#[tokio::test]
async fn an_order_for_what_is_not_a_show_asks_no_catalog() {
    let (catalog, store, caller, _dir) = harness("not-a-show", Vec::new()).await;
    let movie = crate::test_support::movie().id().clone();
    let set = set_episode_order(
        &catalog,
        &store,
        &caller,
        movie.clone(),
        EpisodeOrder::Absolute,
    )
    .await;
    assert!(
        matches!(set, Err(CatalogServiceError::Invalid(_))),
        "{set:?}"
    );
    assert!(catalog.take_calls(&movie).is_empty(), "no catalog call");
}
