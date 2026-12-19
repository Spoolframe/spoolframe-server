//! Watch state rules and Home (P1-14, ARCHITECTURE §36): what counts as
//! started and watched, how often progress is written, and what Home
//! shows. Storage is `crate::store::watch`.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{StreamExt, TryStreamExt, stream};
use tracing::Instrument as _;

use spoolframe_catalog::{Catalog, CatalogError, Reach};
use spoolframe_media::Prober;
use spoolframe_protocol::HomeScreen;
use spoolframe_types::{ExternalId, Item, MediaId, MediaKind, Namespace, PlaybackState};

use crate::principal::Principal;
use crate::store::plays::PlayedKind;
use crate::store::watch::{AsOf, TitleRows, TitleSaved, WatchUpdate};
use crate::store::{Store, StoreError};
pub use spoolframe_policy::watch::WatchRules;
use spoolframe_policy::watch::credits_to_end;
use spoolframe_session::connection_id::ConnectionId;

mod browse;
mod next_up;
mod plays;
pub use plays::{Observer, OfflinePlay, Played, Plays, Started};

#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    /// Only movies and episodes have watch state in Phase 1.
    #[error("{0} has no watch state")]
    NotTracked(MediaId),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The item's state was not written: its title's rows kept changing
    /// under the write. Nothing was done; asked again, it is.
    #[error("the watch state of {0} is being changed; try again")]
    Busy(MediaId),
}

impl WatchError {
    /// One caller's copy of an error every caller of a shared walk got
    /// ([`browse`]). A database error cannot be copied: its copy says
    /// what it said, as a database error still.
    fn from_shared(shared: Arc<WatchError>) -> WatchError {
        Arc::try_unwrap(shared).unwrap_or_else(|shared| match &*shared {
            WatchError::NotTracked(id) => WatchError::NotTracked(id.clone()),
            WatchError::Busy(id) => WatchError::Busy(id.clone()),
            WatchError::Catalog(e) => WatchError::Catalog(e.copied()),
            WatchError::Store(e) => {
                WatchError::Store(StoreError::Db(sqlx::Error::Protocol(e.to_string())))
            }
        })
    }
}

/// How long "that key still holds this item" is remembered. A second copy
/// with no state of its own asks at each look; a real re-key waits at most
/// this long to be seen.
const SAME_ITEM_CACHE: Duration = Duration::from_secs(60);

/// How long a show's external ids are kept for its episodes' title keys.
const SHOW_IDS_CACHE: Duration = Duration::from_secs(10 * 60);

/// How many times a title's rows are read again when a write of them
/// finds them changed since ([`Watch::save_as_of`]).
const TITLE_TRIES: usize = 3;

const ROW: usize = 20;
const NEXT_UP_SHOWS: u32 = 20;
/// The most catalog (Plex) lookups one Home load or one show-wide mark
/// has in flight at once: they go out a few at a time, and come back in
/// the order asked, so rows, errors and saves keep their order.
const CATALOG_FETCHES: usize = 8;

/// Whose Next up is cached, whether a paired server's shows are in it
/// (P8-02), and the sources hidden from them as it was made (P9-12,
/// [`crate::catalog::scope::key_now`]).
type NextUpKey = (Principal, bool, String);

/// Next up's walks, kept briefly, and how many times each person's
/// changed: a walk is kept only if no change came while it ran, so one
/// begun before a remove, a block or a save never outlives it.
#[derive(Default)]
struct NextUpWalks {
    kept: HashMap<NextUpKey, (Instant, Vec<Item>)>,
    changes: HashMap<Principal, u64>,
}

impl NextUpWalks {
    /// `principal`'s Next up may differ now.
    fn forget(&mut self, principal: Principal) {
        self.kept.retain(|(cached, ..), _| *cached != principal);
        *self.changes.entry(principal).or_default() += 1;
    }

    fn changes_of(&self, principal: Principal) -> u64 {
        self.changes.get(&principal).copied().unwrap_or_default()
    }
}

pub struct Watch {
    store: Store,
    catalog: Arc<dyn Catalog>,
    prober: Arc<Prober>,
    /// A live setting (P3-10): read at each use.
    rules: parking_lot::RwLock<WatchRules>,
    /// Each (principal, item)'s last progress write, while it is still
    /// within the throttle.
    written: Mutex<HashMap<(Principal, String), Written>>,
    next_up: Mutex<NextUpWalks>,
    /// (Another key, an item): when the catalog last said that the key
    /// holds a copy of the item, so its state is not the item's to take.
    copies: Mutex<HashMap<(MediaId, MediaId), Instant>>,
    /// Each show's external ids, as the catalog last gave them: what its
    /// episodes' title keys are made of, asked once a while rather than at
    /// each progress report.
    show_ids: Mutex<HashMap<MediaId, (Instant, Vec<spoolframe_types::ExternalId>)>>,
    /// Whose state was saved, for whoever mirrors it elsewhere (PX-04):
    /// each one, since every linked user's state syncs (P3-12).
    changed: tokio::sync::broadcast::Sender<WatchChange>,
    /// Libraries walked for a filter or sort by watch state, kept for the
    /// pages after the first ([`browse`]).
    walks: Arc<browse::Walks>,
    /// Each (principal, item)'s last write of a playback's end, in turn: a
    /// stop writing the report it held, and a position saved with no
    /// playback ([`Watch::save_position`]). Without it, a stop that took
    /// its held report before the save could write it after.
    ends: crate::keyed_locks::KeyedLocks,
    /// The paired server's items whose plays this server's start closed
    /// ([`Watch::close_open_plays`]), by whose: a save of one opens no
    /// other play ([`crate::watch::Plays::remote_saved`]). Its first
    /// report forgets it, and so does [`CLOSED_AT_START_FOR`].
    closed_at_start: Mutex<HashMap<(Principal, MediaId), Instant>>,
    /// How many of the next title writes find their rows moved, whatever
    /// the store says: what no test can time.
    #[cfg(test)]
    moves: Mutex<usize>,
}

/// Where a device got to in an item while it had no server (PX-38).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offline {
    /// Where it stopped, if it played.
    pub position: Option<Duration>,
    /// Marked watched (`true`) or unwatched (`false`) there.
    pub watched: Option<bool>,
    /// When, by the device's clock (Unix seconds).
    pub at: i64,
    /// The device's clock now, as it sent this (Unix seconds).
    pub device_now: i64,
}

/// What became of an [`Offline`] state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    /// Written: newer than the server's.
    Applied,
    /// Not written: the server's is as new or newer.
    Older,
    /// Not written: the item has no watch state, or is not there.
    NotTracked,
}

impl From<Synced> for spoolframe_protocol::downloads::OfflineWatchOutcome {
    fn from(synced: Synced) -> Self {
        match synced {
            Synced::Applied => Self::Applied,
            Synced::Older => Self::Older,
            Synced::NotTracked => Self::NotTracked,
        }
    }
}

