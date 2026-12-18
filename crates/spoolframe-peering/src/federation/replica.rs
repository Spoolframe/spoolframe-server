//! The side a library is shared with (P8-02): this server dials each
//! paired server, asks what it shares, and syncs each library into its
//! cache ([`super::cache`]).
//!
//! It syncs on connecting (at start, and each time the connection is made
//! again), then every `federation.sync_interval_secs` (an hour by
//! default, a live setting), when an admin asks
//! ([`Federation::refresh`]), and when the origin says what it shares
//! with this server changed ([`Notices`]: at most once per
//! [`SHARES_CHANGED_EVERY`]). An origin is online while a connection to
//! it is open; one that cannot be dialled is tried again later, less
//! often each time. A library the origin no longer lists, or refuses as
//! not shared, is dropped from the cache, keeping the items a user here
//! holds, flagged unavailable.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use spoolframe_federation::{DialError, Dialed, Pages};
use spoolframe_protocol::federation::{
    SHARES_CHANGED_EVERY, Standing, SyncLibrary, SyncMode, SyncPage, server_name,
};
use spoolframe_protocol::{EndpointKey, ServerId};
use spoolframe_types::{LibraryId, MediaId};

use super::exposure::WEEK_DAYS;
use super::{Federation, peer_addr};
use crate::store::StoreError;
use crate::store::federation::{PeerId, PeerRecord};
use crate::store::federation_cache::{CacheSynced, FileLimits, OriginLimits, UnreadableLibrary};
use crate::store::federation_tokens::DAY;

/// How often the replica looks at its pairs: whether each is connected,
/// and due a sync.
const TICK: Duration = Duration::from_secs(15);

/// The first wait before dialling an origin again after it could not be
/// reached; doubled at each failure, to at most [`MAX_RETRY`].
pub(super) const FIRST_RETRY: Duration = Duration::from_secs(30);
pub(super) const MAX_RETRY: Duration = Duration::from_secs(30 * 60);

/// The most posters fetched from an origin at one tick, and how many at
/// once (M5): a first sync of a big library is fetched over a few minutes,
/// within the origin's pace, and never holds the sync lock.
const POSTER_SWEEP: u32 = 200;
const POSTER_FETCHES: usize = 6;

/// How long one pair's poster sweep may take, its fetches together: the
/// next tick fetches the rest.
const SWEEP_WAIT: Duration = Duration::from_secs(5 * 60);

/// How many pairs are dialled and synced at once: one that stops
/// answering holds its own place, not the others' (C8-05).
const PAIRS_AT_ONCE: usize = 4;

/// How long one pair's sync may take, every library together (C8-05):
/// each page comes within its own wait, but 2,000 of them, each just
/// inside it, would hold the pair's place for more than a day. The
/// dialled side's bound on sending an answer is the same constant.
pub const SYNC_BUDGET: Duration = spoolframe_federation::SYNC_WAIT;

/// The default time between two syncs of a pair.
pub const DEFAULT_SYNC_EVERY: Duration = Duration::from_secs(3600);

/// How much one sync, and one origin, may put in the cache (H1): an
/// origin that answers without end, or with more than the settings allow
/// (P8-04), is cut off, and its cache stays as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncLimits {
    /// Pages in one library's answer.
    pub pages: u64,
    /// Items, and ids of items gone, in one library's answer.
    pub items: u64,
    /// Items of one origin's in the cache, every library together.
    pub origin_items: u64,
    /// Bytes of one library's answer, its items as the cache keeps them
    /// (JSON, every character escaped as it is there): counted as each
    /// page is staged, so one past it ends the sync at that page (C8-02).
    pub bytes: u64,
    /// Bytes of one origin's items in the cache, every library together.
    pub origin_bytes: u64,
}

/// Where a sync's pages come from: a pair's answer, or a test's.
pub(crate) trait PageSource {
    async fn next_page(&mut self) -> Result<Option<SyncPage>, DialError>;
}

impl PageSource for Pages {
    async fn next_page(&mut self) -> Result<Option<SyncPage>, DialError> {
        self.next().await
    }
}

/// Why syncing a pair did not go through.
#[derive(Debug, thiserror::Error)]
pub enum ReplicaError {
    #[error("no paired server {0:?}")]
    NoSuchPeer(PeerId),
    /// The other server could not be reached, or stopped answering.
    #[error(transparent)]
    Dial(#[from] DialError),
    /// It does not pair with this server any more, or holds this one's
    /// new key.
    #[error("the other server does not pair with this one now ({0:?})")]
    NotPaired(Standing),
    /// The pair's key answered under another server id than the pair's
    /// (C8-06): refused, as an incoming hello is.
    #[error("the paired server's key answered as another server, {0:?}")]
    OtherServer(String),
    /// The pair moved to another key, or ended, while it was dialled or
    /// synced (C8-01): what came from the old key is not kept.
    #[error("the pair moved to another key, or ended, meanwhile")]
    Moved,
    /// A library's answer went past a limit ([`SyncLimits`]): it is not
    /// kept.
    #[error("the answer has more {what} than the {limit} kept")]
    TooLarge { what: &'static str, limit: u64 },
    /// The sync took longer than [`SYNC_BUDGET`]: what it read of the
    /// library it was on is not kept.
    #[error("the sync took longer than its {0:?}")]
    TooSlow(Duration),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ReplicaError {
    /// What went wrong, as a span's `outcome` says it: a fixed word.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            ReplicaError::NoSuchPeer(_) => "unpaired",
            ReplicaError::Dial(e) => super::dial_kind(e),
            ReplicaError::NotPaired(_) => "not_paired",
            ReplicaError::OtherServer(_) => "other_server",
            ReplicaError::Moved => "moved",
            ReplicaError::TooLarge { .. } => "too_large",
            ReplicaError::TooSlow(_) => "too_slow",
            ReplicaError::Store(_) => "store",
        }
    }
}

/// What the replica keeps of each pair between ticks: of the key it was
/// last tended at, as a new key starts afresh. Its times are the server's
/// [`Clock`](spoolframe_kernel::clock::Clock)'s, read as each attempt ends, not as it
/// began (X8-05): an attempt that fails after its wait's worth of time
/// would otherwise have used its wait up before it ended, and be made
/// again at the next tick.
#[derive(Debug)]
pub(super) struct Tended {
    /// The key; `None` before the first.
    pub(super) endpoint: Option<EndpointKey>,
    pub(super) last_sync: Option<Instant>,
    /// No dial nor sync before then: one failed, or the pair could not be
    /// reached.
    pub(super) retry_at: Instant,
    pub(super) failures: u32,
}

impl Tended {
    /// Nothing tended yet, as of `now`: due at once.
    pub(super) fn at(now: Instant) -> Self {
        Self {
            endpoint: None,
            last_sync: None,
            retry_at: now,
            failures: 0,
        }
    }

    /// Another failure, ending at `now`: no dial nor sync for a while
    /// from then, longer each time.
    fn failed(&mut self, now: Instant) -> Duration {
        self.failures += 1;
        let wait = retry_after(self.failures);
        self.retry_at = now + wait;
        wait
    }
}

/// The pairs that said what they share with this server changed
/// ([`SharesChanged`](spoolframe_protocol::federation::PeerRequest::SharesChanged)),
/// by pair id: each sets off a sync at the replica's next look, at most one
/// per [`SHARES_CHANGED_EVERY`] per pair. Notices within it wait for its
/// end and are one sync then, so a pair that sends them without end makes
/// this server sync it no more often than that.
#[derive(Debug, Default)]
pub(super) struct Notices(parking_lot::Mutex<HashMap<PeerId, Noticed>>);

#[derive(Debug, Default)]
struct Noticed {
    /// A notice came that no sync has answered yet.
    waiting: bool,
    /// When a notice last set off a sync.
    synced: Option<Instant>,
}

impl Notices {
    /// Pair `peer` sent a notice.
    pub(super) fn noticed(&self, peer: &PeerId) {
        self.0.lock().entry(peer.clone()).or_default().waiting = true;
    }

