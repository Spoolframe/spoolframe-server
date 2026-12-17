//! Everything kept of each open connection, in one entry per connection:
//! its events stream, the features it agreed, and what it is told of. The
//! entry is made as the connection is accepted and goes when its
//! [`Registration`] drops, at the end of the accept loop. A request's
//! task can run on after that (the stream tasks are detached). What it
//! notes is written only into an entry that is still there, so it cannot
//! bring a closed connection's entry back.
//!
//! Who each connection acts as ([`ConnectionUsers`]) is kept apart, as
//! the session layer's, but is noted through the registry
//! ([`Registry::note_user`]), so it holds to the same rule.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

use spoolframe_protocol::{Features, SessionId};
use spoolframe_types::LibraryId;

use crate::admission::EventStream;
use crate::connection_id::ConnectionId;
use crate::connection_users::ConnectionUsers;
use crate::events::{Noted, Pushing};
use crate::principal::Principal;

/// The open connections' entries, and who each acts as.
#[derive(Debug, Clone, Default)]
pub(crate) struct Registry {
    entries: Arc<Mutex<HashMap<ConnectionId, Entry>>>,
    users: ConnectionUsers,
}

/// One open connection's.
#[derive(Debug)]
pub(crate) struct Entry {
    /// Its `stable_id`: what the connections' kernel (`Connections`) knows
    /// it by while it is open. Kept there and not replaced by the id: the
    /// kernel's entry is added and removed by the accept loop itself,
    /// while the connection is alive and its address cannot be given to
    /// another, and nothing writes it later. Reuse cannot reach it, so the
    /// registry maps the kernel's `stable_id`s to ids here instead
    /// ([`Registry::by_stable`]).
    pub stable: usize,
    /// Its events stream, once it said `Hello`.
    pub events: Option<Pushing>,
    /// The regular features it has on, agreed at its `Hello`.
    pub features: Option<Features>,
    /// Told of playlist changes (PX-40).
    pub playlists: bool,
    /// Told of its users' downloads (PX-38) and likes (PX-51).
    pub downloads: bool,
    /// Named the experimental `federation` feature (P8-02).
    pub federation: bool,
    /// The items it asked the tracks of or plays (PX-03).
    pub subtitles: Noted<()>,
    /// The items it was served, with their libraries (RFC-007).
    pub items: Noted<LibraryId>,
}

impl Entry {
    fn new(stable: usize) -> Self {
        Self {
            stable,
            events: None,
            features: None,
            playlists: false,
            downloads: false,
            federation: false,
            subtitles: Noted::new(),
            items: Noted::new(),
        }
    }
}

impl Registry {
    /// A registry whose connections act as `users` say.
    pub(crate) fn new(users: ConnectionUsers) -> Self {
        Self {
            entries: Arc::default(),
            users,
        }
    }

    /// Who each connection acts as.
    pub(crate) fn users(&self) -> &ConnectionUsers {
        &self.users
    }

    /// Connection `id`, whose `stable_id` is `stable`, opened: its entry,
    /// kept until the registration drops.
    pub(crate) fn register(&self, id: ConnectionId, stable: usize) -> Registration {
        self.entries.lock().insert(id, Entry::new(stable));
        Registration {
            registry: self.clone(),
            id,
        }
    }

    /// `f` on connection `id`'s entry, while it is open; nothing, and
    /// `None`, once it closed.
    pub(crate) fn with<R>(&self, id: ConnectionId, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        self.entries.lock().get_mut(&id).map(f)
    }

    /// The open connections whose entries `pick` picks.
    pub(crate) fn ids_where(&self, pick: impl Fn(&Entry) -> bool) -> Vec<ConnectionId> {
        self.entries
            .lock()
            .iter()
            .filter(|(_, entry)| pick(entry))
            .map(|(id, _)| *id)
            .collect()
    }

    /// `f` on every open connection's entry.
    pub(crate) fn each(&self, mut f: impl FnMut(ConnectionId, &mut Entry)) {
        for (id, entry) in self.entries.lock().iter_mut() {
            f(*id, entry);
        }
    }

    /// The open connection whose `stable_id` is `stable`.
    pub(crate) fn by_stable(&self, stable: usize) -> Option<ConnectionId> {
        self.entries
            .lock()
            .iter()
            .find(|(_, entry)| entry.stable == stable)
            .map(|(id, _)| *id)
    }

    /// Every events stream, taken out: nothing more is written on them
    /// but what the taker writes.
    pub(crate) fn take_events(&self) -> Vec<EventStream> {
        self.entries
            .lock()
            .values_mut()
            .filter_map(|entry| entry.events.take())
            .map(|(stream, _)| stream)
            .collect()
    }

    /// Connection `id` made a request with `session`, `principal`'s,
    /// locked there or not ([`ConnectionUsers::note`]): only while it is
    /// open. Noted under the registry's lock, so a registration dropped
    /// meanwhile either finds it to let go of or is not written after.
    pub(crate) fn note_user(
        &self,
        id: ConnectionId,
        session: &SessionId,
        principal: Principal,
        locked: bool,
    ) {
        self.with(id, |_| self.users.note(id, session, principal, locked));
    }

    /// `session` is locked on connection `id` now, or unlocked
    /// ([`ConnectionUsers::set_locked`]): only while it is open, as
    /// [`Registry::note_user`].
    pub(crate) fn set_locked(&self, id: ConnectionId, session: &str, locked: bool) {
        self.with(id, |_| self.users.set_locked(id, session, locked));
    }
}

/// An open connection's place in the [`Registry`]: dropped as the
/// connection's accept loop ends, it takes the connection's entry, and
/// who it acted as, away.
#[derive(Debug)]
pub(crate) struct Registration {
    registry: Registry,
    id: ConnectionId,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // The entry first: a user noted after it went is not noted at all.
        self.registry.entries.lock().remove(&self.id);
        self.registry.users.remove(self.id);
    }
}