/// A change to a user's watch state made through [`Watch`], as
/// [`Watch::changes`] tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchChange {
    pub principal: Principal,
    /// What it was of, as asked: a season's or a show's id stands for its
    /// episodes.
    pub items: Vec<MediaId>,
    /// A state was written: what Plex's mirror follows (PX-04).
    pub written: bool,
    /// What clients show of the items may differ now, so the user's other
    /// devices are told: a mark, a hide or unhide, an offline sync, a
    /// playback stopped, or progress that turned.
    pub shown: bool,
    /// The connection it came through, which is not told;
    /// `None` from elsewhere (MCP, the web).
    pub from: Option<ConnectionId>,
}

/// A state written by [`Watch::save_as_of`].
#[derive(Debug, Clone)]
struct Saved {
    /// The row written: the item's own, or its title's copy here (P8-03).
    row: MediaId,
    /// Whether the state as clients see it ([`WatchRules::playback_state`])
    /// turned: into progress, watched, or out of either. A new position
    /// within progress does not.
    turned: bool,
}

/// A progress write, for judging the reports the throttle skips.
#[derive(Debug, Clone)]
struct Written {
    at: Instant,
    /// The item's [`credits_to_end`], as the catalog had them then.
    credits: Option<Duration>,
    /// The row the state was written to: the item's own, or, for a paired
    /// server's copy of a title the user has here, this server's copy's
    /// (P8-03). What the throttle judges and un-hides.
    row: MediaId,
    /// The last report the throttle skipped since: written at the stop
    /// ([`Watch::stopped`]), so a play shorter than the throttle, or the
    /// tail of a longer one, is not lost. Kept past the throttle until then.
    held: Option<Held>,
}

/// A report the throttle skipped: where, and when it came (Unix ms), for
/// a position saved as of a time to be judged against
/// ([`Watch::save_position`]).
#[derive(Debug, Clone, Copy)]
struct Held {
    position: Duration,
    at_ms: i64,
}

/// The oldest a position saved as of a time is taken to be
/// ([`Watch::as_of`]): one that says it is older is written as of this
/// long ago, so a device's wrong count never dates a state years back.
const OLDEST_SAVE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("rules", &self.rules())
            .finish_non_exhaustive()
    }
}

/// Whether `e` is a Plex server that cannot be reached or does not answer
/// properly: one server's trouble, which Home goes on without.
fn is_down(e: &CatalogError) -> bool {
    matches!(
        e,
        CatalogError::Unreachable { .. } | CatalogError::Backend { .. }
    )
}

/// How many saves a listener may fall behind by; one that does is told
/// so, and treats it as a change.
const CHANGES: usize = 256;

/// Whether `id` has a watch state: movies and episodes. A track has its
/// plays alone ([`Plays`]).
pub fn tracked(id: &MediaId) -> bool {
    matches!(id.kind(), MediaKind::Movie | MediaKind::Episode)
}

/// The length an item is judged by: `probed`, the server's own probe of
/// its file, else the catalog's; never a client's. The one length its
/// watch state, its plays and the Playback page all use, tracks included.
pub fn length(probed: Option<Duration>, item: &Item) -> Option<Duration> {
    probed.or(match item {
        Item::Movie(m) => m.duration,
        Item::Episode(e) => e.duration,
        Item::Track(t) => t.duration,
        _ => None,
    })
}

