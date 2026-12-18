//! A pair this server holds no link to, dialled for a play (FD-118).
//!
//! A pair counts as online only while this server holds a link to it
//! ([`Links`](super::Links)), and a failed sync drops that link for the
//! replica's whole wait. A play or a download of the pair's item does not
//! wait that long: it has the pair dialled now, and waits for that dial
//! at most [`PLAY_DIAL_WAIT`]. It answers `OriginOffline` only if the dial
//! fails, or is not through within that wait.
//!
//! The dial runs on its own, to its end, whoever stops waiting for it: a
//! pin check or a cleanup it started is never cut off part way, and a
//! pair slow to answer is online for the next play. The plays that come
//! while it is on its way wait for the same dial. One that failed, or was
//! not through within a play's wait, is remembered for [`UNREACHED_FOR`]:
//! the plays meanwhile are `OriginOffline` at once, and dial nothing.
//!
//! A dial made so does not sync the pair early: the replica's next sync
//! keeps its schedule.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use spoolframe_federation::Dialed;
use spoolframe_protocol::ServerId;
use spoolframe_types::MediaId;
use tokio::sync::watch;
use tracing::Instrument as _;

use super::Federation;
use super::replica::Connected;
use crate::store::federation::PeerRecord;

/// How long a play waits for a pair this server holds no link to: for
/// the dial on its way, or one made for it. Well inside the client's
/// wait for an answer, and long past a dial of a pair that is up.
pub const PLAY_DIAL_WAIT: Duration = Duration::from_secs(5);

/// How long a play's dial that did not reach a pair is remembered: the
/// plays of its items meanwhile are offline at once. A link kept to it
/// meanwhile, by any dial, forgets it.
pub const UNREACHED_FOR: Duration = Duration::from_secs(30);

/// The play dials on their way, by origin, each with what its outcome is
/// told on: `Some(true)` once the pair is reached.
#[derive(Debug)]
pub(super) struct Redials {
    on_way: parking_lot::Mutex<HashMap<ServerId, watch::Receiver<Option<bool>>>>,
    /// How long a play waits for a dial.
    wait: Duration,
}

impl Redials {
    pub(super) fn new(wait: Duration) -> Self {
        Self {
            on_way: parking_lot::Mutex::default(),
            wait,
        }
    }
}

/// A play dial on its way to `origin`, until it is dropped: the next play
/// dials anew.
struct OnWay<'a> {
    redials: &'a Redials,
    origin: ServerId,
    told: watch::Sender<Option<bool>>,
}

impl Drop for OnWay<'_> {
    fn drop(&mut self) {
        let mut on_way = self.redials.on_way.lock();
        if on_way
            .get(&self.origin)
            .is_some_and(|waiting| waiting.same_channel(&self.told.subscribe()))
        {
            on_way.remove(&self.origin);
        }
    }
}

/// Whether an ask of a pair dials it when this server holds no link to
/// it (FD-118).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dial {
    /// A play or a download: the pair is dialled now, within a play's
    /// wait.
    ForPlay,
    /// Anything else (a status, a cancel): nothing is dialled for it but
    /// the client protocol.
    Never,
}

impl Federation {
    /// The link to `peer`, a live pair, for a play or a download of its
    /// item: the one held, or, with none, the one a dial made now (or the
    /// dial on its way) within the play's wait. `None`: the pair is
    /// offline, or was not reached lately.
    pub(super) async fn link_for_play(&self, peer: &PeerRecord) -> Option<Arc<Dialed>> {
        if let Some(dialed) = self.links.pinned(peer) {
            return Some(dialed);
        }
        self.wait_for_link(peer).await
    }

    /// Whether `item`, a paired server's, plays now: its pair is live and
    /// a link to it is held, or made now ([`Federation::link_for_play`]).
    pub(super) async fn reach_for_play(&self, item: &MediaId) -> bool {
        let Ok(routed) = self.remote_peer(item).await else {
            return false;
        };
        self.link_for_play(routed.peer()).await.is_some()
    }

    /// [`Federation::link_for_play`] with no link held: in a `federation
    /// redial` span, which says how the wait went and names nothing.
    #[tracing::instrument(
        name = "federation redial",
        skip_all,
        fields(outcome = tracing::field::Empty)
    )]
    async fn wait_for_link(&self, peer: &PeerRecord) -> Option<Arc<Dialed>> {
        let span = tracing::Span::current();
        if self
            .links
            .unreached_within(peer, self.store().clock().now(), UNREACHED_FOR)
        {
            span.record("outcome", "unreached_lately");
            return None;
        }
        let Some(mut told) = self.dial_for_plays(peer) else {
            span.record("outcome", "not_attached");
            return None;
        };
        let outcome =
            match tokio::time::timeout(self.redials.wait, told.wait_for(Option::is_some)).await {
                Ok(Ok(reached)) if *reached == Some(true) => "ok",
                Ok(_) => "offline",
                Err(_) => {
                    // Not through within the wait: offline to the plays from
                    // now, until the dial, still on its way, keeps a link.
                    self.links.unreached(peer, self.store().clock().now());
                    "timed_out"
                }
            };
        span.record("outcome", outcome);
        self.links.pinned(peer)
    }

    /// Whether a play's dial of `origin` is on its way: for tests.
    #[cfg(test)]
    pub(super) fn dial_on_way(&self, origin: &ServerId) -> bool {
        self.redials.on_way.lock().contains_key(origin)
    }

    /// The dial of `peer` on its way for the plays, or a new one, run on
    /// its own: what its outcome is told on. `None` before the endpoint is
    /// attached, when nothing dials.
    fn dial_for_plays(&self, peer: &PeerRecord) -> Option<watch::Receiver<Option<bool>>> {
        let mut on_way = self.redials.on_way.lock();
        if let Some(waiting) = on_way.get(&peer.server_id) {
            return Some(waiting.clone());
        }
        let me = self.me.get()?.upgrade()?;
        let (told, waiting) = watch::channel(None);
        on_way.insert(peer.server_id.clone(), waiting.clone());
        let peer = peer.clone();
        tokio::spawn(
            async move { me.dial_for_play(&peer, told).await }
                .instrument(tracing::info_span!(parent: None, "federation play dial")),
        );
        Some(waiting)
    }

    /// Dial `peer` for the plays waiting on `told`, to the end, and tell
    /// them how it went. One that failed is remembered: the plays meanwhile
    /// are offline at once.
    async fn dial_for_play(&self, peer: &PeerRecord, told: watch::Sender<Option<bool>>) {
        let on_way = OnWay {
            redials: &self.redials,
            origin: peer.server_id.clone(),
            told,
        };
        let dialled = self.connect(peer).await;
        match &dialled {
            Ok(Connected::Dialled) => tracing::info!(
                peer = %peer.endpoint_id,
                name = %peer.display_name,
                "a play reconnected a paired server"
            ),
            Ok(Connected::Already) => {}
            Err(e) => {
                self.links.unreached(peer, self.store().clock().now());
                tracing::debug!(error = e.kind(), "a play could not reach a paired server");
            }
        }
        on_way.told.send_replace(Some(dialled.is_ok()));
    }
}
