//! Telling apps what changed in Plex (RFC-007, `ContentChanged`, feature
//! `spoolframe:catalog-changes`): the client protocol's half. What was
//! told is counted in [`spoolframe_library::content_changes::Told`].
//!
//! Every touch of the table of changes ([`spoolframe_plex::Changes`]),
//! a Plex event's or a flush's, is gathered for
//! [`GATHERED_FOR`] and told as one event to each connection with the
//! feature on, in the ids it knows:
//!
//! - a section's tag, or its server's, is its library, when the library
//!   is configured and one of the connection's people may see it;
//! - an item's or its children's tag is the ids the connection was
//!   served `Item` of ([`ItemListeners`]): the ids it may hold, of a kind
//!   the tag does not say, and that it saw. One it never asked about it
//!   holds no page of, but in a library's list, which its library covers.
//!   One refused is not noted, the ids noted go when sharing changes for
//!   its people, and each is told only while its library is still one
//!   they see: else its changes would say what is in a hidden library.
//!   Each is noted with its library, as placed when it was served: Plex
//!   never moves an item to another section, so telling asks Plex
//!   nothing;
//! - a server's tag sets `every_item`, as more than [`MOST_ITEMS`] items
//!   do;
//! - recently added and people change Home, which every event covers;
//!   alone, with no section to say whose, they are told to everyone.
//!
//! Paired servers are not told (a paired server's play token's
//! connection acts as a remote user), nor is a connection signed in as
//! nobody. The counts name no library, item or title.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Weak;

use spoolframe_plex::{Tag, changes::Touched};
use spoolframe_protocol::catalog_changes::{GATHERED_FOR, MOST_ITEMS};
use spoolframe_protocol::{Event, Feature};
use spoolframe_types::{LibraryId, MediaId, Namespace};
use tokio::sync::broadcast::error::RecvError;

use crate::catalog::flush::Flush;
use crate::catalog::{Composite, LiveCatalog, ids};
use crate::connection_id::ConnectionId;
use crate::connection_users::ConnectionUsers;
use crate::events::{ConnectionFeatures, EventStreams, ItemsByConnection, affected_connections};
use crate::principal::{Actor, Principal};

/// The target of the lines `content_changes` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const CONTENT_CHANGES_TARGET: &str = "spoolframe_server::content_changes";

/// The most ids one connection is told of: a few screens' worth of
/// details opened. The oldest go first.
const MOST_NOTED: usize = 256;

/// The `Item` ids each connection was served, with the library each is
/// in, newest last.
pub(crate) type ItemListeners = ItemsByConnection<LibraryId, MOST_NOTED>;

impl ItemListeners {
    pub(crate) fn new(registry: crate::connection_registry::Registry) -> Self {
        Self::of(registry, |entry| &mut entry.items)
    }
}

/// Sharing changed for some people, or everyone: what their
/// connections were served may now be in a library they no longer see,
/// so it is forgotten, until `news` ends. They read it again, and are
/// told of it again, while it is still theirs. Missed news forgets
/// everything.
pub(crate) async fn forget_on_sharing(
    mut news: tokio::sync::broadcast::Receiver<crate::sharing::Affected>,
    users: ConnectionUsers,
    items: ItemListeners,
) {
    use crate::sharing::Affected;
    loop {
        match news.recv().await {
            Ok(Affected::Everyone) | Err(RecvError::Lagged(_)) => items.forget_all(),
            Ok(affected) => items.forget(affected_connections(&affected, &users)),
            Err(RecvError::Closed) => return,
        }
    }
}

/// The changes gathered for one event, by what they change.
#[derive(Debug, Default, PartialEq, Eq)]
struct Batch {
    /// Items and what is under them, by server and key.
    keys: HashSet<(String, String)>,
    /// Sections, by server and key.
    sections: HashSet<(String, String)>,
    servers: HashSet<String>,
    /// Recently added or people.
    lists: bool,
}

impl Batch {
    fn add(&mut self, tags: &[Tag]) {
        for tag in tags {
            match tag {
                Tag::Item { server, key } | Tag::Children { server, key } => {
                    self.keys.insert((server.clone(), key.clone()));
                }
                Tag::Section { server, key } => {
                    self.sections.insert((server.clone(), key.clone()));
                }
                Tag::Server(server) => {
                    self.servers.insert(server.clone());
                }
                Tag::Recent | Tag::People => self.lists = true,
            }
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether an item's or its children's change names `id`.
    fn names(&self, id: &MediaId) -> bool {
        let (server, local) = ids::media_local(id);
        self.keys
            .contains(&(server.to_owned(), local.key().to_owned()))
    }
}

/// A library a connection may see: its id, server and section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Visible {
    id: LibraryId,
    server: String,
    section: String,
}

/// What a connection may be told of now: the libraries configured that
/// one of its people sees, the servers they see one on, and whether it
/// still sees an item's library.
struct Sight<'a, F> {
    visible: &'a [Visible],
    servers: &'a HashSet<String>,
    sees: F,
}