/// The watch state and plays `item` carries: a film's, an episode's or a
/// track's; nothing else has them.
fn playback_mut(item: &mut Item) -> Option<&mut PlaybackState> {
    match item {
        Item::Movie(m) => Some(&mut m.playback),
        Item::Episode(e) => Some(&mut e.playback),
        Item::Track(t) => Some(&mut t.playback),
        _ => None,
    }
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

impl Watch {
    pub fn new(
        store: Store,
        catalog: Arc<dyn Catalog>,
        prober: Arc<Prober>,
        rules: WatchRules,
    ) -> Self {
        Self {
            store,
            catalog,
            prober,
            rules: parking_lot::RwLock::new(rules),
            written: Mutex::default(),
            next_up: Mutex::default(),
            copies: Mutex::default(),
            show_ids: Mutex::default(),
            changed: tokio::sync::broadcast::Sender::new(CHANGES),
            walks: Arc::default(),
            ends: crate::keyed_locks::KeyedLocks::default(),
            closed_at_start: Mutex::default(),
            #[cfg(test)]
            moves: Mutex::new(0),
        }
    }

    /// Its walks by watch state go out of date as `changes` says
    /// (RFC-007): the catalog's.
    #[must_use]
    pub fn following_plex(mut self, changes: Arc<spoolframe_plex::Changes>) -> Self {
        self.walks = Arc::new(browse::Walks::following(changes));
        self
    }

    /// Now, by its store's clock: what the throttle and the caches are
    /// timed by (PX-09).
    fn now(&self) -> Instant {
        self.store.clock().now()
    }

    /// How long ago `at` was, by the same clock.
    fn since(&self, at: Instant) -> Duration {
        self.now().saturating_duration_since(at)
    }

    /// The rules now.
    pub fn rules(&self) -> WatchRules {
        *self.rules.read()
    }

    /// Judge by `rules` from now on (`watch { … }` changed at run time).
    pub fn set_rules(&self, rules: WatchRules) {
        *self.rules.write() = rules;
    }

    /// Fires after each change made through [`Watch`]: a state written,
    /// or one whose items clients show otherwise now.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<WatchChange> {
        self.changed.subscribe()
    }

    /// Tell `change`, when it is one. Nobody listening is fine: nothing
    /// syncs, and no client is connected.
    fn tell(&self, change: WatchChange) {
        if change.written || change.shown {
            let _ = self.changed.send(change);
        }
    }

    /// Record that `principal` is at `position` in `id`. Written at most
    /// once per throttle interval per item, whatever the client sends; a
    /// change of watched state is always written. Told as shown only when
    /// the state as clients see it turned (into progress, or watched),
    /// through connection `from`: a new position within progress is not
    /// worth another device reading the item again.
    pub async fn progress(
        &self,
        principal: Principal,
        id: &MediaId,
        position: Duration,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        if !tracked(id) {
            return Err(WatchError::NotTracked(id.clone()));
        }
        let key = (principal, id.to_string());
        let recent = self
            .written
            .lock()
            .get(&key)
            .cloned()
            .filter(|written| self.since(written.at) < self.rules().throttle);
        if let Some(written) = recent {
            // Within the throttle only a crossing into watched is written,
            // judged on what the last write knew (the row's duration and
            // whether it is watched already, and the item's credits): no
            // catalog or probe work for the many updates in between.
            let stored = self
                .store
                .watch_states(principal, std::slice::from_ref(&written.row))
                .await?;
            let row = stored.get(&written.row);
            let duration = row
                .and_then(|r| r.duration_ms)
                .map(|d| Duration::from_millis(d.max(0) as u64));
            let crossing = self.rules().is_watched(position, duration, written.credits)
                && !row.is_some_and(|r| r.watched);
            if !crossing {
                // Not written, but played: it is back in Continue watching
                // (P1-22). The stop writes it.
                self.store.clear_hidden(principal, &written.row).await?;
                let at_ms = self.store.now_ms();
                if let Some(written) = self.written.lock().get_mut(&key) {
                    written.held = Some(Held { position, at_ms });
                }
                return Ok(());
            }
        }
        let saved = self.write_progress(principal, id, position, None).await?;
        self.tell(WatchChange {
            principal,
            items: vec![id.clone()],
            written: saved.is_some(),
            shown: saved.as_ref().is_some_and(|saved| saved.turned),
            from,
        });
        Ok(())
    }

    /// Write `position` in `id` for `principal`, throttle or not, and
    /// start the throttle from it. Not told: the caller tells.
    ///
    /// With `as_of_ms` (Unix ms), as of then, and only when no state of
    /// the title is newer: `None` when it was not written, and then the
    /// throttle and the report it holds are the newer playback's, and
    /// stay. Written, a report held meanwhile that came after `as_of_ms`
    /// is kept too.
    async fn write_progress(
        &self,
        principal: Principal,
        id: &MediaId,
        position: Duration,
        as_of_ms: Option<i64>,
    ) -> Result<Option<Saved>, WatchError> {
        let key = (principal, id.to_string());
        let found = self.catalog.item(id).await?;
        let duration = self.duration(id, &found.item).await;
        let credits = credits_to_end(&found.markers);
        let watched = self.rules().is_watched(position, duration, credits);
        // The rows' times are whole seconds: the play's own last report
        // may be of the same second, so only a newer state refuses it.
        let at = as_of_ms.map_or(AsOf::Now, |ms| AsOf::NotOlder(ms.div_euclid(1000)));
        let saved = self
            .save_as_of(principal, id, &found, Some(position), duration, watched, at)
            .await?;
        let Some(saved) = saved else {
            return Ok(None);
        };
        // Writes older than the throttle judge nothing more: let them go,
        // so the map holds what is being played now, not every item ever
        // played since the server started. One holding a report waits for
        // its stop.
        let throttle = self.rules().throttle;
        let mut written = self.written.lock();
        written.retain(|_, w| w.held.is_some() || self.since(w.at) < throttle);
        // A report held while this was written, after the time it was
        // written as of, is newer than it.
        let held = written
            .get(&key)
            .and_then(|w| w.held)
            .filter(|held| as_of_ms.is_some_and(|as_of| held.at_ms > as_of));
        written.insert(
            key,
            Written {
                at: self.now(),
                credits,
                row: saved.row.clone(),
                held,
            },
        );
        Ok(Some(saved))
    }

    /// Take in where `principal` got to in `id` on a device with no
    /// server (PX-38): written only when newer than the state the server
    /// has, newest winning whichever device it came from. The device's
    /// clock is set right first: its `at` is moved by how far its clock
    /// is from the server's, and kept no later than now. Watched is
    /// judged by the rules from the position and the item's credits, as
    /// any progress is, or marked as the device says; the throttle does
    /// not apply. Written, it is told as any save is (PX-04's Plex
    /// mirror). Each of `entries` in turn, the items fetched a few ahead:
    /// a failure on one leaves those before it written and none after.
    /// Those written are told, through connection `from`, though a later
    /// one fails.
    pub async fn offline(
        &self,
        principal: Principal,
        entries: Vec<(MediaId, Offline)>,
        from: Option<ConnectionId>,
    ) -> Result<Vec<Synced>, WatchError> {
        let mut fetched = stream::iter(entries)
            .map(|(id, offline)| async move {
                let found = if tracked(&id) {
                    self.served_item(&id).await
                } else {
                    Ok(None)
                };
                (id, offline, found)
            })
            .buffered(CATALOG_FETCHES);
        let mut synced = Vec::new();
        let mut applied = Vec::new();
        let mut failed = None;
        while let Some((id, offline, found)) = fetched.next().await {
            let one = match found {
                Ok(Some(found)) => self.offline_one(principal, &id, &found, offline).await,
                Ok(None) => Ok(Synced::NotTracked),
                Err(e) => Err(e),
            };
            match one {
                Ok(one) => {
                    if one == Synced::Applied {
                        applied.push(id);
                    }
                    synced.push(one);
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let written = !applied.is_empty();
        self.tell(WatchChange {
            principal,
            items: applied,
            written,
            shown: written,
            from,
        });
        failed.map_or(Ok(synced), Err)
    }

    /// [`Watch::offline`] of `offline` in `id`, `found`.
    async fn offline_one(
        &self,
        principal: Principal,
        id: &MediaId,
        found: &spoolframe_catalog::ItemWithChildren,
        offline: Offline,
    ) -> Result<Synced, WatchError> {
        let at = self.store.server_time_of(offline.at, offline.device_now);
        let duration = self.duration(id, &found.item).await;
        let (position, watched) = match (offline.position, offline.watched) {
            (Some(position), marked) => {
                let credits = credits_to_end(&found.markers);
                let judged = self.rules().is_watched(position, duration, credits);
                (Some(position), judged || marked == Some(true))
            }
            // Marked, as `mark` does: its progress starts over.
            (None, Some(marked)) => (None, marked),
            // Nothing to write is newer than nothing.
            (None, None) => return Ok(Synced::Older),
        };
        let written = self
            .save_as_of(
                principal,
                id,
                found,
                position,
                duration,
                watched,
                AsOf::Newer(at),
            )
            .await?;
        Ok(if written.is_some() {
            Synced::Applied
        } else {
            Synced::Older
        })
    }

    /// Item `id`, or `None` when it is gone, another catalog's, or in a
    /// library no longer served: an offline entry's answer alone
    /// (`NotTracked`), never its batch's.
    async fn served_item(
        &self,
        id: &MediaId,
    ) -> Result<Option<spoolframe_catalog::ItemWithChildren>, WatchError> {
        match self.catalog.item(id).await {
            Ok(found) => Ok(Some(found)),
            Err(e) if crate::catalog::unserved(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove the card `id`, a movie or an episode, from `principal`'s
    /// Continue watching or Next up (P1-22). Only that card: the show's
    /// other episodes stay. Its watch state does not change; the next one
    /// written for it clears this.
    pub async fn hide(
        &self,
        principal: Principal,
        id: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        if !tracked(id) {
            return Err(WatchError::NotTracked(id.clone()));
        }
        let found = self.catalog.item(id).await?;
        let title = self.title_key(&found).await;
        self.store.hide_continue(principal, id, &title).await?;
        self.shown(principal, id, from);
        Ok(())
    }

    /// Undo [`Watch::hide`].
    pub async fn unhide(
        &self,
        principal: Principal,
        id: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        if !tracked(id) {
            return Err(WatchError::NotTracked(id.clone()));
        }
        self.store.unhide_continue(principal, id).await?;
        self.shown(principal, id, from);
        Ok(())
    }

    /// `principal`'s playback of `id` stopped, through connection `from`:
    /// where it stopped is their other devices' Resume, so it is told as
    /// shown. The last report the throttle held is written first: without
    /// it, a play shorter than the throttle kept its first report, or
    /// none and the play before it's place. An item with no watch state
    /// has nothing to tell.
    pub async fn stopped(
        &self,
        principal: Principal,
        id: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        if !tracked(id) {
            return Ok(());
        }
        let _end = self.ends.lock(&format!("{principal}:{id}")).await;
        let held = self
            .written
            .lock()
            .get_mut(&(principal, id.to_string()))
            .and_then(|written| written.held.take());
        let saved = match held {
            Some(held) => {
                self.write_progress(principal, id, held.position, None)
                    .await
            }
            None => Ok(None),
        };
        self.tell(WatchChange {
            principal,
            items: vec![id.clone()],
            written: saved.as_ref().is_ok_and(Option::is_some),
            shown: true,
            from,
        });
        saved.map(drop)
    }

    /// Where `principal` stopped in `id`, saved with no playback
    /// (`SavePosition`): what a playback's last report and its
    /// [`Watch::stopped`] write together, for one the server ended before
    /// the app gave it up. Written whatever the throttle, as the stop
    /// writes its held report, and told as shown, as a stop is. An item
    /// with no watch state is `NotTracked`; one the person may not see
    /// fails as the catalog's read of it does.
    ///
    /// Once written, the report the throttle holds for `(principal, id)` is
    /// dropped, whichever playback held it: the map does not say which.
    /// Most often it is the ended playback's own, which an idle expiry
    /// does not write ([`Watch::stopped`] runs only at a `StopPlayback`),
    /// and which a later stop of the item would write over this newer
    /// position. A playback of the same item by the same person on another
    /// device that is still playing loses only the one report held: its
    /// next report, within the throttle or not, holds or writes its place
    /// again. A save that fails (the item is not the person's to see)
    /// changes nothing. It runs in turn with [`Watch::stopped`] for the
    /// same principal and item.
    ///
    /// `as_of_ms` is when the person was there ([`Watch::as_of`], FD-107):
    /// the end of a playback can come late (its app dropped it and the
    /// link stalled), after the item played again, here or on another
    /// device. The position is then written as of that time, and only
    /// when no state of the title is newer: a later report's write, a
    /// stop, a mark, Plex's (PX-04), an offline sync (PX-38). The store
    /// judges it in the write's own transaction, by the rows' own times
    /// (whole seconds), so a restart changes nothing of it. A report the
    /// throttle holds that came after that time is newer too: it is
    /// written in this position's place, as a stop writes it. A card
    /// removed from Continue watching after that time stays removed. Not
    /// written, nothing else changes either: the throttle and the report
    /// it holds are the newer playback's, and nothing is told. With
    /// `None` it is written now, whatever state there is.
    ///
    /// The position written, this one or that report's: `None` when
    /// nothing was.
    pub async fn save_position(
        &self,
        principal: Principal,
        id: &MediaId,
        position: Duration,
        as_of_ms: Option<i64>,
        from: Option<ConnectionId>,
    ) -> Result<Option<Duration>, WatchError> {
        if !tracked(id) {
            return Err(WatchError::NotTracked(id.clone()));
        }
        let _end = self.ends.lock(&format!("{principal}:{id}")).await;
        // A report the throttle holds that came after the time this is
        // saved as of is newer than it, whichever playback sent it: this
        // playback's own last report, sent after the player got to where
        // it stopped, or another's since. It is written in this position's
        // place, as of when it came: a mark or a hide made after it stays.
        // It is the throttle's until that write is made (which lets go of
        // it, and of no report that came later still): one that fails
        // leaves it for a stop.
        let newer = as_of_ms.and_then(|as_of| {
            let written = self.written.lock();
            let entry = written.get(&(principal, id.to_string()))?;
            entry.held.filter(|held| held.at_ms > as_of)
        });
        let (position, as_of_ms) = match newer {
            Some(held) => (held.position, Some(held.at_ms)),
            None => (position, as_of_ms),
        };
        let saved = self
            .write_progress(principal, id, position, as_of_ms)
            .await?;
        self.tell(WatchChange {
            principal,
            items: vec![id.clone()],
            written: saved.is_some(),
            shown: saved.is_some(),
            from,
        });
        Ok(saved.map(|_| position))
    }

    /// Whether this title write finds its rows moved, as a test asked.
    #[cfg(test)]
    fn moved_in_test(&self) -> bool {
        let mut left = self.moves.lock();
        let moved = *left > 0;
        *left = left.saturating_sub(1);
        moved
    }

    /// The time (Unix ms) a position is saved as of, for one the person
    /// was at `ago`: `None` for now. Read when the request comes, before
    /// it waits its turn behind anything, so a state saved while it waits
    /// is newer than it. Never before [`OLDEST_SAVE`] ago.
    pub fn as_of(&self, ago: Duration) -> Option<i64> {
        if ago.is_zero() {
            return None;
        }
        let ago = i64::try_from(ago.min(OLDEST_SAVE).as_millis()).unwrap_or(i64::MAX);
        Some(self.store.now_ms().saturating_sub(ago).max(0))
    }

    /// Tell that what clients show of `id` changed, no state written.
    fn shown(&self, principal: Principal, id: &MediaId, from: Option<ConnectionId>) {
        self.tell(WatchChange {
            principal,
            items: vec![id.clone()],
            written: false,
            shown: true,
            from,
        });
    }

    /// Mark `id` watched or not. Either way its progress starts over.
    /// Told, through connection `from`, as one change of `id`.
    pub async fn mark(
        &self,
        principal: Principal,
        id: &MediaId,
        watched: bool,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        match id.kind() {
            MediaKind::Season | MediaKind::Show => {
                self.mark_episodes(principal, id, watched).await?;
            }
            _ if !tracked(id) => return Err(WatchError::NotTracked(id.clone())),
            _ => {
                let found = self.catalog.item(id).await?;
                let duration = self.duration(id, &found.item).await;
                self.save(principal, id, &found, None, duration, watched)
                    .await?;
            }
        }
        self.tell(WatchChange {
            principal,
            items: vec![id.clone()],
            written: true,
            shown: true,
            from,
        });
        Ok(())
    }

    /// Mark every episode of a season, or of a show's seasons (specials
    /// included), as a client's "mark season watched" means. The state is
    /// kept per episode, as if each were marked: there is none for a
    /// season. Durations are the catalog's, not probed: a show can have
    /// hundreds of files, and a mark does not need the exact length.
    async fn mark_episodes(
        &self,
        principal: Principal,
        id: &MediaId,
        watched: bool,
    ) -> Result<(), WatchError> {
        let found = self.catalog.item(id).await?;
        let mut seasons = Vec::new();
        match found.item {
            Item::Show(_) => {
                for child in &found.children {
                    if let Item::Season(s) = child {
                        seasons.push(s.id.clone());
                    }
                }
            }
            _ => seasons.push(id.clone()),
        }
        let seasons: Vec<_> = stream::iter(seasons)
            .map(|season| async move { self.catalog.item(&season).await })
            .buffered(CATALOG_FETCHES)
            .try_collect()
            .await?;
        let episodes: Vec<(MediaId, Option<Duration>)> = seasons
            .iter()
            .flat_map(|season| season.children.iter())
            .filter_map(|child| match child {
                Item::Episode(e) => Some((e.id.clone(), e.duration)),
                _ => None,
            })
            .collect();
        // Fetched a few ahead, saved one by one in order: a failure on one
        // leaves those before it saved and none after.
        let mut fetched = stream::iter(episodes)
            .map(|(id, duration)| async move {
                let found = self.catalog.item(&id).await;
                (id, duration, found)
            })
            .buffered(CATALOG_FETCHES);
        while let Some((id, duration, found)) = fetched.next().await {
            let episode = found?;
            self.save(principal, &id, &episode, None, duration, watched)
                .await?;
        }
        Ok(())
    }

    async fn save(
        &self,
        principal: Principal,
        id: &MediaId,
        found: &spoolframe_catalog::ItemWithChildren,
        position: Option<Duration>,
        duration: Option<Duration>,
        watched: bool,
    ) -> Result<(), WatchError> {
        self.save_as_of(principal, id, found, position, duration, watched, AsOf::Now)
            .await
            .map(|_| ())
    }

    /// [`Watch::save`], now; or, with `at` (Unix seconds), as of then and
    /// only when newer than the state there is: the row written, the
    /// item's own or its title's copy here (P8-03), and whether it
    /// turned; or `None` when it was not written.
    #[allow(clippy::too_many_arguments)]
    async fn save_as_of(
        &self,
        principal: Principal,
        id: &MediaId,
        found: &spoolframe_catalog::ItemWithChildren,
        position: Option<Duration>,
        duration: Option<Duration>,
        watched: bool,
        at: AsOf,
    ) -> Result<Option<Saved>, WatchError> {
        let media_id = id.clone();
        let title = self.title_key(found).await;
        // Bring over any state this item had under an earlier key first,
        // and for an episode its show's place off Next up.
        self.relink(principal, id, &title).await?;
        // The show's ids, asked once a while (title_key asked them just
        // now): what moves its place off Next up, kept as the show's, and
        // what a finish ends the removed runs of its other copies by.
        let show_ids = match &found.item {
            Item::Episode(e) => {
                let ids = self.show_ids(&e.show_id).await.unwrap_or_default();
                self.relink_next_up(principal, &e.show_id, &ids).await?;
                ids
            }
            _ => Vec::new(),
        };
        let show_id = match &found.item {
            Item::Episode(e) => Some(e.show_id.clone()),
            _ => None,
        };
        // The row is chosen from the title's rows, read here, and written
        // in a transaction of its own that reads them again: when another
        // write changed them between the two, they are read once more.
        let mut tries = 0;
        let (into, before) = loop {
            // One state per title (P8-03): a paired server's copy writes
            // the state of this server's own copy, when the user has one;
            // the title's other states on paired servers' keys are folded
            // into the one written. This server's own copies keep theirs.
            let rows = self.store.title_rows(principal, &title).await?;
            let into = match rows.iter().find(|row| !remote(row)) {
                Some(own) if id.namespace() == Namespace::Federated => own.clone(),
                _ => media_id.clone(),
            };
            let folded: Vec<MediaId> = rows
                .iter()
                .cloned()
                .chain(std::iter::once(media_id.clone()))
                .filter(|row| remote(row) && *row != into)
                .collect();
            let own = into == media_id;
            let update = WatchUpdate {
                media_id: &into,
                // Another copy's row keeps its own show, length and ids:
                // what a paired server says of its copy changes nothing of
                // it.
                show_id: show_id.as_ref().filter(|_| own),
                external_ids: if own { &title } else { &[] },
                show_ids: &show_ids,
                position_ms: position.map(ms),
                duration_ms: duration.map(ms).filter(|_| own),
                watched,
                unhide: true,
            };
            let resolved = TitleRows {
                ids: &title,
                rows: &rows,
            };
            #[cfg(test)]
            let moved = self.moved_in_test();
            #[cfg(not(test))]
            let moved = false;
            let saved = if moved {
                TitleSaved::Moved
            } else {
                self.store
                    .save_title_watch(principal, update, &folded, Some(resolved), at)
                    .await?
            };
            match saved {
                TitleSaved::Written(before) => break (into, before),
                TitleSaved::Older => return Ok(None),
                TitleSaved::Moved if tries < TITLE_TRIES => tries += 1,
                // Not `None`: that says the state there is is newer, and
                // a mark would be answered as made.
                TitleSaved::Moved => return Err(WatchError::Busy(id.clone())),
            }
        };
        // What is next up may have changed, and what a filter by watch
        // state keeps.
        self.next_up.lock().forget(principal);
        self.walks.forget(principal);
        let rules = self.rules();
        let seen = |state: PlaybackState| (state.position.is_some(), state.watched);
        let after = seen(rules.playback_state(position, watched));
        let before = before.map_or((false, false), |row| seen(row.state(&rules)));
        Ok(Some(Saved {
            turned: after != before,
            row: into,
        }))
    }

    /// The duration from the server's own probe, else the catalog's; never
    /// the client's.
    async fn duration(&self, id: &MediaId, item: &Item) -> Option<Duration> {
        let probed = match self.catalog.media_path(id).await {
            Ok(path) => self
                .prober
                .describe(&path)
                .await
                .ok()
                .and_then(|d| d.duration),
            Err(_) => None,
        };
        length(probed, item)
    }

    /// If `id` had state under an earlier key, bring it over (P1-14's
    /// re-linking, for an item a client is looking at). An earlier key is
    /// one that no longer holds the item: a key that still does is a copy
    /// of it, such as the same film in a second library, and keeps its
    /// state. A catalog that cannot say leaves the state where it is, and
    /// the next call asks again.
    pub async fn relink(
        &self,
        principal: Principal,
        id: &MediaId,
        external_ids: &[spoolframe_types::ExternalId],
    ) -> Result<(), WatchError> {
        let media_id = id;
        // The three lookups are reads of separate tables: asked side by
        // side. The moves after them stay in order.
        let (watch, plays, hidden) = tokio::try_join!(
            async {
                if !tracked(id) {
                    return Ok(None);
                }
                self.store
                    .watch_under_another_key(principal, media_id, external_ids)
                    .await
            },
            // Its plays follow it (PX-52), all but those of a copy.
            async {
                if PlayedKind::of(id.kind()).is_none() {
                    return Ok(None);
                }
                self.store
                    .plays_under_another_key(principal, media_id, external_ids)
                    .await
            },
            // A hide follows it too (P1-22).
            self.store
                .hidden_under_another_key(principal, media_id, external_ids),
        )?;
        if let Some(old) = watch
            && self.left(&old, media_id, external_ids).await
        {
            self.store.move_watch(principal, &old, media_id).await?;
        }
        if let Some(old) = plays
            && self.left(&old, media_id, external_ids).await
        {
            self.store.move_plays(principal, &old, media_id).await?;
        }
        if let Some(old) = hidden
            && self.left(&old, media_id, external_ids).await
        {
            self.store.move_hidden(principal, &old, media_id).await?;
        }
        Ok(())
    }

    /// The title `found` is a copy of (P8-03): the ids its state, plays
    /// and hide are kept with, and what its other copies, here or on a
    /// paired server, are matched to it by. Its external ids, and for an
    /// episode its show's, with its season and number
    /// (`tmdb://1396#s1e2`), as two servers' copies of an episode have
    /// their show's ids in common more often than their own. Every write
    /// of a state, a play or a hide keys by this, whichever path made it.
    /// A show the catalog cannot place now adds none.
    pub async fn title_key(
        &self,
        found: &spoolframe_catalog::ItemWithChildren,
    ) -> Vec<spoolframe_types::ExternalId> {
        let mut ids = found.external_ids.clone();
        if let Item::Episode(episode) = &found.item {
            match self.show_ids(&episode.show_id).await {
                Ok(show) => ids.extend(spoolframe_catalog::episode_ids(
                    &show,
                    episode.season,
                    episode.episode,
                )),
                Err(e) => tracing::debug!(
                    show = %episode.show_id,
                    error = %e,
                    "an episode is matched by its own ids alone"
                ),
            }
        }
        ids
    }

    /// Show `id`'s external ids, from the catalog at most once a while.
    async fn show_ids(
        &self,
        id: &MediaId,
    ) -> Result<Vec<spoolframe_types::ExternalId>, CatalogError> {
        let fresh = |at: &Instant| self.since(*at) < SHOW_IDS_CACHE;
        if let Some((_, ids)) = self.show_ids.lock().get(id).filter(|(at, _)| fresh(at)) {
            return Ok(ids.clone());
        }
        let ids = self.catalog.external_ids(id).await?;
        let mut cached = self.show_ids.lock();
        cached.retain(|_, (at, _)| fresh(at));
        cached.insert(id.clone(), (self.now(), ids.clone()));
        Ok(ids)
    }

    /// [`Watch::fill`] for one item, a copy of the title `title`
    /// ([`Watch::title_key`]): with no state of its own, or an older one,
    /// it shows the newest state of its title's other copies (P8-03), so
    /// the film half watched from a paired server resumes here where it
    /// was left, and the other way round.
    pub async fn fill_title(
        &self,
        principal: Principal,
        item: &mut Item,
        title: &[spoolframe_types::ExternalId],
    ) -> Result<(), WatchError> {
        self.fill_titles(principal, &mut [(item, title)]).await
    }

    /// [`Watch::fill_title`] for each of `items`, each with its title, in
    /// two reads however many there are: a search's hits (P8-05).
    pub async fn fill_titles(
        &self,
        principal: Principal,
        items: &mut [(&mut Item, &[ExternalId])],
    ) -> Result<(), WatchError> {
        let mut ids: Vec<ExternalId> = items
            .iter()
            .filter(|(item, _)| tracked(item.id()))
            .flat_map(|(_, title)| title.iter().cloned())
            .collect();
        ids.sort();
        ids.dedup();
        let rows = self.store.title_rows_by_id(principal, &ids).await?;
        // Each item's keys: its title's copies', and its own.
        let keys: Vec<Vec<MediaId>> = items
            .iter()
            .map(|(item, title)| {
                if !tracked(item.id()) {
                    return Vec::new();
                }
                let mut keys: Vec<MediaId> = rows
                    .iter()
                    .filter(|(id, _)| title.contains(id))
                    .map(|(_, key)| key.clone())
                    .collect();
                keys.push(item.id().clone());
                keys.sort();
                keys.dedup();
                keys
            })
            .collect();
        let mut every: Vec<MediaId> = keys.iter().flatten().cloned().collect();
        every.sort();
        every.dedup();
        let states = self.store.watch_states(principal, &every).await?;
        for ((item, _), keys) in items.iter_mut().zip(&keys) {
            let Some(newest) = keys
                .iter()
                .filter_map(|key| states.get(key))
                .max_by_key(|row| row.updated_at)
            else {
                continue;
            };
            if let Some(playback) = playback_mut(item) {
                *playback = newest.state(&self.rules());
            }
        }
        Ok(())
    }

    /// Whether the item `media_id`, with `external_ids`, has left `key`:
    /// the catalog has nothing under it now, or another item (after a
    /// rebuild Plex hands the same keys out again), or it is not a key of
    /// this catalog. It has not if what is under `key` shares an external
    /// id with the item (an episode's show ids, season and number count,
    /// [`Watch::title_key`]). If the catalog cannot say, it has not, for
    /// now.
    ///
    /// A copy on another server (one key a paired server's, P8-03) never
    /// has: a state is never moved between servers' keys, so nothing a
    /// paired server says of its items takes a state from this server's
    /// copy. A title's copies share their state by its key instead
    /// ([`Watch::fill_title`]).
    async fn left(
        &self,
        id: &MediaId,
        media_id: &MediaId,
        external_ids: &[spoolframe_types::ExternalId],
    ) -> bool {
        if media_id.origin() != id.origin() {
            return false;
        }
        let pair = (id.clone(), media_id.clone());
        let fresh = |at: &Instant| self.since(*at) < SAME_ITEM_CACHE;
        if self.copies.lock().get(&pair).is_some_and(fresh) {
            return false;
        }
        let there = match self.catalog.external_ids(id).await {
            // Matched by its show's ids, season and number only: an
            // episode looked at whole.
            Ok(there)
                if id.kind() == MediaKind::Episode
                    && !there.iter().any(|id| external_ids.contains(id)) =>
            {
                match self.catalog.item(id).await {
                    Ok(found) => Ok(self.title_key(&found).await),
                    Err(e) => Err(e),
                }
            }
            there => there,
        };
        match there {
            Ok(there) if there.iter().any(|id| external_ids.contains(id)) => {
                let mut copies = self.copies.lock();
                copies.retain(|_, at| fresh(at));
                copies.insert(pair, self.now());
                false
            }
            Ok(_) | Err(CatalogError::NotFound(_) | CatalogError::ForeignId(_)) => true,
            // In a library removed for now (P3-11): it has not left, and
            // adding the library back finds its state where it was.
            Err(CatalogError::NotServed(_)) => false,
            Err(e) => {
                tracing::warn!(
                    from = %id,
                    to = %media_id,
                    error = %e,
                    "cannot tell whether watch state is to be re-linked; left where it is"
                );
                false
            }
        }
    }

    /// Fill in `principal`'s state on every movie and episode in `items`,
    /// with one lookup for all of them.
    pub async fn fill(
        &self,
        principal: Principal,
        items: &mut [&mut Item],
    ) -> Result<(), WatchError> {
        let ids: Vec<MediaId> = items
            .iter()
            .filter(|i| tracked(i.id()))
            .map(|i| i.id().clone())
            .collect();
        let states = self.store.watch_states(principal, &ids).await?;
        for item in items.iter_mut() {
            let Some(row) = states.get(item.id()) else {
                continue;
            };
            // Only a movie or an episode has a row: `ids` holds no other.
            if let Some(playback) = playback_mut(item) {
                *playback = row.state(&self.rules());
            }
        }
        Ok(())
    }

    /// Set `last_viewed_at` on `items` from `principal`'s watch state:
    /// when it was last saved, by a progress report from any device of
    /// theirs, a mark as watched or unwatched, or a Plex sync with Plex's
    /// own time. Asked for only where a reply carries it; [`Watch::fill`]
    /// leaves it out.
    pub async fn fill_last_viewed(
        &self,
        principal: Principal,
        items: &mut [&mut Item],
    ) -> Result<(), WatchError> {
        let ids: Vec<MediaId> = items
            .iter()
            .filter(|i| tracked(i.id()))
            .map(|i| i.id().clone())
            .collect();
        let states = self.store.watch_states(principal, &ids).await?;
        for item in items.iter_mut() {
            if !tracked(item.id()) {
                continue;
            }
            let at = states.get(item.id()).map(|row| row.updated_at);
            if let Some(playback) = playback_mut(item) {
                playback.last_viewed_at =
                    at.map(spoolframe_types::serde_time::unix_seconds::from_wire);
            }
        }
        Ok(())
    }

    /// A page of what `principal` watched or started, the most recently
    /// first (PX-42's `watch_history`): each item as the catalog has it,
    /// with their state, and how many states there are. An item gone from
    /// the catalog, not served now, or on a Plex server that is down is
    /// left out of the page, as Continue watching leaves it out.
    ///
    /// In a request that hides sources from its person (P9-12), the
    /// page and the count are of what they may see: every state's item
    /// is looked up first, so a hidden one neither takes a place on the
    /// page nor counts.
    pub async fn history(
        &self,
        principal: Principal,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<Item>, u32), WatchError> {
        use crate::catalog::scope::{Seen, seen_now};
        let narrowed = match seen_now() {
            Seen::Everything => false,
            Seen::Without(_) => true,
            // Not even how many: the count is of what may be seen.
            Seen::Nothing => return Ok((Vec::new(), 0)),
        };
        let (mut items, total) = if narrowed {
            let (rows, _) = self.store.watch_history(principal, 0, u32::MAX).await?;
            let seen = self
                .look_up(rows.into_iter().map(|row| row.media_id), "watch history")
                .await?;
            let total = u32::try_from(seen.len()).unwrap_or(u32::MAX);
            let page = seen
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .collect();
            (page, total)
        } else {
            let (rows, total) = self.store.watch_history(principal, offset, limit).await?;
            let items = self
                .look_up(rows.into_iter().map(|row| row.media_id), "watch history")
                .await?;
            (items, total)
        };
        let mut all: Vec<&mut Item> = items.iter_mut().collect();
        self.fill(principal, &mut all).await?;
        Ok((items, total))
    }

    /// The items of `ids` as the catalog has them, in their order, a few
    /// at a time. One gone from the catalog, not served now, or on a Plex
    /// server that is down is left out (logged as left out of `list`).
    async fn look_up(
        &self,
        ids: impl IntoIterator<Item = MediaId>,
        list: &'static str,
    ) -> Result<Vec<Item>, WatchError> {
        Ok(self.look_up_kept(ids, list, false).await?.0)
    }

    /// [`Watch::look_up`]; with `federated`, a paired server's item no
    /// longer available (its pair or library gone) is kept, as the cache
    /// last had it, and named in the second list (P8-03).
    async fn look_up_kept(
        &self,
        ids: impl IntoIterator<Item = MediaId>,
        list: &'static str,
        federated: bool,
    ) -> Result<(Vec<Item>, Vec<MediaId>), WatchError> {
        let ids: Vec<MediaId> = ids.into_iter().collect();
        // At one go: a Plex server's films and episodes in one request.
        let found = self.catalog.items_kept(&ids).await;
        let mut items = Vec::new();
        let mut unavailable = Vec::new();
        for (id, item) in ids.into_iter().zip(found) {
            match item {
                // A paired server's item whose pair or library went stays,
                // as no longer available (P8-02).
                Ok((found, Reach::Gone)) => {
                    if federated {
                        items.push(found);
                        unavailable.push(id);
                    }
                }
                Ok((found, _)) => items.push(found),
                Err(CatalogError::NotFound(_) | CatalogError::NotServed(_)) => {}
                Err(e) if is_down(&e) => {
                    tracing::warn!(item = %id, error = %e, "{list}: left out");
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok((items, unavailable))
    }

    /// `principal`'s home screen, with nothing of a paired server's in
    /// it: for a client that did not name the experimental `federation`
    /// feature (P8-02).
    pub async fn home(&self, principal: Principal) -> Result<HomeScreen, WatchError> {
        self.home_as(principal, false).await
    }

    /// `principal`'s home screen. With `federated` (a client that named
    /// the experimental `federation` feature, P8-02), a paired server's
    /// items are in Continue watching and Next up as the server's own are,
    /// and those no longer available (their pair or library gone) stay,
    /// listed as such; without, none of them is, and the rows fill with
    /// the server's own as if it had no pairs.
    pub async fn home_as(
        &self,
        principal: Principal,
        federated: bool,
    ) -> Result<HomeScreen, WatchError> {
        // Cards removed (P1-22): movies and episodes, each by its own id.
        let hidden = self.store.hidden(principal).await?;
        let min = ms(self.rules().started_after);
        // The three rows at once: none needs another, and each reads the
        // store and then the catalog, a wave of Plex requests or more.
        let continuing = async {
            // As many more as are hidden, so the row stays full.
            let wanted = (ROW + hidden.len()) as u32;
            let ids: Vec<MediaId> = self
                .store
                .in_progress(principal, min, wanted, federated)
                .await?
                .into_iter()
                .map(|row| row.media_id)
                .filter(|id| !hidden.contains(id))
                .collect();
            // An item gone from the catalog, or in a library not served
            // now, drops out of the row; so does one whose Plex server is
            // down (P3-11), until it is back, while the others still show.
            self.look_up_kept(ids, "Continue watching", federated).await
        }
        .instrument(tracing::info_span!(target: "spoolframe_perf", "home.continue"));
        let recently_added =
            async { Ok::<_, WatchError>(self.catalog.recently_added(ROW as u32).await?) }
                .instrument(tracing::info_span!(target: "spoolframe_perf", "home.recently_added"));
        let ((mut continue_watching, mut unavailable), mut next_up, recently_added) = tokio::try_join!(
            continuing,
            self.next_up(principal, federated),
            recently_added
        )?;
        continue_watching.truncate(ROW);
        unavailable.retain(|id| continue_watching.iter().any(|item| item.id() == id));
        // One row per show: while an episode of a show is in progress, the
        // show is in Continue watching and has nothing in Next up. Every
        // episode in progress counts, not only the ones the row has room
        // for, but not one removed: its card is not there to hold the
        // show. Judged here, after the cache, so an episode just started,
        // or a card just removed, shows at once.
        let shows: Vec<MediaId> = next_up
            .iter()
            .filter_map(|item| match item {
                Item::Episode(e) => Some(e.show_id.clone()),
                _ => None,
            })
            .collect();
        let started: HashSet<MediaId> = self
            .store
            .in_progress_in_shows(principal, min, &shows)
            .await?
            .into_iter()
            .filter(|row| !hidden.contains(&row.media_id))
            .filter_map(|row| row.show_id)
            .collect();
        // A removed Next up episode stays out until it is watched, which
        // moves Next up past it.
        next_up.retain(|item| match item {
            Item::Episode(e) => !hidden.contains(&e.id) && !started.contains(&e.show_id),
            _ => true,
        });
        let mut home = HomeScreen {
            continue_watching,
            next_up,
            recently_added,
            unavailable,
            servers: Vec::new(),
        };
        let mut all: Vec<&mut Item> = home
            .continue_watching
            .iter_mut()
            .chain(home.next_up.iter_mut())
            .chain(home.recently_added.iter_mut())
            .collect();
        self.fill(principal, &mut all).await?;
        Ok(home)
    }

    /// For each show with an episode watched or in progress lately, the
    /// episode after the one watched most recently. It walks the
    /// show through the catalog, so it covers recent shows only, and is
    /// cached briefly.
    /// A paired server's shows only when `federated` (P8-02).
    #[tracing::instrument(
        target = "spoolframe_perf",
        name = "home.next_up",
        skip_all,
        fields(kept = false, shows = tracing::field::Empty)
    )]
    async fn next_up(
        &self,
        principal: Principal,
        federated: bool,
    ) -> Result<Vec<Item>, WatchError> {
        let key = (principal, federated, crate::catalog::scope::key_now());
        let changes = {
            let walks = self.next_up.lock();
            if let Some((at, items)) = walks.kept.get(&key)
                && self.since(*at) < self.rules().next_up_cache
            {
                tracing::Span::current().record("kept", true);
                return Ok(items.clone());
            }
            walks.changes_of(principal)
        };
        let since = self.store.now() - self.rules().next_up_window.as_secs() as i64;
        let shows = self.next_up_shows(principal, since, federated).await?;
        tracing::Span::current().record("shows", shows.len());
        let mut next = Vec::new();
        let mut found = stream::iter(shows)
            .map(|show_id| async move {
                let episode = self.next_in_show(principal, &show_id).await;
                (show_id, episode)
            })
            .buffered(CATALOG_FETCHES);
        while let Some((show_id, episode)) = found.next().await {
            match episode {
                Ok(Some(episode)) => next.push(episode),
                Ok(None) => {}
                Err(WatchError::Catalog(e)) if is_down(&e) => {
                    tracing::warn!(show = %show_id, error = %e, "Next up: left out");
                }
                Err(e) => return Err(e),
            }
        }
        // Kept only if nothing changed while it ran: a walk begun before a
        // change would hold the old row for the cache's whole life.
        let mut walks = self.next_up.lock();
        if walks.changes_of(principal) == changes {
            walks.kept.insert(key, (self.now(), next.clone()));
        }
        drop(walks);
        Ok(next)
    }

    /// The episode after episode `item` for `principal`, as
    /// `NextEpisode` asks: the one right after it, or with `unwatched` the
    /// first after it they have not watched. Specials are first in the
    /// order with `specials`, as a show lists its seasons, and out of it
    /// otherwise. `None` at the show's end, and for an episode not in the
    /// order (a special, without them).
    pub async fn episode_after(
        &self,
        principal: Principal,
        item: &MediaId,
        unwatched: bool,
        specials: bool,
    ) -> Result<Option<Item>, WatchError> {
        let found = self.catalog.item(item).await?;
        let Item::Episode(episode) = &found.item else {
            return Err(WatchError::NotTracked(item.clone()));
        };
        let episodes = self.catalog.episodes(&episode.show_id).await?;
        let run = show_run(episodes, specials);
        let Some(at) = run.iter().position(|e| e.id() == item) else {
            return Ok(None);
        };
        let after: Vec<Item> = run.into_iter().skip(at + 1).collect();
        if !unwatched {
            return Ok(after.into_iter().next());
        }
        let watched = self.watched_of(principal, &after).await?;
        Ok(after.into_iter().find(|e| !watched.contains(e.id())))
    }

    /// Where show `show`'s Continue goes for `principal`, as `ShowNext`
    /// asks: the first episode in progress, else the first they have not
    /// watched, specials left out. `None` when every one is watched.
    pub async fn show_next(
        &self,
        principal: Principal,
        show: &MediaId,
    ) -> Result<Option<Item>, WatchError> {
        let run = show_run(self.catalog.episodes(show).await?, false);
        let ids: Vec<MediaId> = run.iter().map(|e| e.id().clone()).collect();
        let states = self.store.watch_states(principal, &ids).await?;
        let rules = self.rules();
        let started = |id: &MediaId| {
            states
                .get(id)
                .is_some_and(|row| row.state(&rules).position.is_some())
        };
        let watched = |id: &MediaId| states.get(id).is_some_and(|row| row.watched);
        let at = ids
            .iter()
            .position(started)
            .or_else(|| ids.iter().position(|id| !watched(id)));
        Ok(at.and_then(|at| run.into_iter().nth(at)))
    }

    /// Which of `items` `principal` has watched, by id.
    async fn watched_of(
        &self,
        principal: Principal,
        items: &[Item],
    ) -> Result<HashSet<MediaId>, WatchError> {
        let ids: Vec<MediaId> = items.iter().map(|e| e.id().clone()).collect();
        let states = self.store.watch_states(principal, &ids).await?;
        Ok(states
            .into_iter()
            .filter(|(_, row)| row.watched)
            .map(|(id, _)| id)
            .collect())
    }

    async fn next_in_show(
        &self,
        principal: Principal,
        show: &MediaId,
    ) -> Result<Option<Item>, WatchError> {
        let watched = self.store.watched_in_show(principal, show).await?;
        if watched.is_empty() {
            // Only in progress: that episode is in Continue watching.
            return Ok(None);
        }
        // All of them at once: one request to Plex, not one per season.
        let episodes = match self.catalog.episodes(show).await {
            Ok(episodes) => show_run(episodes, false),
            Err(CatalogError::NotFound(_) | CatalogError::NotServed(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // The most recently watched, not the furthest: a rewatch (or a
        // show picked up again from the middle) goes on from where the
        // person is, as Plex's On Deck does. A season marked watched at
        // once ties; the later episode wins.
        let Some((_, latest)) = episodes
            .iter()
            .enumerate()
            .filter_map(|(i, e)| watched.get(e.id()).map(|at| (*at, i)))
            .max()
        else {
            return Ok(None);
        };
        let Some(next) = episodes.into_iter().nth(latest + 1) else {
            return Ok(None);
        };
        // Started already: it is in Continue watching, never in both rows.
        let id = next.id().clone();
        let started = self
            .store
            .watch_states(principal, std::slice::from_ref(&id))
            .await?
            .get(&id)
            .is_some_and(|row| row.state(&self.rules()).position.is_some());
        Ok((!started).then_some(next))
    }
}

/// Whether `key` is a paired server's item's.
fn remote(key: &MediaId) -> bool {
    key.namespace() == Namespace::Federated
}

/// The paired server `id` is from, if it is one's (P8-02): `None` for this
/// server's own.
/// A show's run, of its `episodes` (the catalog's), by season and number.
/// With `specials`, the specials (season 0) come first, as the show lists
/// them; without, they are not part of it. Next up and binge-ahead (PX-37)
/// go on along the run without them.
pub fn show_run(mut episodes: Vec<Item>, specials: bool) -> Vec<Item> {
    episodes.retain(|e| matches!(e, Item::Episode(e) if specials || e.season > 0));
    episodes.sort_by_key(|e| match e {
        Item::Episode(e) => (e.season, e.episode),
        _ => (u32::MAX, u32::MAX),
    });
    episodes
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_helpers;
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests;