    /// Whether a notice of `peer`'s sets off a sync at `now`: one waits,
    /// and the last sync a notice set off was [`SHARES_CHANGED_EVERY`] ago
    /// or more. Taken if so.
    fn take(&self, peer: &PeerId, now: Instant) -> bool {
        let mut notices = self.0.lock();
        let Some(noticed) = notices.get_mut(peer) else {
            return false;
        };
        let soon = noticed
            .synced
            .is_some_and(|at| now.saturating_duration_since(at) < SHARES_CHANGED_EVERY);
        if !noticed.waiting || soon {
            return false;
        }
        noticed.waiting = false;
        noticed.synced = Some(now);
        true
    }

    /// A sync of `peer` begins for another reason: it answers the notices
    /// that came before it, as it asks what the pair shares afresh.
    fn answered(&self, peer: &PeerId) {
        if let Some(noticed) = self.0.lock().get_mut(peer) {
            noticed.waiting = false;
        }
    }

    /// Only the pairs `live` keeps.
    fn retain(&self, live: impl Fn(&PeerId) -> bool) {
        self.0.lock().retain(|peer, _| live(peer));
    }
}

fn retry_after(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_RETRY)
}

/// How [`Federation::connect`] found a pair connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Connected {
    /// A link to it was open already.
    Already,
    /// This call dialled it.
    Dialled,
}

/// A library a pair lists, as this build reads it.
struct Listed {
    id: LibraryId,
    title: String,
    kind: &'static str,
}

impl Federation {
    /// Start replicating from the pairs, once the endpoint is up: until it
    /// closes, or the federation is dropped. The upkeep runs on its own,
    /// so a pair that stops answering never holds it up (C8-05).
    pub(crate) fn start_replica(self: &Arc<Self>) {
        self.spawn_upkeep();
        self.spawn_tending();
        self.spawn_renaming();
    }