/// The event `batch` is for a connection with `sight`, served `noted`,
/// if it is told anything. A whole server's change is told only where
/// they see one of its libraries: another server's reconnect says
/// nothing to who sees nothing there.
fn event(
    batch: &Batch,
    sight: &Sight<'_, impl Fn(&LibraryId) -> bool>,
    noted: &[(MediaId, LibraryId)],
) -> Option<(Event, bool)> {
    let libraries: Vec<LibraryId> = sight
        .visible
        .iter()
        .filter(|l| {
            batch.servers.contains(&l.server)
                || batch
                    .sections
                    .contains(&(l.server.clone(), l.section.clone()))
        })
        .map(|l| l.id.clone())
        .collect();
    let mut every_item = batch.servers.iter().any(|s| sight.servers.contains(s));
    let mut items = Vec::new();
    if !every_item {
        items = noted
            .iter()
            .filter(|(id, library)| batch.names(id) && (sight.sees)(library))
            .map(|(id, _)| id.clone())
            .collect();
    }
    let capped = items.len() > MOST_ITEMS;
    if capped {
        items.clear();
        every_item = true;
    }
    // Recently added or people with no section to say whose: Home, for
    // everyone. With one, a library they do not see is not their Home's.
    let lists_alone = batch.lists && batch.sections.is_empty() && batch.servers.is_empty();
    if libraries.is_empty() && items.is_empty() && !every_item && !lists_alone {
        return None;
    }
    Some((
        Event::ContentChanged {
            libraries,
            items,
            every_item,
        },
        capped,
    ))
}

/// What tells each connection with the feature what changed. One for
/// the server's protocol, held weakly to the live catalog, whose table of
/// changes it follows, and to the sharing, which holds that catalog: it
/// ends once the catalog goes.
///
/// Who may see what is as it is when each event is told: the admins as
/// the database has them then, the sessions not locked on each
/// connection, and the libraries configured then.
#[derive(Clone)]
pub(crate) struct Teller {
    pub live: Weak<LiveCatalog>,
    pub users: ConnectionUsers,
    pub features: ConnectionFeatures,
    pub items: ItemListeners,
    pub sharing: Weak<crate::sharing::Sharing>,
    pub store: crate::store::Store,
    pub streams: EventStreams,
}

impl Teller {
    /// Tell each touch of the live catalog's table of changes, gathered
    /// for [`GATHERED_FOR`], until the table is gone. A teller that fell
    /// behind takes every server as changed.
    pub(crate) async fn tell(self) {
        let Some(mut touched) = self
            .live
            .upgrade()
            .map(|live| live.plex_changes().subscribe())
        else {
            return;
        };
        loop {
            let mut batch = Batch::default();
            if !self.gather(&mut batch, touched.recv().await) {
                return;
            }
            let until = tokio::time::Instant::now() + GATHERED_FOR;
            let mut open = true;
            while open {
                match tokio::time::timeout_at(until, touched.recv()).await {
                    Err(_) => break,
                    Ok(received) => open = self.gather(&mut batch, received),
                }
            }
            self.tell_batch(&batch).await;
            if !open {
                return;
            }
        }
    }

    /// Add `received` to `batch`; false once the table is gone.
    fn gather(&self, batch: &mut Batch, received: Result<Touched, RecvError>) -> bool {
        match received {
            Ok(tags) => batch.add(&tags),
            Err(RecvError::Lagged(missed)) => {
                tracing::debug!(target: CONTENT_CHANGES_TARGET, missed, "Plex changes went untold: every server is told");
                if let Some(composite) = self.live.upgrade().and_then(|live| live.composite()) {
                    batch.add(&Flush::Everything.tags(&composite));
                }
            }
            Err(RecvError::Closed) => return false,
        }
        true
    }

