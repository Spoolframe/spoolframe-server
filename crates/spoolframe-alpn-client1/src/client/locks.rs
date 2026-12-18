//! Profile locks (P2-08): which of a connection's sessions need their PIN
//! entered again.

use super::*;

/// Which sessions on one connection need their user's PIN, and which are
/// unlocked (P2-08). Kept per connection: a new connection starts locked,
/// whatever an earlier one unlocked. Its keys are the sessions themselves
/// (a `SessionId`, never a copy of the token's text), and its `Debug`
/// shows only how many of each it holds.
#[derive(Default)]
pub(super) struct Locks {
    /// Each session looked up on this connection: whether its device asks
    /// for its user's PIN.
    pub(super) needs_pin: HashMap<SessionId, bool>,
    unlocked: std::collections::HashSet<SessionId>,
    /// The explicitly selected foreground profile. Background requests
    /// never change it or invalidate its PIN unlock.
    pub(super) active: Option<SessionId>,
    /// How many times the foreground profile was switched from one to
    /// another: an unlock or a PIN switch that began before a switch does
    /// not count after it.
    pub(super) generation: u64,
}

impl std::fmt::Debug for Locks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Locks")
            .field("sessions", &self.needs_pin.len())
            .field("unlocked", &self.unlocked.len())
            .field("active", &self.active.is_some())
            .field("generation", &self.generation)
            .finish()
    }
}

impl Locks {
    pub(super) fn knows(&self, session: &SessionId) -> bool {
        self.needs_pin.contains_key(session)
    }

    pub(super) fn learn(&mut self, session: &SessionId, needs_pin: bool) {
        self.needs_pin.insert(session.clone(), needs_pin);
    }

    pub(super) fn locked(&self, session: &SessionId) -> bool {
        self.needs_pin.get(session) == Some(&true) && !self.unlocked.contains(session)
    }

    /// Background and foreground requests obey the same PIN check.
    pub(super) fn use_session(&mut self, session: &SessionId) -> Result<(), Error> {
        if self.locked(session) {
            return Err(Error::ProfileLocked);
        }
        Ok(())
    }

    /// Make `session` the foreground profile. Only a switch from another
    /// profile is a new generation: the first one opened on a connection
    /// takes no profile away, so an unlock it beside still counts.
    pub(super) fn activate(&mut self, session: &SessionId) {
        if self.active.as_ref() != Some(session) {
            if self.active.is_some() {
                self.generation += 1;
            }
            self.unlocked.retain(|unlocked| unlocked == session);
            self.active = Some(session.clone());
        }
    }

    pub(super) fn unlock(&mut self, session: &SessionId) {
        self.unlocked.insert(session.clone());
    }

    /// Keep nothing of `session`, which has ended.
    pub(super) fn forget(&mut self, session: &SessionId) {
        self.needs_pin.remove(session);
        self.unlocked.remove(session);
        if self.active.as_ref() == Some(session) {
            self.active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ended session leaves nothing in a connection's locks: a paired
    /// server's connection, kept for many plays, does not grow with them
    /// (P8-04).
    #[test]
    fn a_forgotten_session_leaves_nothing_in_the_locks() {
        let mut locks = Locks::default();
        let session = SessionId::from("s");
        locks.learn(&session, true);
        locks.activate(&session);
        locks.unlock(&session);
        locks.forget(&session);
        assert!(!locks.knows(&session));
        assert!(locks.needs_pin.is_empty() && locks.unlocked.is_empty());
        assert_eq!(locks.active, None);
    }

    /// The first profile opened on a connection leaves no other: an unlock
    /// begun before it still counts. A switch from one profile to another
    /// is a new generation.
    #[test]
    fn only_a_switch_from_another_profile_is_a_new_generation() {
        let mut locks = Locks::default();
        let (alice, bob) = (SessionId::from("a"), SessionId::from("b"));
        locks.activate(&alice);
        assert_eq!(locks.generation, 0);
        locks.activate(&bob);
        assert_eq!(locks.generation, 1);
    }

    /// A connection's state, locks and all, can be logged without its
    /// sessions' tokens.
    #[test]
    fn the_locks_debug_names_no_session() {
        let mut locks = Locks::default();
        let session = SessionId::from("token-0123456789");
        locks.learn(&session, true);
        locks.activate(&session);
        locks.unlock(&session);
        let shown = format!("{locks:?}");
        assert!(!shown.contains("token-0123456789"), "{shown}");
    }
}
