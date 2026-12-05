//! What happened lately, by key: a bounded map of when each key was
//! last marked, for work not done again within a while (a read ahead's
//! look, a failed read's backoff, a disk woken).

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Keys marked within the last `within`, at most `most` of them: past
/// that, those older than `within` are forgotten, then all.
#[derive(Debug)]
pub struct Recent<K> {
    within: Duration,
    most: usize,
    marked: Mutex<HashMap<K, Instant>>,
}

impl<K: Hash + Eq> Recent<K> {
    pub fn new(within: Duration, most: usize) -> Self {
        Self {
            within,
            most,
            marked: Mutex::default(),
        }
    }

    /// Whether `key` was marked within the last `within`.
    pub fn is_recent(&self, key: &K) -> bool {
        self.marked
            .lock()
            .get(key)
            .is_some_and(|at| at.elapsed() < self.within)
    }

    /// Mark `key` now.
    pub fn mark(&self, key: K) {
        let mut marked = self.marked.lock();
        self.make_room(&mut marked, &key);
        marked.insert(key, Instant::now());
    }

    /// Whether `key` is due: not marked within the last `within`. Due,
    /// it is marked now.
    pub fn due(&self, key: K) -> bool {
        let mut marked = self.marked.lock();
        if marked
            .get(&key)
            .is_some_and(|at| at.elapsed() < self.within)
        {
            return false;
        }
        self.make_room(&mut marked, &key);
        marked.insert(key, Instant::now());
        true
    }

    /// Forget `key`: due again at once.
    pub fn forget(&self, key: &K) {
        self.marked.lock().remove(key);
    }

    fn make_room(&self, marked: &mut HashMap<K, Instant>, key: &K) {
        if marked.len() >= self.most && !marked.contains_key(key) {
            marked.retain(|_, at| at.elapsed() < self.within);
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
