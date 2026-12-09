//! Who each connection acts as: the users of the sessions it made
//! requests with, by its stable id. A connection carries any number of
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

use crate::principal::Principal;

#[derive(Debug, Clone, Default)]
pub(crate) struct ConnectionUsers(Arc<Mutex<Users>>);

#[derive(Debug, Default)]
struct Users {
    /// Each connection's sessions, and whose each is.
    sessions: HashMap<usize, HashMap<String, Principal>>,
    /// The connections each user acts on: what is asked most.
    connections: HashMap<Principal, HashSet<usize>>,
    /// The sessions locked on each connection, by connection and token.
    locked: HashSet<(usize, String)>,
}

impl Users {
    fn set_locked(&mut self, id: usize, session: &str, locked: bool) {
        if locked {
            self.locked.insert((id, session.to_owned()));
        } else {
            self.locked.remove(&(id, session.to_owned()));
        }
    }

    /// Connection `id` no longer acts as `principal` through one session;
    /// it still does if another of its sessions is theirs.
    fn let_go(&mut self, id: usize, principal: Principal) {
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
    pub(crate) fn note(&self, id: usize, session: &SessionId, principal: Principal, locked: bool) {
        let mut users = self.0.lock();
        users.set_locked(id, &session.0, locked);
        let before = users
            .sessions
            .entry(id)
            .or_default()
            .insert(session.0.clone(), principal);
        users.connections.entry(principal).or_default().insert(id);
        if let Some(before) = before.filter(|before| *before != principal) {
            users.let_go(id, before);
        }
    }

    /// `session` is now locked on connection `id`, or unlocked.
    pub(crate) fn set_locked(&self, id: usize, session: &str, locked: bool) {
        self.0.lock().set_locked(id, session, locked);
    }

    /// Let go of `session`, which has ended, on every connection.
    pub(crate) fn forget(&self, session: &str) {
        let mut users = self.0.lock();
        users.locked.retain(|(_, s)| s != session);
        let gone: Vec<(usize, Principal)> = users
            .sessions
            .iter_mut()
            .filter_map(|(id, sessions)| sessions.remove(session).map(|p| (*id, p)))
            .collect();
        for (id, principal) in gone {
            users.let_go(id, principal);
        }
    }

    /// Connection `id` closed.
    pub(crate) fn remove(&self, id: usize) {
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
    pub(crate) fn who(&self, id: usize) -> Vec<Principal> {
        let users = self.0.lock();
        let Some(sessions) = users.sessions.get(&id) else {
            return Vec::new();
        };
        let who: HashSet<Principal> = sessions.values().copied().collect();
        who.into_iter().collect()
    }

    /// The users connection `id` may browse as now: those with a session
    /// there that is not locked.
    pub(crate) fn browsing(&self, id: usize) -> Vec<Principal> {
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
    pub(crate) fn all(&self) -> Vec<usize> {
        self.0.lock().sessions.keys().copied().collect()
    }

    /// The connections that act as `principal`.
    pub(crate) fn of(&self, principal: &Principal) -> Vec<usize> {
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
pub(crate) async fn forget_ended_sessions(auth: crate::auth::Auth, users: ConnectionUsers) {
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
        SessionId(format!("session-{n}"))
    }

    fn sorted(mut ids: Vec<usize>) -> Vec<usize> {
        ids.sort_unstable();
        ids
    }

    /// Each user's connections, and none once they close.
    #[test]
    fn a_user_s_connections_are_those_with_a_session_of_theirs() {
        let users = ConnectionUsers::default();
        let (alice, bob) = (principal(1), principal(2));
        users.note(1, &session(1), alice, false);
        users.note(2, &session(2), bob, false);
        users.note(2, &session(3), alice, false);
        assert_eq!(sorted(users.of(&alice)), [1, 2]);
        users.remove(2);
        assert_eq!((users.of(&alice), users.of(&bob)), (vec![1], vec![]));
    }

    /// A connection signed out as alice and in as bob acts as bob alone.
    #[test]
    fn a_session_that_ended_is_let_go_on_its_connection() {
        let users = ConnectionUsers::default();
        let (alice, bob) = (principal(1), principal(2));
        users.note(1, &session(1), alice, false);
        users.forget(&session(1).0);
        users.note(1, &session(2), bob, false);
        assert_eq!(
            (users.of(&alice), users.of(&bob), users.who(1)),
            (vec![], vec![1], vec![bob])
        );
    }

    /// A session locked on its connection is not browsed as there, nor
    /// on another connection it is locked on; unlocked, it is again.
    #[test]
    fn a_locked_session_is_not_browsed_as() {
        let users = ConnectionUsers::default();
        let (alice, bob) = (principal(1), principal(2));
        users.note(1, &session(1), alice, false);
        users.note(1, &session(2), bob, false);
        users.set_locked(1, &session(1).0, true);
        assert_eq!(users.browsing(1), [bob]);
        assert_eq!(sorted(users.of(&alice)), [1], "still acts as her");
        users.set_locked(1, &session(1).0, false);
        assert_eq!(users.browsing(1).len(), 2);
        users.remove(1);
        assert!(users.0.lock().locked.is_empty(), "let go with it");
    }

    /// Two sessions of one user on a connection: it acts as them until
    /// both end.
    #[test]
    fn a_user_is_let_go_with_their_last_session_on_a_connection() {
        let users = ConnectionUsers::default();
        let alice = principal(1);
        users.note(1, &session(1), alice, false);
        users.note(1, &session(2), alice, false);
        users.forget(&session(1).0);
        assert_eq!(users.of(&alice), [1]);
        users.forget(&session(2).0);
        assert!(users.of(&alice).is_empty());
    }
}
