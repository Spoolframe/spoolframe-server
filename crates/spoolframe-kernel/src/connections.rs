//! The open client connections and who they are (PX-10): every
//! connection the endpoint holds, by its number, with what admission let
//! it hold, and the requests in hand of paired servers' sessions. Both
//! handlers and the endpoint read it; it names nothing above the kernel.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

use iroh::EndpointId;
use iroh::endpoint::Connection;
use tokio::sync::watch;

use crate::admission::{self, Admission, Peer, PeerKind};
use crate::store::federation::PeerId;

/// What the server knows about who is on the other end of a connection.
/// Only the endpoint is proven by the connection itself; which user is
/// acting is a property of each request's session (P1-12), so one
/// connection can carry several users.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionAuth {
    /// A client endpoint. Its requests are anonymous unless they carry a
    /// session. Also a server on `spoolframe/federation/1` that is not a
    /// live pair's (P8-01).
    Anonymous { endpoint: EndpointId },
    /// A paired server on `spoolframe/federation/1` (P8-01): its endpoint
    /// and the server id it is pinned with.
    FederationPeer {
        endpoint: EndpointId,
        peer: spoolframe_protocol::ServerId,
    },
}

/// The open client connections and their auth state, with who may open
/// more (PX-10).
#[derive(Debug, Clone, Default)]
pub struct Connections {
    peers: Arc<Mutex<HashMap<usize, Arc<Peer>>>>,
    admission: Admission,
    /// The requests in hand on connections let in by a paired server's
    /// sessions alone: by pair, and in all.
    remote_requests: Arc<Mutex<RemoteRequests>>,
}

/// How many requests of paired servers' sessions are in hand: every
/// pair's together (watched, so a test waits for one to end), and each
/// pair's by its row.
#[derive(Debug)]
struct RemoteRequests {
    all: watch::Sender<usize>,
    by_pair: HashMap<PeerId, usize>,
}

impl Default for RemoteRequests {
    fn default() -> Self {
        Self {
            all: watch::Sender::new(0),
            by_pair: HashMap::new(),
        }
    }
}

/// One request's place among its pairs' `RemoteRequests`, given back
/// when dropped.
#[derive(Debug)]
pub struct RemotePlace {
    requests: Arc<Mutex<RemoteRequests>>,
    pairs: Vec<PeerId>,
}

impl Drop for RemotePlace {
    fn drop(&mut self) {
        let mut requests = self.requests.lock();
        requests.all.send_modify(|n| *n = n.saturating_sub(1));
        for pair in &self.pairs {
            if let Some(mine) = requests.by_pair.get_mut(pair) {
                *mine = mine.saturating_sub(1);
                if *mine == 0 {
                    requests.by_pair.remove(pair);
                }
            }
        }
    }
}

/// The devices' connections among `peers`: what signing in and out is
/// about. A server's federation connection has no session.
fn devices(peers: &HashMap<usize, Arc<Peer>>) -> impl Iterator<Item = (&usize, &Arc<Peer>)> {
    peers
        .iter()
        .filter(|(_, peer)| *peer.kind() == PeerKind::Device)
}

impl Connections {
    pub fn new(admission: Admission) -> Self {
        Self {
            peers: Arc::default(),
            admission,
            remote_requests: Arc::default(),
        }
    }

    /// A place for a request of pairs `pairs`' sessions, if there is one:
    /// each pair's together hold [`Admission::max_pair_remote_connections`]
    /// connections' worth of [`Admission::remote_requests_each`], every
    /// pair's [`Admission::max_all_remote_connections`] connections' worth.
    /// A connection held under several pairs' sessions takes a place of
    /// each of them (D8-02), so it never spends one pair's share as
    /// another's. Held while it is kept.
    pub fn take_remote_request(&self, pairs: &[PeerId]) -> Option<RemotePlace> {
        let each = self.admission.remote_requests_each;
        let mut requests = self.remote_requests.lock();
        let full = |pair: &PeerId| {
            requests.by_pair.get(pair).copied().unwrap_or(0)
                >= self.admission.max_pair_remote_connections * each
        };
        if *requests.all.borrow() >= self.admission.max_all_remote_connections * each
            || pairs.iter().any(full)
        {
            return None;
        }
        requests.all.send_modify(|n| *n += 1);
        for pair in pairs {
            *requests.by_pair.entry(pair.clone()).or_insert(0) += 1;
        }
        Some(RemotePlace {
            requests: self.remote_requests.clone(),
            pairs: pairs.to_vec(),
        })
    }

