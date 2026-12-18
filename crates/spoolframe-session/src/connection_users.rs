//! Who each connection acts as: the users of the sessions it made
//! requests with, by its [`ConnectionId`]. A connection carries any number of
//! sessions (§15); each one is noted when a request with it is
//! authenticated, and let go when it ends (signed out, revoked, or the
//! user disabled) or the connection closes. Every feature that tells a
//! user's connections of something asks this one record, so a
//! connection signed out as alice and in as bob is told of bob alone
//! (review 2026-10-20, finding 6).
//!
//! Whether each session is locked on its connection (its profile's PIN
//! not entered since the device last switched profiles) is noted with
//! it: what a session may not browse it is not told of either. Whether
//! a user is an admin is not noted: it is read when it is needed, as a
//! role changes with no request on the connection.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use spoolframe_protocol::SessionId;

use crate::connection_id::ConnectionId;
use crate::principal::Principal;

#[derive(Clone, Default)]
pub struct ConnectionUsers(Arc<Mutex<Users>>);

/// How many connections, users and sessions it holds: never a session's
/// token, which is the bearer credential itself.
impl std::fmt::Debug for ConnectionUsers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("ConnectionUsers");
        // Not waited for: a Debug inside a held lock would deadlock.
        match self.0.try_lock() {
            Some(users) => out
                .field("connections", &users.sessions.len())
                .field("users", &users.connections.len())
                .field(
                    "sessions",
                    &users.sessions.values().map(HashMap::len).sum::<usize>(),
                )
                .field("locked", &users.locked.len())
                .finish(),
            None => out.finish_non_exhaustive(),
        }
    }
}

#[derive(Default)]
struct Users {
    /// Each connection's sessions, and whose each is.
    sessions: HashMap<ConnectionId, HashMap<String, Principal>>,
    /// The connections each user acts on: what is asked most.
    connections: HashMap<Principal, HashSet<ConnectionId>>,
    /// The sessions locked on each connection, by connection and token.
    locked: HashSet<(ConnectionId, String)>,
}

impl Users {
    fn set_locked(&mut self, id: ConnectionId, session: &str, locked: bool) {
        if locked {
            self.locked.insert((id, session.to_owned()));
        } else {
            self.locked.remove(&(id, session.to_owned()));
        }
    }

    /// Connection `id` no longer acts as `principal` through one session;
    /// it still does if another of its sessions is theirs.
    fn let_go(&mut self, id: ConnectionId, principal: Principal) {
        let still = self
            .sessions
            .get(&id)
            .is_some_and(|sessions| sessions.values().any(|p| *p == principal));
        if still {
            return;
        }
        if let Some(ids) = self.connections.get_mut(&principal) {
            ids.remove(&id);
            if ids.is_empty() {
                self.connections.remove(&principal);
            }
        }
    }
}

impl ConnectionUsers {
    /// Connection `id` made a request with `session`, which is
    /// `principal`'s, locked there or not.
    pub fn note(&self, id: ConnectionId, session: &SessionId, principal: Principal, locked: bool) {
        let mut users = self.0.lock();
        users.set_locked(id, session.expose(), locked);
        let before = users
            .sessions
            .entry(id)
            .or_default()
            .insert(session.expose().to_owned(), principal);
        users.connections.entry(principal).or_default().insert(id);
        if let Some(before) = before.filter(|before| *before != principal) {
            users.let_go(id, before);
        }
    }

    /// `session` is now locked on connection `id`, or unlocked.
    pub fn set_locked(&self, id: ConnectionId, session: &str, locked: bool) {
        self.0.lock().set_locked(id, session, locked);
    }

    /// Let go of `session`, which has ended, on every connection.
    pub fn forget(&self, session: &str) {
        let mut users = self.0.lock();
        users.locked.retain(|(_, s)| s != session);
        let gone: Vec<(ConnectionId, Principal)> = users
            .sessions
            .iter_mut()
            .filter_map(|(id, sessions)| sessions.remove(session).map(|p| (*id, p)))
            .collect();
        for (id, principal) in gone {
            users.let_go(id, principal);
        }
    }

    /// Connection `id` closed.
    pub fn remove(&self, id: ConnectionId) {
        let mut users = self.0.lock();
        users.locked.retain(|(connection, _)| *connection != id);
        let Some(sessions) = users.sessions.remove(&id) else {
            return;
        };
        for principal in sessions.into_values() {
            users.let_go(id, principal);
        }
    }

    /// The users connection `id` acts as.
    pub fn who(&self, id: ConnectionId) -> Vec<Principal> {
        let users = self.0.lock();
        let Some(sessions) = users.sessions.get(&id) else {
            return Vec::new();
        };
        let who: HashSet<Principal> = sessions.values().copied().collect();
        who.into_iter().collect()
    }

    /// The users connection `id` may browse as now: those with a session
    /// there that is not locked.
    pub fn browsing(&self, id: ConnectionId) -> Vec<Principal> {
        let users = self.0.lock();
        let Some(sessions) = users.sessions.get(&id) else {
            return Vec::new();
        };
        let who: HashSet<Principal> = sessions
            .iter()
            .filter(|(session, _)| !users.locked.contains(&(id, (*session).clone())))
            .map(|(_, principal)| *principal)
            .collect();
        who.into_iter().collect()
    }