    async fn tell_batch(&self, batch: &Batch) {
        if batch.is_empty() {
            return;
        }
        let listening = self
            .users
            .all()
            .into_iter()
            .any(|id| self.features.has(id, Feature::CatalogChanges));
        if !listening {
            return;
        }
        // Read now, not as their last request found it: an admin made a
        // consumer is told as one at once. Unread, nobody is an admin.
        // Read before who browses on each connection, with nothing
        // awaited from there to the send: a profile locked or signed out
        // while the admins are read is not told what it browsed before
        // (review of PR #87).
        let admins = self.store.admins().await.unwrap_or_else(|e| {
            tracing::warn!(target: CONTENT_CHANGES_TARGET, error = %e, "cannot read the admins: changes are told as to consumers");
            HashSet::new()
        });
        let (Some(live), Some(sharing)) = (self.live.upgrade(), self.sharing.upgrade()) else {
            return;
        };
        let Some(composite) = live.composite() else {
            return;
        };
        // A paired server's session is not pushed, nor nobody's, nor a
        // session locked on its connection.
        let told: Vec<(ConnectionId, Vec<Principal>)> = self
            .users
            .all()
            .into_iter()
            .filter(|id| self.features.has(*id, Feature::CatalogChanges))
            .map(|id| (id, self.users.browsing(id)))
            .filter(|(_, people)| {
                !people.is_empty()
                    && !people
                        .iter()
                        .any(|p| matches!(p, Principal::RemoteUser { .. }))
            })
            .collect();
        if told.is_empty() {
            return;
        }
        let served = Self::served(&composite, batch);
        let mut hidden: HashMap<Principal, BTreeSet<LibraryId>> = HashMap::new();
        for (id, people) in told {
            for principal in &people {
                hidden.entry(*principal).or_insert_with(|| {
                    sharing.hidden_from(&Actor {
                        principal: *principal,
                        admin: matches!(principal, Principal::LocalUser(user) if admins.contains(user)),
                        federated: false,
                    })
                });
            }
            let noted = self.items.of_connection(id);
            // A library no longer configured is seen by nobody, though no
            // sharing rule hides it.
            let sees = |library: &LibraryId| {
                serves(&composite, library) && people.iter().any(|p| !hidden[p].contains(library))
            };
            let visible: Vec<Visible> = served.iter().filter(|l| sees(&l.id)).cloned().collect();
            let servers: HashSet<String> = match composite.configured() {
                Some(_) => visible.iter().map(|l| l.server.clone()).collect(),
                None => HashSet::from([composite.first().id.clone()]),
            };
            let sight = Sight {
                visible: &visible,
                servers: &servers,
                sees,
            };
            if let Some((told, capped)) = event(batch, &sight, &noted) {
                live.told().note(capped);
                self.streams.send(id, told);
            }
        }
    }

    /// The libraries configured now that `batch` may name: each of its
    /// sections that is one, and each library of its servers. While
    /// libraries are not chosen, every section of the first server is
    /// one, and its server's sections are not known here: a change of
    /// the whole server names none, and `every_item` stands for them.
    fn served(composite: &Composite, batch: &Batch) -> Vec<Visible> {
        match composite.configured() {
            Some(served) => served
                .iter()
                .map(|s| Visible {
                    id: s.library.id.clone(),
                    server: s.server.clone(),
                    section: s.section.clone(),
                })
                .collect(),
            None => {
                let first = &composite.first().id;
                batch
                    .sections
                    .iter()
                    .filter(|(server, _)| server == first)
                    .filter_map(|(server, section)| {
                        let local = LibraryId::new(Namespace::Plex, section.clone()).ok()?;
                        Some(Visible {
                            id: ids::library(server, local),
                            server: server.clone(),
                            section: section.clone(),
                        })
                    })
                    .collect()
            }
        }
    }
}