    /// Each rename of this server, told to the pairs connected now as
    /// [`SharesChanged`](spoolframe_protocol::federation::PeerRequest::SharesChanged):
    /// each syncs this server soon, and its `Libraries` answer names it
    /// anew. The rest learn it on connecting, from its `PeerInfo`.
    fn spawn_renaming(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let mut changes = self.name.changes();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                if !this.endpoint_open() {
                    return;
                }
                let peers = match this.store().federation_peers().await {
                    Ok(peers) => peers,
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot list the pairs to tell of a rename");
                        continue;
                    }
                };
                for peer in peers.iter().filter(|p| p.live()) {
                    this.tell_shares_changed(&peer.id).await;
                }
            }
        });
    }

    /// The upkeep, each tick.
    fn spawn_upkeep(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(crate::catalog::scope::whole(
            "the paired servers' upkeep is the server's own",
            async move {
                loop {
                    let Some(this) = weak.upgrade() else {
                        return;
                    };
                    if !this.endpoint_open() {
                        return;
                    }
                    this.upkeep().await;
                    drop(this);
                    tokio::time::sleep(TICK).await;
                }
            },
        ));
    }

    /// Why the paired servers' sync reads the whole catalog: it is the
    /// server's own, and each pair is sent what its grants share.
    const PAIRED_SYNC: &str = "paired sync is the server's own, by the pairs' grants";

    /// The pairs, each tick, and when woken.
    fn spawn_tending(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(crate::catalog::scope::whole(
            Self::PAIRED_SYNC,
            async move {
                let mut tended = HashMap::new();
                let places = Arc::new(tokio::sync::Semaphore::new(PAIRS_AT_ONCE));
                loop {
                    let Some(this) = weak.upgrade() else {
                        return;
                    };
                    if !this.endpoint_open() {
                        return;
                    }
                    this.tend_all(&mut tended, &places).await;
                    let wake = this.wake.clone();
                    drop(this);
                    tokio::select! {
                        () = tokio::time::sleep(TICK) => {}
                        () = wake.notified() => {}
                    }
                }
            },
        ));
    }

    /// Whether this server's endpoint is up, and not closed since.
    fn endpoint_open(&self) -> bool {
        self.attached
            .get()
            .is_some_and(|attached| !attached.endpoint.is_closed())
    }

    /// What the replica keeps tidy each tick, whoever answers: what has
    /// expired, and the artwork past its caps.
    async fn upkeep(&self) {
        // The play tokens past their expiry (P8-03), whoever minted them.
        if let Err(e) = self.store().prune_federation_tokens().await {
            tracing::warn!(error = %e, "cannot prune the expired play tokens");
        }
        // The days' play counts past the week the Federation page shows.
        let today = self.store().now().div_euclid(DAY);
        if let Err(e) = self
            .store()
            .prune_federation_play_days(today - (WEEK_DAYS - 1))
            .await
        {
            tracing::warn!(error = %e, "cannot prune the days' play counts");
        }
        // The walks past their reuse (H2), of libraries no pair asks for
        // again: a whole library's items each; and the pairs' buckets full
        // again; and the kept shows and artists of libraries not walked
        // within their age.
        self.answering.prune_walks(self.limits().walk_reuse);
        self.answering.prune_asks(std::time::Instant::now());
        self.answering.prune_branches(std::time::Instant::now());
        // Downloads of the pairs' items that ended a while ago (P8-07), and
        // the sessions for reads relayed here that no read uses now.
        if let Err(e) = self
            .store()
            .prune_remote_downloads(super::downloads::ENDED_KEPT)
            .await
        {
            tracing::warn!(error = %e, "cannot forget the ended downloads of the pairs' items");
        }
        self.end_idle_sessions().await;
        // Outside the sync lock: images never hold a sync up.
        self.cache.evict().await;
        self.cache.sweep_orphans_if_due().await;
    }

    /// Look at each pair: dial it if it is not connected (and its wait is
    /// over), and sync it on connecting or when it is due, then fetch some
    /// of its posters. Each pair on its own, [`PAIRS_AT_ONCE`] at once; one
    /// still at it from an earlier tick is left to it.
    async fn tend_all(
        self: &Arc<Self>,
        tended: &mut HashMap<PeerId, Arc<tokio::sync::Mutex<Tended>>>,
        places: &Arc<tokio::sync::Semaphore>,
    ) {
        let peers: Vec<PeerRecord> = match self.store().federation_peers().await {
            Ok(peers) => peers.into_iter().filter(PeerRecord::live).collect(),
            Err(e) => {
                tracing::warn!(error = %e, "cannot list the pairs to sync");
                return;
            }
        };
        tended.retain(|id, _| peers.iter().any(|p| &p.id == id));
        self.notices.retain(|id| peers.iter().any(|p| &p.id == id));
        self.owed
            .lock()
            .retain(|id| peers.iter().any(|p| &p.id == id));
        let now = self.store().clock().now();
        for peer in peers {
            let state = tended
                .entry(peer.id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(Tended::at(now))))
                .clone();
            let Ok(mut state) = state.try_lock_owned() else {
                continue;
            };
            let (this, places) = (self.clone(), places.clone());
            tokio::spawn(crate::catalog::scope::whole(
                Self::PAIRED_SYNC,
                async move {
                    let Ok(place) = places.acquire_owned().await else {
                        return;
                    };
                    this.tend(&peer, &mut state).await;
                    // When it was last online, for "offline since" once it is not.
                    if this.connected(&peer.endpoint_id)
                        && let Err(e) = this.store().peer_seen(&peer.id).await
                    {
                        tracing::warn!(error = %e, "cannot keep when a paired server was seen");
                    }
                    // The place is for dials and syncs: the sweep, up to
                    // SWEEP_WAIT, must not hold one from the other pairs. It
                    // is still one at a time per pair, by `state`, held to the
                    // end of the task.
                    drop(place);
                    // Within a while: the rest come at the next tick.
                    let _ = tokio::time::timeout(SWEEP_WAIT, this.sweep_posters(&peer)).await;
                },
            ));
        }
    }

    /// Fetch some of `peer`'s posters that have no file yet, a few at
    /// a time; when it says to wait, the rest wait for the next tick. One
    /// that fails, `unavailable` too, waits before it is asked for again,
    /// longer each time ([`FIRST_POSTER_RETRY`](super::cache::FIRST_POSTER_RETRY)
    /// doubled, to [`MAX_POSTER_RETRY`](super::cache::MAX_POSTER_RETRY)),
    /// and is asked for after the origin's next sync.
    async fn sweep_posters(&self, peer: &PeerRecord) {
        #[cfg(test)]
        self.holds.sweeping.here().await;
        let origin = &peer.server_id;
        let Some(dialed) = self.links.pinned(peer) else {
            return;
        };
        let posters = match self.cache.missing_posters(origin, POSTER_SWEEP).await {
            Ok(posters) => posters,
            Err(e) => {
                tracing::warn!(
%origin, error = %e, "cannot list the posters to fetch");
                return;
            }
        };
        let mut fetched = stream::iter(posters)
            .map(|poster| {
                let dialed = dialed.clone();
                async move {
                    let fetched = self.cache.fetch(origin, &dialed, &poster).await;
                    (poster, fetched)
                }
            })
            .buffer_unordered(POSTER_FETCHES);
        while let Some((poster, fetched)) = fetched.next().await {
            let Err(e) = fetched else {
                continue;
            };
            // `unavailable` is the origin past the pair's pace, or failing
            // this image (its PMS could not fetch it): one the origin
            // cannot answer would otherwise be asked for at every tick.
            let wait = self.cache.missed(origin, poster);
            tracing::debug!(
            %origin,
                            error = %e,
                            retry_in_secs = wait.as_secs(),
                            "a paired server's poster was not fetched"
                        );
            if matches!(e, DialError::Unavailable) {
                return;
            }
        }
    }

    /// Tend pair `listed`, as the list of pairs gave it, once: dial it if
    /// it is not connected, and sync it on connecting or when it is due,
    /// unless its last dial or sync failed a while ago. A key confirmed
    /// since the last time is dialled at once, whatever the old one's
    /// failures (C8-01).
    pub(super) async fn tend(&self, listed: &PeerRecord, state: &mut Tended) {
        // Read again: a key confirmed since the list was read is dialled
        // now, not the old one (C8-01). Not under the sync lock, which
        // only the sync takes (C8-05).
        let peer = match self.pair_now(listed).await {
            Ok(Some(peer)) => peer,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(error = %e, "cannot look a pair up to sync it");
                return;
            }
        };
        let peer = &peer;
        let clock = self.store().clock();
        let now = clock.now();
        if state.endpoint != Some(peer.endpoint_id) {
            *state = Tended {
                endpoint: Some(peer.endpoint_id),
                ..Tended::at(now)
            };
        }
        if now < state.retry_at {
            return;
        }
        let connected = self.links.pinned(peer).is_some();
        if !connected {
            // Not under the sync lock: an unpairing waits for a sync in
            // flight, never for a dial (C8-05).
            match self.connect(peer).await {
                Ok(_) => {}
                // Its key moved meanwhile: the new one is dialled at the
                // next tick, not as one that failed.
                Err(ReplicaError::Moved) => return,
                // The wait runs from the failure, not from the attempt's
                // start (X8-05): a dial that fails late waits its whole
                // wait still, and the log says so.
                Err(e) => {
                    let wait = state.failed(clock.now());
                    tracing::info!(
                        peer = %peer.endpoint_id,
                        name = %peer.display_name,
                        error = %e,
                        retry_in_secs = wait.as_secs(),
                        "a paired server is offline"
                    );
                    return;
                }
            }
        }
        let due = state
            .last_sync
            .is_none_or(|at| now.duration_since(at) >= self.sync_every());
        // The pair said what it shares changed: sooner than its interval,
        // but at most once per SHARES_CHANGED_EVERY.
        let noticed = self.notices.take(&peer.id, now);
        // A sync owed since one failed is made once the wait is out, on
        // the link a play made meanwhile if there is one (FD-118): never
        // sooner.
        let owed = self.owed.lock().contains(&peer.id);
        if !connected || due || noticed || owed {
            if !noticed {
                self.notices.answered(&peer.id);
            }
            match self.sync_live(peer).await {
                Ok(()) => {
                    state.last_sync = Some(clock.now());
                    state.failures = 0;
                }
                Err(ReplicaError::Moved) => {}
                // A pair whose sync fails waits as one that cannot be
                // dialled does: it does not take a place each tick, and
                // the wait runs from the failure (X8-05).
                Err(e) => {
                    let wait = state.failed(clock.now());
                    tracing::warn!(
                        peer = %peer.endpoint_id,
                        name = %peer.display_name,
                        error = %e,
                        retry_in_secs = wait.as_secs(),
                        "cannot sync a paired server"
                    );
                }
            }
        }
    }

    /// Dial `peer` unless a connection to it is open: one dial at a time,
    /// so the replica's and a refresh's never replace each other's. The
    /// pair is read again under the lock, as the play pool's is: a key
    /// confirmed while another dial held it is the one dialled.
    pub(super) async fn connect(&self, peer: &PeerRecord) -> Result<Connected, ReplicaError> {
        let _dialing = self.dialing.lock(peer.server_id.as_str()).await;
        let peer = &self.pair_now(peer).await?.ok_or(ReplicaError::Moved)?;
        if self.links.pinned(peer).is_some() {
            return Ok(Connected::Already);
        }
        self.dial(peer).await?;
        Ok(Connected::Dialled)
    }

    /// Dial `peer` and keep the connection: it is online. One that does
    /// not pair with this server any more shares nothing: its cached
    /// libraries go. One that answers under another server id is not the
    /// pair (C8-06): refused, and kept for the Federation page, as an
    /// incoming hello under another id is.
    #[tracing::instrument(
        name = "federation dial",
        skip_all,
        fields(peer.server_id = %peer.server_id, outcome = tracing::field::Empty)
    )]
    async fn dial(&self, peer: &PeerRecord) -> Result<(), ReplicaError> {
        let dialed = self.dial_pinned(peer).await;
        super::record_outcome(&dialed, ReplicaError::kind);
        dialed
    }

    /// [`Federation::dial`], in its span: the pin checked against what
    /// the key answers as.
    async fn dial_pinned(&self, peer: &PeerRecord) -> Result<(), ReplicaError> {
        let attached = self
            .attached
            .get()
            .ok_or_else(|| DialError::Unreachable("this server is starting".into()))?;
        let addr = peer_addr(self.relay_hosts, peer)
            .ok_or_else(|| DialError::Unreachable("a pair's key does not read".into()))?;
        let (dialed, info) = Dialed::connect(&attached.endpoint, addr, self.hello()).await?;
        if info.server_id != peer.server_id.as_str() {
            dialed.close();
            self.identity_refused(peer, &info.server_id).await;
            return Err(ReplicaError::OtherServer(info.server_id));
        }
        if info.standing != Standing::Paired {
            dialed.close();
            if info.standing == Standing::Stranger {
                tracing::warn!(
                    peer = %peer.endpoint_id,
                    name = %peer.display_name,
                    "a paired server no longer pairs with this one: what it shared is dropped"
                );
                // Only while the pair is the one that said so: a key
                // confirmed, or another pairing, meanwhile keeps its cache.
                let _syncing = self.syncing.lock(peer.server_id.as_str()).await;
                if self.still_pinned(peer).await? {
                    self.drop_cached(&peer.server_id, None).await?;
                }
            }
            return Err(ReplicaError::NotPaired(info.standing));
        }
        // Held, then checked against the pin, then kept (C8-01): a key
        // confirmed, or an unpairing, while this dial was on its way is
        // either seen here or commits after the connection is held, and
        // its cleanup closes it, so it is not kept. Checked before
        // holding, a cleanup between the two would find nothing to close.
        // Held, it is neither online nor used: nothing goes over a link
        // whose pin is not checked yet.
        let dialed = Arc::new(dialed);
        self.links.check(&peer.server_id, dialed.clone());
        #[cfg(test)]
        self.holds.dialing.here().await;
        let pinned = self.still_pinned(peer).await;
        if !matches!(pinned, Ok(true)) || !self.links.keep(&peer.server_id, &dialed) {
            self.links.forget(&peer.server_id, &dialed);
            pinned?;
            return Err(ReplicaError::Moved);
        }
        self.renamed_itself(peer, info.name).await?;
        tracing::info!(
            peer = %peer.endpoint_id,
            name = %peer.display_name,
            "connected to a paired server"
        );
        Ok(())
    }

    /// Live pair `peer` calls itself `name` now, as it said on a
    /// connection to its pinned key: kept, if that is not what it was
    /// called here, and the clients told its libraries' server is named
    /// anew. An alias here still wins.
    pub(super) async fn renamed_itself(
        &self,
        peer: &PeerRecord,
        name: String,
    ) -> Result<(), StoreError> {
        let name = server_name(name);
        if name == peer.display_name || !self.store().set_peer_display_name(&peer.id, &name).await?
        {
            return Ok(());
        }
        tracing::info!(
            peer = %peer.endpoint_id,
            was = %peer.display_name,
            name = %name,
            "a paired server renamed itself"
        );
        self.links.told();
        Ok(())
    }

    /// Sync `peer` under its origin's sync lock, within [`SYNC_BUDGET`], if
    /// it is a live pair still: one unpaired while it was dialled is not
    /// written again, and its connection goes.
    ///
    /// Counted for the metrics as it went: a sync of a pair that moved to
    /// another key, or ended, meanwhile is neither one that went through
    /// nor one that failed, and is not counted.
    #[tracing::instrument(
        name = "federation sync",
        skip_all,
        fields(peer.server_id = %peer.server_id, outcome = tracing::field::Empty)
    )]
    async fn sync_live(&self, peer: &PeerRecord) -> Result<(), ReplicaError> {
        let _syncing = self.syncing.lock(peer.server_id.as_str()).await;
        let began = std::time::Instant::now();
        // The pair as it is now, under the lock: what the sync goes by.
        // Gone: its unpairing closes its connection, and one made after,
        // to a server paired again under its id, is not this pair's.
        let synced = match self.pair_now(peer).await {
            Ok(Some(now)) => {
                self.sync_peer(&now, tokio::time::Instant::now() + SYNC_BUDGET)
                    .await
            }
            Ok(None) => Err(ReplicaError::NoSuchPeer(peer.id.clone())),
            Err(e) => Err(e.into()),
        };
        let outcome = match &synced {
            Ok(()) => Some(true),
            Err(ReplicaError::Moved | ReplicaError::NoSuchPeer(_)) => None,
            Err(_) => Some(false),
        };
        // Owed until one goes through, whoever's sync failed (the
        // replica's or a Refresh's) and whoever dials the pair again
        // meanwhile (FD-118): the replica makes it at its next look, once
        // its wait is out.
        if let Some(ok) = outcome {
            let mut owed = self.owed.lock();
            if ok {
                owed.remove(&peer.id);
            } else {
                owed.insert(peer.id.clone());
            }
            drop(owed);
            self.stats
                .synced(ok, began.elapsed(), crate::meter::unix_ms());
        }
        tracing::Span::current().record(
            "outcome",
            synced.as_ref().map_or_else(ReplicaError::kind, |()| "ok"),
        );
        synced
    }

    /// Sync every library `peer` shares with this one, over the
    /// connection held to it, by `deadline`: libraries it no longer lists
    /// go, each other is synced from its cursor, and the posters of the
    /// items that came are fetched.
    async fn sync_peer(
        &self,
        peer: &PeerRecord,
        deadline: tokio::time::Instant,
    ) -> Result<(), ReplicaError> {
        let origin = &peer.server_id;
        let dialed = self
            .links
            .pinned(peer)
            .ok_or_else(|| DialError::Unreachable("not connected".into()))?;
        let (listed, name) = match dialed.libraries_named().await {
            Ok(listed) => listed,
            Err(e) => {
                self.links.drop_origin(origin);
                return Err(e.into());
            }
        };
        // What it lists drops and withdraws: only while its key is the
        // pair's, as when the sync began.
        if !self.still_pinned(peer).await? {
            self.links.forget(origin, &dialed);
            return Err(ReplicaError::Moved);
        }
        // A rename while connected comes this way: the pair says
        // SharesChanged, and its answer here names it.
        if let Some(name) = name {
            self.renamed_itself(peer, name).await?;
        }
        let listed: Vec<Listed> = listed
            .into_iter()
            .filter_map(|l| {
                // One this build does not know, of a kind or under an id
                // it cannot read, is not cached.
                Some(Listed {
                    kind: l.kind.as_str()?,
                    id: l.id.parse().ok()?,
                    title: l.title,
                })
            })
            .collect();
        let cached = self.store().cached_libraries(Some(origin)).await?;
        // A library shared since the last sync: the clients list it.
        if listed
            .iter()
            .any(|l| !cached.iter().any(|c| c.library == l.id))
        {
            self.links.told();
        }
        for cached in cached {
            if !listed.iter().any(|l| l.id == cached.library) {
                tracing::info!(
                    peer = %peer.endpoint_id,
                    library = %cached.library,
                    title = %cached.title,
                    "a paired server no longer shares a library: its cache is dropped"
                );
                self.drop_cached(origin, Some(&cached.library)).await?;
                self.store()
                    .withdraw_cached(origin, &peer.id, &cached.library, &cached.title)
                    .await?;
            }
        }
        // A library an older build cached under an id this one cannot
        // read: never listed, and dropped here as one no longer shared.
        for gone in self.store().unreadable_cached_libraries(origin).await? {
            tracing::warn!(
                peer = %peer.endpoint_id,
                library = %gone,
                title = %gone.title,
                "a cached library whose id is not a library id: its cache is dropped"
            );
            self.drop_unreadable(origin, &peer.id, &gone).await?;
        }
        self.cache.sync_began(origin);
        for library in &listed {
            self.store()
                .cache_library(origin, &peer.id, &library.id, &library.title, library.kind)
                .await?;
            match self
                .sync_library(peer, &dialed, &library.id, deadline)
                .await
            {
                Ok(()) => {}
                Err(ReplicaError::Dial(DialError::NotShared)) => {
                    self.drop_cached(origin, Some(&library.id)).await?;
                    self.store()
                        .withdraw_cached(origin, &peer.id, &library.id, &library.title)
                        .await?;
                }
                Err(ReplicaError::Dial(DialError::Unavailable)) => tracing::info!(
                    peer = %peer.endpoint_id,
                    library = %library.id,
                    "a paired server cannot answer for a library now: its cache is kept"
                ),
                Err(e @ ReplicaError::TooLarge { .. }) => tracing::warn!(
                    peer = %peer.endpoint_id,
                    library = %library.id,
                    error = %e,
                    "a paired server's library is past the limits: its cache is kept as it was"
                ),
                Err(e) => {
                    if matches!(e, ReplicaError::Dial(DialError::Broken(_))) {
                        self.links.drop_origin(origin);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Sync `peer`'s `library` from its cursor, by `deadline`.
    async fn sync_library(
        &self,
        peer: &PeerRecord,
        dialed: &Dialed,
        library: &LibraryId,
        deadline: tokio::time::Instant,
    ) -> Result<(), ReplicaError> {
        let origin = &peer.server_id;
        let since = self
            .store()
            .cached_library(origin, library)
            .await?
            .and_then(|l| l.cursor);
        let mut pages = dialed
            .sync(SyncLibrary {
                library: library.to_string(),
                since,
            })
            .await?;
        self.cache_sync(peer, library, &mut pages, deadline).await
    }

    /// Read `pages`, a sync of `peer`'s `library` from its key, into the
    /// cache: each page staged as it comes, and all written, with the
    /// cursor, once the last is (H1). An answer cut short, past the limits
    /// as the sync begins, or not whole by `deadline` (C8-05), writes
    /// nothing; nor does one whose pair moved to another key, or ended,
    /// before it is written (C8-01).
    pub(crate) async fn cache_sync(
        &self,
        peer: &PeerRecord,
        library: &LibraryId,
        pages: &mut impl PageSource,
        deadline: tokio::time::Instant,
    ) -> Result<(), ReplicaError> {
        let origin = &peer.server_id;
        let limits = self.limits().sync;
        let store = self.store();
        store.begin_cache_sync(origin, library).await?;
        let read = async {
            let (mut read, mut items, mut bytes) = (0u64, 0u64, 0u64);
            let mut whole = None;
            let too_slow = || ReplicaError::TooSlow(SYNC_BUDGET);
            loop {
                // A page that is there at once is still past the deadline.
                if tokio::time::Instant::now() >= deadline {
                    return Err(too_slow());
                }
                let Some(page) = tokio::time::timeout_at(deadline, pages.next_page())
                    .await
                    .map_err(|_| too_slow())??
                else {
                    break;
                };
                if page.mode == SyncMode::Unknown {
                    return Err(DialError::OutOfTurn.into());
                }
                read += 1;
                items += (page.items.len() + page.removed.len()) as u64;
                if read > limits.pages {
                    return Err(ReplicaError::TooLarge {
                        what: "pages",
                        limit: limits.pages,
                    });
                }
                if items > limits.items {
                    return Err(ReplicaError::TooLarge {
                        what: "items",
                        limit: limits.items,
                    });
                }
                // An item whose id is not the origin's own is not kept
                // (G8-06).
                let kept: Vec<spoolframe_protocol::federation::RemoteItem> = page
                    .items
                    .into_iter()
                    .filter(super::items::keepable)
                    .collect();
                bytes += store
                    .stage_cache_page(origin, library, &kept, &page.removed)
                    .await?;
                if bytes > limits.bytes {
                    return Err(ReplicaError::TooLarge {
                        what: "bytes of metadata",
                        limit: limits.bytes,
                    });
                }
                whole = Some((page.mode, page.cursor));
            }
            whole.ok_or_else(|| DialError::OutOfTurn.into())
        };
        let (mode, cursor) = match read.await {
            Ok(whole) => whole,
            Err(e) => {
                if let Err(e) = store.abort_cache_sync(origin, library).await {
                    tracing::warn!(
%origin, %library, error = %e, "cannot drop a sync's pages");
                }
                return Err(e);
            }
        };
        #[cfg(test)]
        self.holds.committing.here().await;
        match store
            .finish_cache_sync(
                origin,
                (&peer.id, &peer.endpoint_id.to_string()),
                library,
                &cursor,
                mode == SyncMode::Snapshot,
                OriginLimits {
                    items: limits.origin_items,
                    bytes: limits.origin_bytes,
                },
            )
            .await?
        {
            CacheSynced::Written => {}
            CacheSynced::Moved => return Err(ReplicaError::Moved),
            CacheSynced::OverLimit { items, .. } if items > limits.origin_items => {
                return Err(ReplicaError::TooLarge {
                    what: "items cached of the server",
                    limit: limits.origin_items,
                });
            }
            CacheSynced::OverLimit { .. } => {
                return Err(ReplicaError::TooLarge {
                    what: "bytes of metadata cached of the server",
                    limit: limits.origin_bytes,
                });
            }
        };
        let gone = store.forget_cached_files(origin, false).await?;
        self.cache.delete_files(origin, &gone).await;
        tracing::debug!(
        %origin,
                    %library,
                    ?mode,
                    "a paired server's library is synced"
                );
        Ok(())
    }

    /// Drop `origin`'s cached `library`, or all of it with `None`: the
    /// items a user here holds are kept, unavailable and without artwork.
    pub(crate) async fn drop_cached(
        &self,
        origin: &ServerId,
        library: Option<&LibraryId>,
    ) -> Result<(), StoreError> {
        let keep = self.held_of(origin).await?;
        self.store().drop_cached(origin, library, &keep).await?;
        // Its downloads here stay, no longer available (P8-07).
        self.downloads_unavailable(origin, library).await;
        let gone = self
            .store()
            .forget_cached_files(origin, library.is_none())
            .await?;
        self.cache.delete_files(origin, &gone).await;
        if library.is_none() {
            self.cache.delete_origin(origin).await;
        }
        // The clients list one library fewer (P8-02).
        self.links.told();
        Ok(())
    }

    /// The items of `origin`'s a user here holds, by their ids there: what
    /// a drop of its cache keeps.
    async fn held_of(&self, origin: &ServerId) -> Result<HashSet<String>, StoreError> {
        Ok(self
            .store()
            .held_federated_ids()
            .await?
            .iter()
            .filter_map(|id| id.parse::<MediaId>().ok())
            .filter_map(|id| {
                let (of, remote) = id.remote()?;
                (of == *origin).then(|| remote.to_string())
            })
            .collect())
    }

    /// [`Self::drop_cached`] and a withdrawal, for a library an older build
    /// cached under an id this one cannot read: its items go or are kept
    /// unavailable, and its downloads here are no longer available, as for
    /// any library withdrawn. The origin's download sessions stay open for
    /// the libraries it still shares.
    async fn drop_unreadable(
        &self,
        origin: &ServerId,
        peer: &PeerId,
        gone: &UnreadableLibrary,
    ) -> Result<(), StoreError> {
        let keep = self.held_of(origin).await?;
        self.store()
            .drop_unreadable_cached(origin, peer, gone, &keep)
            .await?;
        let gone = self.store().forget_cached_files(origin, false).await?;
        self.cache.delete_files(origin, &gone).await;
        self.links.told();
        Ok(())
    }

    /// The pair with `origin` is gone: its connection is closed, and its
    /// cache dropped but for what a user here holds. Not the cache if a
    /// pair with `origin` was made again meanwhile: it is the new pair's
    /// then. (Its link is dropped all the same, and dialled again at the
    /// next tick.)
    pub(crate) async fn forget_origin(&self, origin: &ServerId) {
        self.links.drop_origin(origin);
        // After the origin's sync in flight, if any: one that wrote its
        // pages after the drop would bring the rows back. A new pair's
        // sync waits on the same lock, so what is read here holds until
        // the drop is done.
        let _syncing = self.syncing.lock(origin.as_str()).await;
        if self.paired_again(origin).await {
            return;
        }
        if let Err(e) = self.drop_cached(origin, None).await {
            tracing::error!(%origin, error = %e, "cannot drop an unpaired server's cache");
        }
    }

    /// Whether `origin` has a live pair again, after its old one was
    /// revoked: logged, and so when the store cannot say, as nothing is
    /// dropped then.
    async fn paired_again(&self, origin: &ServerId) -> bool {
        match self.live_peer_by_server_id(origin).await {
            Ok(None) => false,
            Ok(Some(_)) => {
                tracing::info!(
                    %origin,
                    "paired again before the old pair was cleaned up after: its cache stays"
                );
                true
            }
            Err(e) => {
                tracing::error!(
%origin, error = %e, "cannot tell whether a server paired again: its cache stays");
                true
            }
        }
    }

    /// Sync pair `id` now, as an admin's Refresh does: dial it if it is
    /// not connected, then sync every library it shares.
    pub async fn refresh(&self, id: &PeerId) -> Result<(), ReplicaError> {
        let peer = self
            .store()
            .federation_peer(id)
            .await?
            .filter(PeerRecord::live)
            .ok_or_else(|| ReplicaError::NoSuchPeer(id.clone()))?;
        self.connect(&peer).await?;
        self.sync_live(&peer).await
    }

    /// Whether the paired server whose server id is `origin` is online:
    /// this server holds a connection to it.
    pub fn online(&self, origin: &ServerId) -> bool {
        self.links.online(origin)
    }

    /// The time between two syncs of a pair now.
    fn sync_every(&self) -> Duration {
        *self.sync_every.lock()
    }

    /// New replica settings: a live setting. The next tick uses the new
    /// interval; files past a lower limit go at the next tick.
    pub fn set_replica(&self, sync_every: Duration, files: FileLimits) {
        *self.sync_every.lock() = sync_every;
        self.cache.set_limits(files);
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_protocol::federation::{RemoteItem, RemoteKind};

    use super::*;
    use crate::announce::ServerName;
    use crate::auth::Auth;
    use crate::store::federation::NewPeer;
    use crate::store::test_helpers::test_store;
    use crate::test_support::FakeCatalog;

    const ORIGIN: &str = "aaaaaaaaaaaaaaaa";

    /// A paired server's answer: `pages`, then, with `endless`, a page
    /// saying there is more for ever.
    struct Answer {
        pages: std::vec::IntoIter<SyncPage>,
        endless: bool,
    }

    impl PageSource for Answer {
        async fn next_page(&mut self) -> Result<Option<SyncPage>, DialError> {
            Ok(self
                .pages
                .next()
                .or_else(|| self.endless.then(|| page(SyncMode::Changes, &[], true))))
        }
    }

    fn page(mode: SyncMode, films: &[&str], more: bool) -> SyncPage {
        SyncPage {
            mode,
            cursor: "c".into(),
            items: films
                .iter()
                .map(|key| {
                    RemoteItem {
                        id: format!("plex:movie:{key}"),
                        kind: RemoteKind::Movie,
                        title: format!("Film {key}"),
                        parent: None,
                        grandparent: None,
                        parent_title: None,
                        grandparent_title: None,
                        index: None,
                        parent_index: None,
                        year: None,
                        date: None,
                        summary: None,
                        content_rating: None,
                        duration_ms: None,
                        count: None,
                        genres: Vec::new(),
                        artwork: Vec::new(),
                        external_ids: Vec::new(),
                        sort_title: None,
                        released: None,
                        added_at: None,
                        rating_tenths: None,
                        audience_rating_tenths: None,
                        rating_source: None,
                        audience_rating_source: None,
                        size: None,
                        resolution: None,
                        dynamic_range: None,
                        hash: String::new(),
                    }
                    .hashed()
                })
                .collect(),
            removed: Vec::new(),
            more,
        }
    }

    /// Bob's server, paired with Alice's (ORIGIN), whose Movies it caches.
    async fn replica(test: &str) -> (crate::store::test_helpers::TestStore, Federation, PeerId) {
        let store = test_store(test).await;
        let federation = Federation::new(
            Auth::new(store.store.clone()),
            Arc::new(FakeCatalog::new("/nowhere/movie.mkv".into())),
            "bbbbbbbbbbbbbbbb".parse().unwrap(),
            ServerName::new("Bob's server"),
            super::super::ReplicaSettings::in_dir("/nowhere/federation".into()),
        );
        let peer = store
            .add_peer(
                NewPeer {
                    server_id: &ORIGIN.parse().unwrap(),
                    endpoint_id: &spoolframe_protocol::EndpointKey::from_bytes([0x0a; 32]),
                    display_name: "Alice's server",
                    addrs: &[],
                    relays: &[],
                },
                "bob",
            )
            .await
            .unwrap();
        store
            .cache_library(
                &ORIGIN.parse().unwrap(),
                &peer.id,
                &"plex:1".parse::<spoolframe_types::LibraryId>().unwrap(),
                "Movies",
                "movies",
            )
            .await
            .unwrap();
        (store, federation, peer.id)
    }

    async fn sync(
        (federation, peer): (&Federation, &PeerId),
        pages: Vec<SyncPage>,
        endless: bool,
        limits: SyncLimits,
    ) -> Result<(), ReplicaError> {
        let mut answer = Answer {
            pages: pages.into_iter(),
            endless,
        };
        federation.set_limits(crate::federation::Limits {
            sync: limits,
            ..crate::federation::Limits::default()
        });
        let peer = federation
            .store()
            .federation_peer(peer)
            .await
            .unwrap()
            .unwrap();
        federation
            .cache_sync(&peer, &"plex:1".parse().unwrap(), &mut answer, in_budget())
            .await
    }

    async fn record_of(federation: &Federation, peer: &PeerId) -> PeerRecord {
        federation
            .store()
            .federation_peer(peer)
            .await
            .unwrap()
            .unwrap()
    }

    fn in_budget() -> tokio::time::Instant {
        tokio::time::Instant::now() + SYNC_BUDGET
    }

    async fn cached(federation: &Federation) -> u32 {
        federation
            .store()
            .cached_page(
                &ORIGIN.parse().unwrap(),
                &"plex:1".parse().unwrap(),
                "movie",
                0,
                100,
            )
            .await
            .unwrap()
            .1
    }

    /// A pair's poster sweep, which may take minutes, does not hold the
    /// pair's place: the other pairs are dialled and synced meanwhile.
    #[tokio::test]
    async fn a_poster_sweep_does_not_hold_a_place() {
        let (_store, federation, _peer) = replica("fed-replica-sweep-place").await;
        let federation = Arc::new(federation);
        let places = Arc::new(tokio::sync::Semaphore::new(1));
        let (swept, go) = federation.holds.sweeping.next();
        federation.tend_all(&mut HashMap::new(), &places).await;
        tokio::time::timeout(Duration::from_secs(10), swept)
            .await
            .expect("the sweep starts")
            .unwrap();
        assert_eq!(places.available_permits(), 1, "the sweep holds the place");
        go.send(()).unwrap();
    }

    /// The old pair's cleanup, late, after the two paired again: the cache
    /// is the new pair's, and stays.
    #[tokio::test]
    async fn an_old_pair_s_cleanup_spares_the_new_pair_s_cache() {
        let (store, federation, peer) = replica("fed-replica-forget-again").await;
        let old = store.revoke_peer(&peer).await.unwrap().unwrap();
        store
            .add_peer(
                NewPeer {
                    server_id: &ORIGIN.parse().unwrap(),
                    endpoint_id: &old.endpoint_id,
                    display_name: "Alice's server",
                    addrs: &[],
                    relays: &[],
                },
                "bob",
            )
            .await
            .unwrap();
        federation.forget_origin(&ORIGIN.parse().unwrap()).await;
        assert_eq!(
            store
                .cached_libraries(Some(&ORIGIN.parse().unwrap()))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// The pair goes while a sync of it is in flight: the cache is dropped
    /// once the sync is done, so what it wrote does not outlive the pair.
    #[tokio::test]
    async fn an_unpairing_waits_for_the_sync_in_flight_then_drops_it() {
        let (store, federation, peer) = replica("fed-replica-forget").await;
        let syncing = federation.syncing.lock(ORIGIN).await;
        let origin = ORIGIN.parse().unwrap();
        let forget = federation.forget_origin(&origin);
        tokio::pin!(forget);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut forget)
                .await
                .is_err(),
            "waits for the sync"
        );
        let whole = vec![page(SyncMode::Snapshot, &["1", "2"], false)];
        sync(
            (&federation, &peer),
            whole,
            false,
            crate::federation::Limits::default().sync,
        )
        .await
        .unwrap();
        store.revoke_peer(&peer).await.unwrap().unwrap();
        drop(syncing);
        forget.await;
        assert_eq!(cached(&federation).await, 0);
    }

    /// The audit's C8-01: a sync read from the pair's old key, written
    /// after a new key is confirmed, writes nothing. The cache and the
    /// cursor stay as they were.
    #[tokio::test]
    async fn a_sync_of_the_old_key_written_after_a_new_one_is_confirmed_is_not_kept() {
        let (store, federation, peer) = replica("fed-replica-moved").await;
        let record = store.federation_peer(&peer).await.unwrap().unwrap();
        let new = crate::identity::endpoint_key(&iroh::SecretKey::from_bytes(&[12; 32]).public());
        store.hold_peer_key(&peer, &new).await.unwrap();
        let mut answer = Answer {
            pages: vec![page(SyncMode::Snapshot, &["1", "2"], false)].into_iter(),
            endless: false,
        };
        let (held, go) = federation.holds.committing.next();
        let confirm = async {
            held.await.unwrap();
            federation.confirm_key(&peer, &new, "bob").await.unwrap();
            go.send(()).unwrap();
        };
        let library = "plex:1".parse().unwrap();
        let (synced, ()) = tokio::join!(
            federation.cache_sync(&record, &library, &mut answer, in_budget()),
            confirm
        );
        assert!(matches!(synced, Err(ReplicaError::Moved)), "{synced:?}");
        assert_eq!(cached(&federation).await, 0);
        let cursor = store
            .cached_library(&ORIGIN.parse().unwrap(), &"plex:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .cursor;
        assert_eq!(cursor, None);
    }

    /// An unpaired server's rows, not dropped yet, are found by no search
    /// and listed in no Recently added.
    #[tokio::test]
    async fn an_unpaired_server_s_rows_are_not_searched_or_listed() {
        let (store, federation, peer) = replica("fed-replica-live-only").await;
        let whole = vec![page(SyncMode::Snapshot, &["1", "2"], false)];
        sync(
            (&federation, &peer),
            whole,
            false,
            crate::federation::Limits::default().sync,
        )
        .await
        .unwrap();
        let found = || async {
            let (_, total) = store
                .search_cached("movie", "Film", None, None, 10)
                .await
                .unwrap();
            let recent = store.recent_cached(None, 10).await.unwrap().len();
            (total, recent)
        };
        assert_eq!(found().await, (2, 2));
        store.revoke_peer(&peer).await.unwrap().unwrap();
        assert_eq!(found().await, (0, 0));
    }

    /// An origin that says there is more for ever is cut off at the page
    /// limit, and one that sends more than the limits allow is not kept:
    /// the cache stays as the last whole sync left it (H1).
    #[tokio::test]
    async fn an_answer_past_the_limits_is_cut_off_and_the_cache_kept() {
        let (_store, federation, peer) = replica("fed-replica-limits").await;
        let pair = (&federation, &peer);
        let whole = vec![page(SyncMode::Snapshot, &["1", "2"], false)];
        sync(
            pair,
            whole,
            false,
            crate::federation::Limits::default().sync,
        )
        .await
        .unwrap();
        assert_eq!(cached(&federation).await, 2);

        let endless = vec![page(SyncMode::Changes, &["3"], true)];
        let cut = sync(
            pair,
            endless,
            true,
            crate::federation::Limits::default().sync,
        )
        .await;
        assert!(
            matches!(cut, Err(ReplicaError::TooLarge { what: "pages", .. })),
            "{cut:?}"
        );
        assert_eq!(cached(&federation).await, 2, "nothing of it kept");

        let few = SyncLimits {
            pages: 10,
            items: 2,
            origin_items: 3,
            ..crate::federation::Limits::default().sync
        };
        let many = vec![page(SyncMode::Changes, &["3", "4", "5"], false)];
        let cut = sync(pair, many, false, few).await;
        assert!(
            matches!(cut, Err(ReplicaError::TooLarge { what: "items", .. })),
            "{cut:?}"
        );
        let past_the_origin = vec![
            page(SyncMode::Changes, &["3"], true),
            page(SyncMode::Changes, &["4"], false),
        ];
        let cut = sync(pair, past_the_origin, false, few).await;
        assert!(
            matches!(
                cut,
                Err(ReplicaError::TooLarge {
                    what: "items cached of the server",
                    ..
                })
            ),
            "{cut:?}"
        );
        assert_eq!(cached(&federation).await, 2);
        let cursor = federation
            .store()
            .cached_library(&ORIGIN.parse().unwrap(), &"plex:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .cursor;
        assert_eq!(cursor.as_deref(), Some("c"), "the last whole sync's");
    }

    /// A paired server's answer for ever, each page a while after the
    /// last: well within a page's own wait.
    struct Slow {
        every: Duration,
        served: usize,
    }

    impl PageSource for Slow {
        async fn next_page(&mut self) -> Result<Option<SyncPage>, DialError> {
            tokio::time::sleep(self.every).await;
            self.served += 1;
            let key = self.served.to_string();
            Ok(Some(page(SyncMode::Snapshot, &[&key], true)))
        }
    }

    /// C8-05: an answer whose every page comes in its page's time, but
    /// that never ends, is cut off at the sync's budget, not read for a
    /// day: the cache and its cursor stay as the last whole sync left them.
    #[tokio::test]
    async fn an_answer_past_the_sync_s_budget_is_cut_off_and_the_cache_kept() {
        let (_store, federation, peer) = replica("fed-replica-budget").await;
        let whole = vec![page(SyncMode::Snapshot, &["1", "2"], false)];
        sync(
            (&federation, &peer),
            whole,
            false,
            crate::federation::Limits::default().sync,
        )
        .await
        .unwrap();
        let mut slow = Slow {
            every: Duration::from_millis(20),
            served: 0,
        };
        let budget = tokio::time::Instant::now() + Duration::from_millis(300);
        let cut = federation
            .cache_sync(
                &record_of(&federation, &peer).await,
                &"plex:1".parse().unwrap(),
                &mut slow,
                budget,
            )
            .await;
        assert!(matches!(cut, Err(ReplicaError::TooSlow(_))), "{cut:?}");
        assert!(slow.served > 1, "pages came in their time");
        assert_eq!(cached(&federation).await, 2);
        let cursor = federation
            .store()
            .cached_library(&ORIGIN.parse().unwrap(), &"plex:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .cursor;
        assert_eq!(cursor.as_deref(), Some("c"), "the last whole sync's");
    }

    /// A paired server's answer for ever: pages of `per_page` films,
    /// each film's summary as long as the protocol lets it be, all NULs,
    /// which JSON escapes to six bytes each (C8-02).
    struct Padded {
        per_page: usize,
        served: usize,
    }

    impl PageSource for Padded {
        async fn next_page(&mut self) -> Result<Option<SyncPage>, DialError> {
            let first = self.served * self.per_page;
            self.served += 1;
            let keys: Vec<String> = (first..first + self.per_page)
                .map(|n| n.to_string())
                .collect();
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            let mut page = page(SyncMode::Snapshot, &keys, true);
            for item in &mut page.items {
                item.summary = Some("\0".repeat(spoolframe_protocol::federation::MAX_ITEM_SUMMARY));
            }
            Ok(Some(page.within_bounds()))
        }
    }

    /// C8-02: an answer within the page and item limits, its summaries
    /// padded to the protocol's bound with characters JSON escapes, is
    /// cut off at the page that takes it past its bytes of metadata, not
    /// read to the end and loaded whole: the cache and its cursor stay as
    /// the last whole sync left them.
    #[tokio::test]
    async fn an_answer_past_its_bytes_of_metadata_is_cut_off_at_that_page() {
        let (_store, federation, peer) = replica("fed-replica-bytes").await;
        let pair = (&federation, &peer);
        let whole = vec![page(SyncMode::Snapshot, &["1", "2"], false)];
        sync(
            pair,
            whole,
            false,
            crate::federation::Limits::default().sync,
        )
        .await
        .unwrap();
        // Each page is 10 films of about 48 KiB of JSON each: the fourth
        // goes past 1.5 MiB.
        federation.set_limits(crate::federation::Limits {
            sync: SyncLimits {
                bytes: 3 << 19,
                ..crate::federation::Limits::default().sync
            },
            ..crate::federation::Limits::default()
        });
        let mut padded = Padded {
            per_page: 10,
            served: 0,
        };
        let cut = federation
            .cache_sync(
                &record_of(&federation, &peer).await,
                &"plex:1".parse().unwrap(),
                &mut padded,
                in_budget(),
            )
            .await;
        assert!(
            matches!(
                cut,
                Err(ReplicaError::TooLarge {
                    what: "bytes of metadata",
                    ..
                })
            ),
            "{cut:?}"
        );
        assert_eq!(padded.served, 4, "no page read past it");
        assert_eq!(cached(&federation).await, 2);
        let cursor = federation
            .store()
            .cached_library(&ORIGIN.parse().unwrap(), &"plex:1".parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .cursor;
        assert_eq!(cursor.as_deref(), Some("c"), "the last whole sync's");
    }

    /// C8-02: a whole answer that would take the origin's cache past its
    /// bytes of metadata, every library together, is not written.
    #[tokio::test]
    async fn an_answer_past_the_origin_s_bytes_of_metadata_is_not_kept() {
        let (_store, federation, peer) = replica("fed-replica-origin-bytes").await;
        let pair = (&federation, &peer);
        let defaults = crate::federation::Limits::default().sync;
        sync(
            pair,
            vec![page(SyncMode::Snapshot, &["1", "2"], false)],
            false,
            defaults,
        )
        .await
        .unwrap();
        let mut films = page(SyncMode::Changes, &["3", "4"], false);
        for item in &mut films.items {
            item.summary = Some("x".repeat(4_000));
        }
        let small = SyncLimits {
            origin_bytes: 6_000,
            ..defaults
        };
        let cut = sync(pair, vec![films.clone()], false, small).await;
        assert!(
            matches!(
                cut,
                Err(ReplicaError::TooLarge {
                    what: "bytes of metadata cached of the server",
                    ..
                })
            ),
            "{cut:?}"
        );
        assert_eq!(cached(&federation).await, 2);
        sync(pair, vec![films], false, defaults).await.unwrap();
        assert_eq!(cached(&federation).await, 4);
    }

    /// C8-02: the staged items are written a batch at a time, and a sync
    /// of many batches is written as one of a single batch would be: the
    /// new and changed items, those unchanged kept, those gone gone.
    #[tokio::test]
    async fn a_sync_of_many_batches_is_written_whole() {
        let (store, federation, peer) = replica("fed-replica-batches").await;
        let pair = (&federation, &peer);
        let defaults = crate::federation::Limits::default().sync;
        let keys: Vec<String> = (0..350).map(|n| format!("{n:03}")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        sync(
            pair,
            vec![
                page(SyncMode::Snapshot, &keys[..200], true),
                page(SyncMode::Snapshot, &keys[200..], false),
            ],
            false,
            defaults,
        )
        .await
        .unwrap();
        let (_, total) = store
            .cached_page(
                &ORIGIN.parse().unwrap(),
                &"plex:1".parse().unwrap(),
                "movie",
                0,
                1_000,
            )
            .await
            .unwrap();
        assert_eq!(total, 350);
        // Every other film retitled, the last fifty gone.
        let mut changed = page(SyncMode::Changes, &[], false);
        let mut retitled = page(SyncMode::Changes, &keys[..300], false);
        for (n, item) in retitled.items.iter_mut().enumerate() {
            if n % 2 == 0 {
                item.title = format!("Retitled {}", keys[n]);
                *item = item.clone().hashed();
            }
        }
        changed.items = retitled.items;
        changed.removed = keys[300..]
            .iter()
            .map(|key| format!("plex:movie:{key}"))
            .collect();
        sync(pair, vec![changed], false, defaults).await.unwrap();
        let (items, total) = store
            .cached_page(
                &ORIGIN.parse().unwrap(),
                &"plex:1".parse().unwrap(),
                "movie",
                0,
                1_000,
            )
            .await
            .unwrap();
        assert_eq!(total, 300);
        let retitled = items
            .iter()
            .filter(|i| i.title.starts_with("Retitled"))
            .count();
        assert_eq!(retitled, 150);
    }

    /// A very large library (the 2026-10-23 decision): 300,000 tracks are
    /// past the default limits and kept out, and sync once the settings
    /// raise them.
    #[tokio::test]
    async fn a_300k_item_library_syncs_once_the_limits_are_raised() {
        let (_store, federation, peer) = replica("fed-replica-300k").await;
        let pair = (&federation, &peer);
        let keys: Vec<String> = (0..300_000).map(|i| i.to_string()).collect();
        let pages = || {
            let chunks: Vec<&[String]> = keys.chunks(1_000).collect();
            let last = chunks.len() - 1;
            chunks
                .iter()
                .enumerate()
                .map(|(i, keys)| {
                    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                    page(SyncMode::Snapshot, &keys, i != last)
                })
                .collect::<Vec<_>>()
        };
        let defaults = crate::federation::Limits::default().sync;
        let cut = sync(pair, pages(), false, defaults).await;
        assert!(
            matches!(cut, Err(ReplicaError::TooLarge { what: "items", .. })),
            "{cut:?}"
        );
        assert_eq!(cached(&federation).await, 0);

        // What `federation { sync_max_items = 300000; max_cached_items =
        // 300000; }` gives: the config's own test
        // (`a_pair_s_limits_are_today_s_unless_set_and_never_under_their_floor`)
        // has the settings raise the limits to these.
        let raised = SyncLimits {
            items: 300_000,
            origin_items: 300_000,
            ..defaults
        };
        sync(pair, pages(), false, raised).await.unwrap();
        assert_eq!(cached(&federation).await, 300_000);
    }

    #[test]
    fn an_offline_server_is_tried_less_often_each_time_to_a_limit() {
        assert_eq!(retry_after(1), FIRST_RETRY);
        assert_eq!(retry_after(2), FIRST_RETRY * 2);
        assert_eq!(retry_after(40), MAX_RETRY);
    }

    /// A pair's notices: the first sets off a sync, those within
    /// SHARES_CHANGED_EVERY after it are one sync at its end, and a sync
    /// for another reason answers those that wait. Another pair's are its
    /// own.
    #[test]
    fn a_pair_s_notices_are_one_sync_per_interval_at_most() {
        let notices = Notices::default();
        let (a, b) = (PeerId::from("a".to_owned()), PeerId::from("b".to_owned()));
        let start = Instant::now();
        assert!(!notices.take(&a, start), "none came");
        notices.noticed(&a);
        assert!(notices.take(&a, start));
        assert!(!notices.take(&a, start), "taken");
        for _ in 0..3 {
            notices.noticed(&a);
        }
        notices.noticed(&b);
        assert!(notices.take(&b, start));
        let soon = start + SHARES_CHANGED_EVERY - Duration::from_secs(1);
        assert!(!notices.take(&a, soon));
        let then = start + SHARES_CHANGED_EVERY;
        assert!(notices.take(&a, then));
        assert!(
            !notices.take(&a, then + SHARES_CHANGED_EVERY),
            "the three were one"
        );
        notices.noticed(&a);
        notices.answered(&a);
        assert!(!notices.take(&a, then + SHARES_CHANGED_EVERY));
        notices.retain(|peer| *peer == b);
        notices.noticed(&b);
        assert!(!notices.take(&b, start + Duration::from_secs(1)));
    }
}
