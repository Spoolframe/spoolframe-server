//! What happened lately, by key: a bounded map of when each key was
//! last marked, for work not done again within a while (a read ahead's
//! look, a failed read's backoff, a disk woken, an account's flush).

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::clock::Clock;

/// Keys marked within the last `within`, at most `most` of them: past
/// that, those older than `within` are forgotten, then all.
#[derive(Debug)]
pub struct Recent<K> {
    within: Duration,
    most: usize,
    clock: Clock,
    marked: Mutex<HashMap<K, Instant>>,
}

impl<K: Hash + Eq> Recent<K> {
    /// Timed by the system's clock.
    pub fn new(within: Duration, most: usize) -> Self {
        Self::with_clock(within, most, Clock::system())
    }

    /// Timed by `clock`.
    pub fn with_clock(within: Duration, most: usize, clock: Clock) -> Self {
        Self {
            within,
            most,
            clock,
            marked: Mutex::default(),
        }
    }

    /// How long ago `at` was, by this one's clock.
    fn since(&self, at: Instant, now: Instant) -> Duration {
        now.saturating_duration_since(at)
    }

    /// Whether `key` was marked within the last `within`.
    pub fn is_recent(&self, key: &K) -> bool {
        let now = self.clock.now();
        self.marked
            .lock()
            .get(key)
            .is_some_and(|at| self.since(*at, now) < self.within)
    }

    /// Mark `key` now.
    pub fn mark(&self, key: K) {
        let now = self.clock.now();
        let mut marked = self.marked.lock();
        self.make_room(&mut marked, &key, now);
        marked.insert(key, now);
    }

    /// Whether `key` is due: not marked within the last `within`. Due,
    /// it is marked now.
    pub fn due(&self, key: K) -> bool {
        self.due_in(key).is_ok()
    }

    /// [`Self::due`], and when not, how long until it is.
    pub fn due_in(&self, key: K) -> Result<(), Duration> {
        self.due_at(key).map(drop)
    }

    /// [`Self::due_in`], and when due, the mark made: what
    /// [`Self::forget_mark`] lets go of.
    pub fn due_at(&self, key: K) -> Result<Instant, Duration> {
        let now = self.clock.now();
        let mut marked = self.marked.lock();
        if let Some(at) = marked.get(&key) {
            let since = self.since(*at, now);
            if since < self.within {
                return Err(self.within - since);
            }
        }
        self.make_room(&mut marked, &key, now);
        marked.insert(key, now);
        Ok(now)
    }

    /// Forget `key`: due again at once.
    pub fn forget(&self, key: &K) {
        self.marked.lock().remove(key);
    }

    /// Forget `key` if its mark is still the one made `at`: a later mark
    /// stays.
    pub fn forget_mark(&self, key: &K, at: Instant) {
        let mut marked = self.marked.lock();
        if marked.get(key) == Some(&at) {
            marked.remove(key);
        }
    }

    fn make_room(&self, marked: &mut HashMap<K, Instant>, key: &K, now: Instant) {
        if marked.len() >= self.most && !marked.contains_key(key) {
            marked.retain(|_, at| self.since(*at, now) < self.within);
            if marked.len() >= self.most {
                marked.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key is due once within its while; another is due on its own.
    #[test]
    fn a_key_is_due_once_within_its_while() {
        let recent = Recent::new(Duration::from_secs(60), 8);
        assert!(recent.due("a"));
        assert!(!recent.due("a"));
        assert!(recent.is_recent(&"a"));
        assert!(recent.due("b"));
        assert!(!recent.is_recent(&"c"));
    }

    /// Past its while, a key is due again.
    #[test]
    fn past_its_while_a_key_is_due_again() {
        let recent = Recent::new(Duration::ZERO, 8);
        recent.mark("a");
        assert!(!recent.is_recent(&"a"));
        assert!(recent.due("a"));
    }

    /// A key forgotten is due again within its while.
    #[test]
    fn a_key_forgotten_is_due_again() {
        let recent = Recent::new(Duration::from_secs(60), 8);
        assert!(recent.due("a"));
        recent.forget(&"a");
        assert!(recent.due("a"));
    }

    /// On a clock moved on, a key waits out the rest of its while.
    #[test]
    fn a_key_not_due_says_how_long_until_it_is() {
        let clock = Clock::default();
        let recent = Recent::with_clock(Duration::from_secs(10), 8, clock.clone());
        assert_eq!(recent.due_in("a"), Ok(()));
        clock.advance(Duration::from_secs(3));
        assert_eq!(recent.due_in("a"), Err(Duration::from_secs(7)));
        clock.advance(Duration::from_secs(7));
        assert_eq!(recent.due_in("a"), Ok(()));
    }

    /// Full, the map forgets rather than grows.
    #[test]
    fn full_it_forgets_rather_than_grows() {
        let recent = Recent::new(Duration::from_secs(60), 2);
        recent.mark(1);
        recent.mark(2);
        recent.mark(3);
        assert!(recent.marked.lock().len() <= 2);
        assert!(recent.is_recent(&3));
    }
}
