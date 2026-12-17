//! Which keys this server is pairing with now, and which it is telling it
//! unpaired: a notice that this server unpaired is not sent to a server
//! it is pairing with meanwhile. Nothing here waits: a pairing never waits
//! on a notice, nor a notice on a pairing, so two servers redeeming each
//! other's links at once are never held up by each other.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The keys (hex) being paired with or told, and how.
#[derive(Debug, Default)]
pub(super) struct PairingKeys {
    keys: parking_lot::Mutex<HashMap<String, Key>>,
}

/// One key's pairings under way, and the notices being sent to it.
#[derive(Debug, Default)]
struct Key {
    pairings: usize,
    /// Each notice's mark: set once a pairing with the key begins.
    tellings: Vec<Arc<AtomicBool>>,
}

impl Key {
    fn idle(&self) -> bool {
        self.pairings == 0 && self.tellings.is_empty()
    }
}

impl PairingKeys {
    /// A pairing with `key` begins, by link here or by an invite of this
    /// server's: every notice being sent to it is spoiled. It is under
    /// way until the guard drops.
    pub(super) fn pairing(self: &Arc<Self>, key: &str) -> PairingGuard {
        let mut keys = self.keys.lock();
        let entry = keys.entry(key.to_owned()).or_default();
        entry.pairings += 1;
        for telling in &entry.tellings {
            telling.store(true, Ordering::Release);
        }
        PairingGuard {
            keys: self.clone(),
            key: key.to_owned(),
        }
    }

    /// A notice that this server unpaired is to be sent to `key`: `None`
    /// while a pairing with it is under way, as the notice could meet the
    /// new pair.
    pub(super) fn telling(self: &Arc<Self>, key: &str) -> Option<TellingGuard> {
        let mut keys = self.keys.lock();
        let entry = keys.entry(key.to_owned()).or_default();
        if entry.pairings > 0 {
            return None;
        }
        let spoiled = Arc::new(AtomicBool::new(false));
        entry.tellings.push(spoiled.clone());
        Some(TellingGuard {
            keys: self.clone(),
            key: key.to_owned(),
            spoiled,
        })
    }

    fn release(&self, key: &str, telling: Option<&Arc<AtomicBool>>) {
        let mut keys = self.keys.lock();
        let Some(entry) = keys.get_mut(key) else {
            return;
        };
        match telling {
            Some(telling) => entry.tellings.retain(|t| !Arc::ptr_eq(t, telling)),
            None => entry.pairings = entry.pairings.saturating_sub(1),
        }
        if entry.idle() {
            keys.remove(key);
        }
    }
}

/// A pairing under way with a key, until dropped.
#[derive(Debug)]
pub(super) struct PairingGuard {
    keys: Arc<PairingKeys>,
    key: String,
}

impl Drop for PairingGuard {
    fn drop(&mut self) {
        self.keys.release(&self.key, None);
    }
}

/// A notice being sent to a key, until dropped.
#[derive(Debug)]
pub(super) struct TellingGuard {
    keys: Arc<PairingKeys>,
    key: String,
    spoiled: Arc<AtomicBool>,
}

impl TellingGuard {
    /// Whether a pairing with the key began since the notice did: then
    /// it is not sent.
    pub(super) fn spoiled(&self) -> bool {
        self.spoiled.load(Ordering::Acquire)
    }
}

impl Drop for TellingGuard {
    fn drop(&mut self) {
        self.keys.release(&self.key, Some(&self.spoiled));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_under_way_holds_a_notice_off() {
        let keys = Arc::new(PairingKeys::default());
        let pairing = keys.pairing("k");
        assert!(keys.telling("k").is_none());
        assert!(keys.telling("other").is_some());
        drop(pairing);
        assert!(keys.telling("k").is_some());
    }

    #[test]
    fn a_pairing_begun_meanwhile_spoils_a_notice() {
        let keys = Arc::new(PairingKeys::default());
        let telling = keys.telling("k").unwrap();
        assert!(!telling.spoiled());
        let pairing = keys.pairing("k");
        assert!(telling.spoiled());
        drop((pairing, telling));
        assert!(keys.keys.lock().is_empty(), "nothing is kept once idle");
    }
}