    /// Every connection that acts as someone.
    pub fn all(&self) -> Vec<ConnectionId> {
        self.0.lock().sessions.keys().copied().collect()
    }

    /// The connections that act as `principal`.
    pub fn of(&self, principal: &Principal) -> Vec<ConnectionId> {
        self.0
            .lock()
            .connections
            .get(principal)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The sessions noted, each once.
    fn sessions(&self) -> HashSet<String> {
        self.0
            .lock()
            .sessions
            .values()
            .flat_map(|sessions| sessions.keys().cloned())
            .collect()
    }
}

/// Let go of each session noted once it has ended: each time sessions may
/// have ended (revoked, a user disabled), and every
/// [`crate::admission::RECHECK`], until the store is gone. A session that
/// cannot be looked up is kept until the next look. Looked up one by one:
/// a session is an endpoint's or a portable user's, in two tables.
pub async fn forget_ended_sessions(auth: crate::auth::Auth, users: ConnectionUsers) {
    let mut ended = auth.store().sessions_ended();
    loop {
        tokio::select! {
            changed = ended.changed() => if changed.is_err() { return },
            () = tokio::time::sleep(crate::admission::RECHECK) => {}
        }
        for session in users.sessions() {
            match auth.session_owner(&session).await {
                Ok(Some(owner)) if owner.live => {}
                Ok(_) => users.forget(&session),
                Err(e) => tracing::warn!(error = %e, "cannot check a listening session"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(n: u128) -> Principal {
        Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
            uuid::Uuid::from_u128(n),
        ))
    }

    fn session(n: u8) -> SessionId {
        SessionId::from(format!("session-{n}"))
    }

    /// Its Debug counts sessions, and never shows a session's token.
    #[test]
    fn debug_shows_counts_not_session_tokens() {
        let users = ConnectionUsers::default();
        let (one, two) = (ConnectionId::next(), ConnectionId::next());
        users.note(one, &SessionId::from("tok-secret-1"), principal(1), true);
        users.note(two, &SessionId::from("tok-secret-2"), principal(1), false);
        let shown = format!("{users:?}");
        assert!(!shown.contains("tok-secret"), "{shown}");
        assert_eq!(
            shown,
            "ConnectionUsers { connections: 2, users: 1, sessions: 2, locked: 1 }"
        );
    }

    fn sorted(mut ids: Vec<ConnectionId>) -> Vec<ConnectionId> {
        ids.sort_unstable();
        ids
    }

    /// Each user's connections, and none once they close.
    #[test]
    fn a_user_s_connections_are_those_with_a_session_of_theirs() {
        let users = ConnectionUsers::default();
        let (one, two) = (ConnectionId::next(), ConnectionId::next());
        let (alice, bob) = (principal(1), principal(2));
        users.note(one, &session(1), alice, false);
        users.note(two, &session(2), bob, false);
        users.note(two, &session(3), alice, false);
        assert_eq!(sorted(users.of(&alice)), [one, two]);
        users.remove(two);
        assert_eq!((users.of(&alice), users.of(&bob)), (vec![one], vec![]));
    }

    /// A connection signed out as alice and in as bob acts as bob alone.
    #[test]
    fn a_session_that_ended_is_let_go_on_its_connection() {
        let users = ConnectionUsers::default();
        let one = ConnectionId::next();
        let (alice, bob) = (principal(1), principal(2));
        users.note(one, &session(1), alice, false);
        users.forget(session(1).expose());
        users.note(one, &session(2), bob, false);
        assert_eq!(
            (users.of(&alice), users.of(&bob), users.who(one)),
            (vec![], vec![one], vec![bob])
        );
    }

    /// A session locked on its connection is not browsed as there, nor
    /// on another connection it is locked on; unlocked, it is again.
    #[test]
    fn a_locked_session_is_not_browsed_as() {
        let users = ConnectionUsers::default();
        let one = ConnectionId::next();
        let (alice, bob) = (principal(1), principal(2));
        users.note(one, &session(1), alice, false);
        users.note(one, &session(2), bob, false);
        users.set_locked(one, session(1).expose(), true);
        assert_eq!(users.browsing(one), [bob]);
        assert_eq!(sorted(users.of(&alice)), [one], "still acts as her");
        users.set_locked(one, session(1).expose(), false);
        assert_eq!(users.browsing(one).len(), 2);
        users.remove(one);
        assert!(users.0.lock().locked.is_empty(), "let go with it");
    }

    /// Two sessions of one user on a connection: it acts as them until
    /// both end.
    #[test]
    fn a_user_is_let_go_with_their_last_session_on_a_connection() {
        let users = ConnectionUsers::default();
        let one = ConnectionId::next();
        let alice = principal(1);
        users.note(one, &session(1), alice, false);
        users.note(one, &session(2), alice, false);
        users.forget(session(1).expose());
        assert_eq!(users.of(&alice), [one]);
        users.forget(session(2).expose());
        assert!(users.of(&alice).is_empty());
    }
}