    /// How many requests of paired servers' sessions are in hand, as it
    /// changes: for tests, which wait for a stream to end.
    #[cfg(any(test, feature = "test-support"))]
    pub fn remote_requests_in_hand(&self) -> watch::Receiver<usize> {
        self.remote_requests.lock().all.subscribe()
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, HashMap<usize, Arc<Peer>>> {
        self.peers.lock()
    }

    /// The device of open connection `id`.
    pub fn endpoint(&self, id: usize) -> Option<EndpointId> {
        self.lock().get(&id).map(|peer| peer.endpoint)
    }

    /// Hold open connection `id` while the guard lives, as a stream being
    /// answered is: a sign-out lets it finish first.
    pub fn keep_open(&self, id: usize) -> Option<admission::Answering> {
        self.lock().get(&id).map(Peer::answering)
    }

    pub fn admission(&self) -> Admission {
        self.admission
    }

    /// How many open client connections go straight to their device now,
    /// and how many through a relay (P6-03): what remote access costs.
    /// One with no path selected yet is neither.
    pub fn paths(&self) -> (usize, usize) {
        let (mut direct, mut relayed) = (0, 0);
        for peer in self.lock().values() {
            match peer.relayed() {
                Some(false) => direct += 1,
                Some(true) => relayed += 1,
                None => {}
            }
        }
        (direct, relayed)
    }

    /// Every open connection: the client protocol's, and federation's.
    pub fn snapshot(&self) -> Vec<ConnectionAuth> {
        self.lock()
            .values()
            .map(|peer| match peer.kind() {
                PeerKind::Federation(Some(server)) => ConnectionAuth::FederationPeer {
                    endpoint: peer.endpoint,
                    peer: server.clone(),
                },
                PeerKind::Federation(None) | PeerKind::Device => ConnectionAuth::Anonymous {
                    endpoint: peer.endpoint,
                },
            })
            .collect()
    }

    /// Hold `connection`, if there is room: a signed-in device (`known`)
    /// always, with the normal limits; a stranger only while fewer than
    /// [`Admission::max_strangers`] are held.
    pub fn admit(&self, connection: &Connection, known: bool, local: bool) -> Option<Arc<Peer>> {
        self.hold(Peer::new(connection), connection, known, local)
    }

    /// Hold the connection of a device known here by pairs `pairs`'
    /// sessions alone (C8-04), with the normal limits, while its endpoint
    /// holds fewer than [`Admission::max_remote_connections`] such, each
    /// of its pairs' endpoints fewer than
    /// [`Admission::max_pair_remote_connections`] and every endpoint's
    /// fewer than [`Admission::max_all_remote_connections`]. A device in
    /// several pairs' sessions counts in each pair's share (D8-02). "Known"
    /// is not a local user here: a paired server holding one session must
    /// not hold connections without end.
    pub fn admit_remote(&self, connection: &Connection, pairs: Vec<PeerId>) -> Option<Arc<Peer>> {
        self.hold(Peer::remote(connection, pairs), connection, true, false)
    }

    /// Hold a server's `spoolframe/federation/1` connection (P8-01) as
    /// [`Connections::admit`] holds a device's: a live pair's (`peer`)
    /// with the normal limits, while its key holds fewer than
    /// [`Admission::max_pair_connections`] and every pair's fewer than
    /// [`Admission::max_paired_connections`] (F8-07); a stranger's on the
    /// same cap as devices that are not signed in.
    pub fn admit_federation(
        &self,
        connection: &Connection,
        peer: Option<spoolframe_protocol::ServerId>,
    ) -> Option<Arc<Peer>> {
        let known = peer.is_some();
        self.hold(Peer::federation(connection, peer), connection, known, false)
    }

    fn hold(
        &self,
        peer: Peer,
        connection: &Connection,
        known: bool,
        local: bool,
    ) -> Option<Arc<Peer>> {
        let mut peers = self.lock();
        if !known
            && peers.values().filter(|peer| !peer.known()).count() >= self.admission.max_strangers
        {
            return None;
        }
        // Counted under the same lock as the insert, so connections at
        // once never pass a cap.
        if matches!(peer.kind(), PeerKind::Federation(Some(_))) {
            let (all, this_key) = peers
                .values()
                .filter(|held| matches!(held.kind(), PeerKind::Federation(Some(_))))
                .fold((0, 0), |(all, mine), held| {
                    (all + 1, mine + usize::from(held.endpoint == peer.endpoint))
                });
            if all >= self.admission.max_paired_connections
                || this_key >= self.admission.max_pair_connections
            {
                return None;
            }
        }
        let pairs = peer.remote_pairs();
        if !pairs.is_empty() && !self.remote_room(&peers, &peer.endpoint, &pairs) {
            return None;
        }
        let peer = Arc::new(peer);
        if known {
            peer.raise();
        }
        if local {
            peer.note_local();
        }
        peers.insert(connection.stable_id(), peer.clone());
        Some(peer)
    }

    /// Whether `peers` leave room for one more connection of `endpoint`'s
    /// held by pairs `pairs`' sessions alone: under the endpoint's cap,
    /// each of those pairs' shares, and every pair's together.
    fn remote_room(
        &self,
        peers: &HashMap<usize, Arc<Peer>>,
        endpoint: &EndpointId,
        pairs: &[PeerId],
    ) -> bool {
        let held: Vec<(EndpointId, Vec<PeerId>)> = peers
            .values()
            .map(|held| (held.endpoint, held.remote_pairs()))
            .filter(|(_, of)| !of.is_empty())
            .collect();
        let this_key = held.iter().filter(|(e, _)| e == endpoint).count();
        held.len() < self.admission.max_all_remote_connections
            && self.pairs_have_room(peers, pairs)
            && this_key < self.admission.max_remote_connections
    }

    /// Whether each of `pairs` holds fewer than
    /// [`Admission::max_pair_remote_connections`] of `peers`.
    fn pairs_have_room(&self, peers: &HashMap<usize, Arc<Peer>>, pairs: &[PeerId]) -> bool {
        pairs.iter().all(|pair| {
            peers
                .values()
                .filter(|held| held.remote_pairs().contains(pair))
                .count()
                < self.admission.max_pair_remote_connections
        })
    }

    /// `endpoint` redeemed a paired server's token (Z8-01): its sessions
    /// here are pairs `pairs`' alone. Each of its connections that holds
    /// no session of this server's own counts under every one of those
    /// pairs from now on, as one let in by them would: one held so
    /// already takes the pairs as they are now, if each it joins has room
    /// for it (W4); a stranger's gets the normal limits only while the
    /// remote caps have room for it. Either is closed `BUSY` once its
    /// streams are answered otherwise ([`Peer::refuse`]), as one more past
    /// the caps is. A device signed
    /// in here is left as it is. The ids raised.
    pub fn remote_signed_in(&self, endpoint: &EndpointId, pairs: &[PeerId]) -> Vec<usize> {
        let mut raised = Vec::new();
        if pairs.is_empty() {
            return raised;
        }
        let peers = self.lock();
        let mine: Vec<(usize, Arc<Peer>)> = devices(&peers)
            .filter(|(_, p)| &p.endpoint == endpoint)
            .map(|(id, p)| (*id, p.clone()))
            .collect();
        for (id, peer) in mine {
            let held_by = peer.remote_pairs();
            if !held_by.is_empty() {
                // Already counted, so the caps it fills are not asked
                // again; only the pairs it joins now, whose shares it
                // would spend without a place (W4).
                let joined: Vec<PeerId> = pairs
                    .iter()
                    .filter(|pair| !held_by.contains(pair))
                    .cloned()
                    .collect();
                if self.pairs_have_room(&peers, &joined) {
                    peer.set_remote_pairs(pairs.to_vec());
                } else {
                    peer.refuse(self.admission.sign_out_drain);
                }
            } else if !peer.known() {
                if self.remote_room(&peers, endpoint, pairs) {
                    peer.set_remote_pairs(pairs.to_vec());
                    peer.raise();
                    raised.push(id);
                } else {
                    peer.refuse(self.admission.sign_out_drain);
                }
            }
        }
        raised
    }

    pub fn remove(&self, id: usize) {
        self.lock().remove(&id);
    }

    /// Connection `id`'s client stops when a newer connection of its device
    /// replaces it, rather than dial again: it said so in its `Hello`.
    pub fn stops_when_replaced(&self, id: usize) {
        if let Some(peer) = self.lock().get(&id) {
            peer.note_stops_when_replaced();
        }
    }

    /// Connection `id` said `Hello`: close every other client connection
    /// of its device ([`Peer::replace`]), when both are a device's own,
    /// signed in here ([`Peer::replaceable`]). A device runs one connection
    /// at a time, and one that dials again has given the older up; that
    /// one would linger until its idle timeout, and iroh would select no
    /// path for the newer while it did (#4). Only an older connection whose
    /// client stops when replaced is closed ([`Connections::stops_when_replaced`]):
    /// a 0.21 client dials again at once, and two on one device key would
    /// close each other in a loop. How many were closed.
    pub fn replace_older(&self, id: usize) -> usize {
        let peers = self.lock();
        let Some(newer) = peers.get(&id).filter(|p| p.replaceable()) else {
            return 0;
        };
        let mut replaced = 0;
        for (_, peer) in devices(&peers).filter(|(other, p)| {
            **other != id && p.endpoint == newer.endpoint && p.replaceable_by_newer()
        }) {
            peer.replace();
            replaced += 1;
        }
        replaced
    }

    /// Whether `endpoint` has a client connection open.
    pub fn has_endpoint(&self, endpoint: &EndpointId) -> bool {
        devices(&self.lock()).any(|(_, peer)| &peer.endpoint == endpoint)
    }

    /// `endpoint` signed in, as `user` when known, a local user if
    /// `local` (else a portable guest, P7-06): each of its connections
    /// gets the normal limits. Their ids.
    pub fn signed_in(&self, endpoint: &EndpointId, user: Option<&str>, local: bool) -> Vec<usize> {
        let mut raised = Vec::new();
        for (id, peer) in devices(&self.lock()).filter(|(_, p)| &p.endpoint == endpoint) {
            peer.raise();
            peer.note_own_session();
            if local {
                peer.note_local();
            }
            peer.note_signed_in(user);
            raised.push(*id);
        }
        raised
    }

    /// Whether connection `id` is signed in, and not signed out since.
    pub fn is_signed_in(&self, id: usize) -> bool {
        self.lock().get(&id).is_some_and(|peer| peer.signed_in())
    }

    /// The endpoints of the client connections that have the normal
    /// limits. A paired server's has them too, with no session behind it.
    pub fn known_endpoints(&self) -> Vec<EndpointId> {
        let mut endpoints: Vec<_> = devices(&self.lock())
            .filter(|(_, peer)| peer.known())
            .map(|(_, peer)| peer.endpoint)
            .collect();
        endpoints.sort();
        endpoints.dedup();
        endpoints
    }

    /// `endpoint` has no live session left: close its signed-in
    /// connections. Only those: the check that found no session was made
    /// a moment ago, and a connection the device opened since, not signed
    /// in yet (as an app does once signed out, to sign in again), is not
    /// one it ended.
    pub fn sign_out(&self, endpoint: &EndpointId) {
        for (_, peer) in devices(&self.lock()).filter(|(_, p)| &p.endpoint == endpoint && p.known())
        {
            peer.sign_out(self.admission.sign_out_drain);
        }
    }
}