/// Whether `library` is served now: configured, or while libraries are
/// not chosen, one of the first server's.
fn serves(composite: &Composite, library: &LibraryId) -> bool {
    match composite.configured() {
        Some(served) => served.iter().any(|s| s.library.id == *library),
        None => ids::library_local(library).0 == composite.first().id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_registry::Registry;

    fn library(server: &str, section: &str) -> Visible {
        let local = LibraryId::new(Namespace::Plex, section).unwrap();
        Visible {
            id: ids::library(server, local),
            server: server.into(),
            section: section.into(),
        }
    }

    fn film(key: &str) -> MediaId {
        format!("plex:movie:{key}").parse().unwrap()
    }

    /// Film `key`, served from library `plex:2`.
    fn served(key: &str) -> (MediaId, LibraryId) {
        (film(key), library("plex", "2").id)
    }

    /// [`event`] for a connection that sees `visible`, and the servers of
    /// those, and still `sees` the library of each item it was served.
    fn seen(
        batch: &Batch,
        visible: &[Visible],
        noted: &[(MediaId, LibraryId)],
        sees: impl Fn(&LibraryId) -> bool,
    ) -> Option<(Event, bool)> {
        let servers = visible.iter().map(|l| l.server.clone()).collect();
        let sight = Sight {
            visible,
            servers: &servers,
            sees,
        };
        event(batch, &sight, noted)
    }

    fn batch(tags: &[Tag]) -> Batch {
        let mut batch = Batch::default();
        batch.add(tags);
        batch
    }

    fn told(event: Option<(Event, bool)>) -> Option<(Vec<String>, Vec<String>, bool)> {
        event.map(|(event, _)| match event {
            Event::ContentChanged {
                libraries,
                items,
                every_item,
            } => (
                libraries.iter().map(ToString::to_string).collect(),
                items.iter().map(ToString::to_string).collect(),
                every_item,
            ),
            other => panic!("{other:?}"),
        })
    }

    /// An edit names the item the connection asked about, and its
    /// section's library; not another item, nor a library it does not
    /// see.
    #[test]
    fn an_item_and_its_library_are_named_to_who_sees_them() {
        let edit = batch(&[
            Tag::item("plex", "21"),
            Tag::section("plex", "2"),
            Tag::Recent,
            Tag::People,
        ]);
        let noted = [served("21"), served("31")];
        assert_eq!(
            told(seen(&edit, &[library("plex", "2")], &noted, |_| true)),
            Some((vec!["plex:2".into()], vec!["plex:movie:21".into()], false))
        );
        assert_eq!(
            told(seen(&edit, &[library("plex", "3")], &noted, |_| true)),
            Some((vec![], vec!["plex:movie:21".into()], false)),
            "plex:2 is not theirs"
        );
    }

    /// What is under a show names the show; another server's item of the
    /// same key is not it.
    #[test]
    fn children_name_their_parent_on_its_own_server() {
        let added = batch(&[Tag::children("cabin", "100")]);
        let show: MediaId = "plex:show:cabin:100".parse().unwrap();
        let same_key: MediaId = "plex:show:100".parse().unwrap();
        let shows = library("cabin", "1").id;
        let noted = [(show, shows.clone()), (same_key, shows)];
        assert_eq!(
            told(seen(&added, &[], &noted, |_| true)),
            Some((vec![], vec!["plex:show:cabin:100".into()], false))
        );
    }

    /// A whole server names its libraries and every item; past the most
    /// items, every item and no list.
    #[test]
    fn a_server_or_too_many_items_is_every_item() {
        let reconnect = batch(&[Tag::server("plex")]);
        let visible = [library("plex", "2"), library("cabin", "1")];
        assert_eq!(
            told(seen(&reconnect, &visible, &[served("21")], |_| true)),
            Some((vec!["plex:2".into()], vec![], true))
        );
        let keys: Vec<String> = (0..=MOST_ITEMS).map(|n| n.to_string()).collect();
        let many: Vec<Tag> = keys.iter().map(|k| Tag::item("plex", k)).collect();
        let noted: Vec<_> = keys.iter().map(|k| served(k)).collect();
        let (event, capped) = seen(&batch(&many), &[], &noted, |_| true).unwrap();
        assert!(capped);
        assert_eq!(told(Some((event, capped))), Some((vec![], vec![], true)));
        let (_, capped) = seen(&batch(&many[..MOST_ITEMS]), &[], &noted, |_| true).unwrap();
        assert!(!capped, "at the most, each is named");
    }

    /// A server of which they see no library changed as a whole: they
    /// are told nothing, not even that every item changed.
    #[test]
    fn a_server_they_see_nothing_of_is_not_told() {
        let reconnect = batch(&[Tag::server("plex")]);
        assert_eq!(
            seen(
                &reconnect,
                &[library("cabin", "1")],
                &[served("21")],
                |_| true
            ),
            None
        );
    }

    /// An item they were served, in a library they no longer see, is
    /// not named; one in a library they still see is.
    #[test]
    fn an_item_they_no_longer_see_is_not_named() {
        let edit = batch(&[Tag::item("plex", "21"), Tag::item("plex", "31")]);
        let noted = [served("21"), (film("31"), library("plex", "3").id)];
        let theirs = library("plex", "3").id;
        assert_eq!(
            told(seen(&edit, &[], &noted, |l| *l == theirs)),
            Some((vec![], vec!["plex:movie:31".into()], false))
        );
    }

    /// The teller holds the live catalog weakly, and the sharing, which
    /// holds that catalog as the server's does: once both go, its table
    /// of changes closes and the teller ends, rather than keep the
    /// catalog, and itself, alive for good.
    #[tokio::test]
    async fn the_teller_ends_with_the_live_catalog() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-teller-ends").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let live = std::sync::Arc::new(LiveCatalog::new(None));
        let sharing = crate::sharing::Sharing::load(store.clone(), Some(live.clone()))
            .await
            .unwrap();
        let telling = tokio::spawn(
            Teller {
                live: std::sync::Arc::downgrade(&live),
                users: ConnectionUsers::default(),
                features: ConnectionFeatures::default(),
                items: ItemListeners::new(Registry::default()),
                sharing: std::sync::Arc::downgrade(&sharing),
                store,
                streams: EventStreams::default(),
            }
            .tell(),
        );
        // Following the table before the catalog goes.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!telling.is_finished());
        drop((live, sharing));
        tokio::time::timeout(std::time::Duration::from_secs(5), telling)
            .await
            .expect("the teller outlived the catalog")
            .unwrap();
    }

    /// Nothing they hold or see changed: nothing is told, recently added
    /// in a library they do not see included. Recently added of no
    /// section said changes Home.
    #[test]
    fn nothing_of_theirs_is_nothing_told() {
        let other = batch(&[
            Tag::item("plex", "99"),
            Tag::section("plex", "9"),
            Tag::Recent,
        ]);
        assert_eq!(
            seen(&other, &[library("plex", "2")], &[served("21")], |_| true),
            None
        );
        assert_eq!(
            told(seen(&batch(&[Tag::Recent]), &[], &[], |_| true)),
            Some((vec![], vec![], false))
        );
    }

    /// Changes come together into one batch, each kind once.
    #[test]
    fn a_batch_gathers_every_touch() {
        let mut gathered = batch(&[Tag::item("plex", "1"), Tag::section("plex", "2")]);
        gathered.add(&[Tag::item("plex", "1"), Tag::children("plex", "5")]);
        assert_eq!(gathered.keys.len(), 2);
        assert_eq!(gathered.sections.len(), 1);
        assert!(!gathered.lists && gathered.servers.is_empty());
    }

    /// A profile locked on its connection while the admins are read is
    /// not told as it browsed before: who browses is read after the
    /// database, with nothing awaited before the send (review of PR #87).
    #[tokio::test]
    async fn a_profile_locked_while_the_admins_are_read_is_told_nothing() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-teller-locked").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let plex =
            spoolframe_plex::PlexCatalog::new("http://127.0.0.1:9".parse().unwrap(), None).unwrap();
        let composite = Composite::new(
            vec![crate::catalog::PlexSource {
                id: crate::catalog::FIRST_PLEX_SERVER.into(),
                name: "Tower".into(),
                catalog: std::sync::Arc::new(plex),
                named: true,
            }],
            None,
        );
        let live = std::sync::Arc::new(LiveCatalog::new(Some(std::sync::Arc::new(composite))));
        let sharing = crate::sharing::Sharing::load(store.clone(), Some(live.clone()))
            .await
            .unwrap();
        let registry = Registry::default();
        let one = ConnectionId::next();
        let _open = registry.register(one, 0);
        let users = registry.users().clone();
        let features = ConnectionFeatures::new(registry.clone());
        let alice = Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
            uuid::Uuid::from_u128(1),
        ));
        let session = spoolframe_protocol::SessionId::from("alice");
        registry.note_user(one, &session, alice, false);
        features.note(one, spoolframe_protocol::Features::all());
        let teller = Teller {
            live: std::sync::Arc::downgrade(&live),
            users: users.clone(),
            features,
            items: ItemListeners::new(registry.clone()),
            sharing: std::sync::Arc::downgrade(&sharing),
            store: store.clone(),
            streams: EventStreams::new(registry.clone()),
        };
        let edited = batch(&[Tag::section(crate::catalog::FIRST_PLEX_SERVER, "2")]);
        // Every connection of the database held: the admins' read waits.
        let mut held = Vec::new();
        for _ in 0..store.pool().options().get_max_connections() {
            held.push(store.pool().acquire().await.unwrap());
        }
        let telling = tokio::spawn(async move { teller.tell_batch(&edited).await });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        users.set_locked(one, session.expose(), true);
        drop(held);
        telling.await.unwrap();
        assert_eq!(live.told().counts(), (0, 0), "told as she browsed before");
    }

    #[test]
    fn a_connection_is_told_of_its_newest_items_only() {
        let registry = Registry::default();
        let listeners = ItemListeners::new(registry.clone());
        let one = ConnectionId::next();
        let open = registry.register(one, 0);
        let films = library("plex", "2").id;
        for n in 0..=MOST_NOTED {
            listeners.note(one, &film(&n.to_string()), films.clone());
        }
        let noted = listeners.of_connection(one);
        assert_eq!(noted.len(), MOST_NOTED);
        assert_eq!(noted[0], served("1"), "the oldest went");
        drop(open);
        assert!(listeners.of_connection(one).is_empty());
    }
}
