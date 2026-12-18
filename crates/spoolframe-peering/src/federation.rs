//! Federation (P8-01): this server's pairs with others, over
//! `spoolframe-federation`'s handler and dialler; what it shares with them
//! (P8-03's grants), and how it answers their replication (P8-02).
//!
//! Experimental: there is a [`Federation`] only while
//! `experimental.federation` is on. Off, `spoolframe/federation/1` closes
//! at once and a `federation` invite is refused, as before P8.
//!
//! Both sides of a pair keep a `federation_peers` row. The server whose
//! `federation` invite is redeemed (SA) pins the redeemer's endpoint and
//! server id ([`Peers::redeem`]); the redeemer (SB) keeps SA's as its
//! admin pasted SA's link ([`Federation::redeem_link`]).
//!
//! A stranger on the ALPN is held, counted and limited as a device with no
//! session is on the client protocol: the same cap on held connections,
//! the same strangers' budget for a redemption, and the same count of
//! wrong guesses at a code (`invite@<endpoint>`), which a refused stream
//! adds to as a wrong code does. A new key that says it is a paired
//! server spends from the same budget each time it says hello, so turning
//! keys does not escape the count each key has.

mod answer;
pub mod cache;
mod copies;
mod downloads;
mod exposure;
mod grants;
pub mod items;
mod limits;
mod media;
mod pairing_keys;
#[cfg(test)]
mod pinning;
mod proxy;
mod redeem;
mod redial;
#[cfg(test)]
mod redialing;
mod replica;
pub mod stats;
mod subtitles;
#[cfg(test)]
mod test_holds;
#[cfg(any(test, feature = "test-support"))]
pub mod test_pairs;
mod tokens;

pub use cache::{Links, PeerCache};
pub use copies::{PlayFromError, Viewer};
pub use downloads::{DownloadHold, RemoteDownloadRead, RemoteStatuses};
pub use exposure::{PeerPage, PlayDay, Received, ServerRowError};
pub use grants::ShareError;
pub use limits::Limits;
pub use media::RemoteItem;
pub use proxy::{
    ORIGIN_STALL, ProxyError, ProxyStart, ProxyStarted, Relay, RelayedRead, RemotePlay, Stalling,
    error_kind,
};
pub use redeem::PlayTokenError;
pub use redial::{PLAY_DIAL_WAIT, UNREACHED_FOR};
pub use replica::{DEFAULT_SYNC_EVERY, ReplicaError, SyncLimits};
pub use tokens::{AssertError, PLAY_TOKEN_LIFETIME};

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use spoolframe_catalog::Catalog;
use spoolframe_federation::{
    DialError, Dialed, FederationProtocol, Greeted, HelloFailed, Live, Peers, PlayClient,
    Strangers, UnpairedHere,
};
use spoolframe_protocol::federation::{
    MAX_HINTS, PROTOCOL_VERSION, PairingRefused, PeerHello, PeerInfo, RedeemPairing, Standing,
    server_name,
};
use spoolframe_protocol::invite::{InviteLinkKind, is_relay_url, parse_link};
use spoolframe_protocol::invite_admin::InviteKind as LinkedKind;
use spoolframe_protocol::{
    EndpointKey, Error as ProtocolError, Hello, InviteLookupOutcome, LookupInvite, Reply, Request,
    Response, ServerId, close,
};
use spoolframe_types::Platform;

use crate::announce::ServerName;
use crate::announce::Told;
use crate::auth::Auth;
use crate::connections::Connections;
use crate::invites::RedeemError;
use crate::keyed_locks::KeyedLocks;
use crate::store::StoreError;
use crate::store::federation::{
    ExpectedKey, HeldKey, KeyHold, NewPeer, PairRedeemed, PeerError, PeerId, PeerRecord,
};
use crate::store::federation_cache::FileLimits;
use crate::store::invites::{InviteKind, InviteState};

/// This server's federation: its pairs, the handler that answers the
/// ALPN, and what dials other servers.
pub struct Federation {
    auth: Auth,
    /// The libraries this server serves: what it may share (P8-03).
    catalog: Arc<dyn Catalog>,
    server_id: ServerId,
    name: ServerName,
    live: Live,
    /// The endpoint, once it is up.
    attached: OnceLock<Attached>,
    /// What the pairs share with this server, cached (P8-02).
    cache: Arc<PeerCache>,
    /// The connections the replica holds to the pairs.
    links: Arc<Links>,
    /// Each origin's sync lock ([`replica`]): the replica's and an
    /// admin's never run at once.
    syncing: KeyedLocks,
    /// One dial at a time to each origin, the replica's or a refresh's
    /// (C8-05): apart from `syncing`, which an unpairing waits on.
    dialing: KeyedLocks,
    /// The dials a play makes of a pair it holds no link to, shared by
    /// the plays that come meanwhile (FD-118).
    redials: redial::Redials,
    /// This federation, for what runs on its own: a play's dial (FD-118).
    /// Set as the endpoint is attached; nothing dials before that.
    me: OnceLock<std::sync::Weak<Federation>>,
    /// Pairing with a server, by key (hex), by link here or by its
    /// redeeming an invite of this server's, and telling it this server
    /// unpaired: a notice is not sent while, or once, a pairing with it
    /// is under way, so a late notice never meets a pair made meanwhile.
    /// Neither waits on the other.
    pairing: Arc<pairing_keys::PairingKeys>,
    /// How the pairs' asks of this server are paced (H2).
    answering: answer::Answering,
    /// `federation.sync_interval_secs`.
    sync_every: parking_lot::Mutex<Duration>,
    /// What a pair may send and ask (P8-04).
    limits: parking_lot::Mutex<Limits>,
    /// [`Limits::max_streams`], as the handler reads it for each
    /// connection.
    max_streams: Arc<AtomicUsize>,
    /// Wakes the replica before its next tick: a pair made, a setting
    /// changed.
    wake: Arc<tokio::sync::Notify>,
    /// The pairs that said what they share with this server changed, and
    /// when each last set off a sync ([`replica::Notices`]).
    notices: replica::Notices,
    /// The pairs whose last sync failed: synced at the replica's next
    /// look once their wait is out, however they were dialled again
    /// meanwhile (FD-118).
    owed: parking_lot::Mutex<std::collections::HashSet<PeerId>>,
    /// The connections this server plays its pairs' items through
    /// (proxy mode, P8-04).
    plays: Arc<proxy::PlayClients>,
    /// The tokens granted to devices, by user, item and device, and when:
    /// a device's play that falls back to proxy mode is not counted twice
    /// (P8-04).
    device_grants: tokens::DeviceGrants,
    /// This server's sessions on its pairs' servers for its users'
    /// downloads (P8-07).
    download_sessions: Arc<downloads::DownloadSessions>,
    /// This server's own downloads: what it makes for its pairs' users,
    /// and tells its users of theirs (P8-07). Set once, at start.
    downloads: OnceLock<Arc<crate::downloads::Downloads>>,
    /// This server's subtitle downloads: what its pairs' users search with,
    /// and what its own users' downloads of the pairs' items count
    /// against (P8-07). Set once, at start.
    subtitle_downloads: OnceLock<Arc<crate::subtitle_downloads::SubtitleDownloads>>,
    /// The keys whose relay answers no longer hold: a pair's old key once
    /// its new one is confirmed, and an unpaired server's
    /// ([`crate::relay_access`] tells the relays at once).
    revoked: tokio::sync::broadcast::Sender<EndpointId>,
    /// Which hosts the pairs' relays may be on (M8-07).
    relay_hosts: RelayHosts,
    /// What the metrics read of it (P3-14).
    stats: stats::Stats,
    /// Where a test holds the federation mid-way through a race.
    #[cfg(test)]
    holds: test_holds::Holds,
}

/// The keys revoked that a relay connection may fall behind by before it
/// is closed: an admin's unpairings and key confirmations, so a few.
const REVOKED_KEPT: usize = 64;

/// Where and how this server caches what its pairs share (P8-02).
#[derive(Debug, Clone)]
pub struct ReplicaSettings {
    /// The directory the artwork files go in, one per origin.
    pub dir: PathBuf,
    /// The time between two syncs of a pair.
    pub sync_every: Duration,
    /// The most each origin's artwork files take, in bytes.
    pub cache_max_bytes: u64,
    /// The most every origin's artwork files take together, in bytes.
    pub cache_total_bytes: u64,
    /// What a pair may send and ask (P8-04).
    pub limits: Limits,
    /// How long a play waits for a pair this server holds no link to
    /// (FD-118): [`PLAY_DIAL_WAIT`] unless a test shortens it.
    pub play_dial_wait: Duration,
}

impl ReplicaSettings {
    /// The defaults, with the files under `dir`.
    pub fn in_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            sync_every: DEFAULT_SYNC_EVERY,
            cache_max_bytes: cache::DEFAULT_MAX_BYTES,
            cache_total_bytes: cache::DEFAULT_TOTAL_BYTES,
            limits: Limits::default(),
            play_dial_wait: PLAY_DIAL_WAIT,
        }
    }
}

/// What the endpoint gives, once it binds.
#[derive(Debug)]
struct Attached {
    endpoint: Endpoint,
    connections: Connections,
    told: Told,
}

/// Why redeeming another server's pairing link made no pair.
#[derive(Debug, thiserror::Error)]
pub enum PairError {
    #[error("that is not an invite link")]
    NotALink,
    /// A link with no code only finds a server.
    #[error("the link has no invite code")]
    NoCode,
    #[error("the link is an invite for an account, not to pair a server")]
    WrongKind,
    #[error("that link is this server's own, or names this server's id")]
    Itself,
    #[error("this server is starting; try again in a moment")]
    Starting,
    /// This server has a live pair with that server, by key or by id.
    #[error("the servers are paired already")]
    AlreadyPaired,
    /// The other server holds this server's key for its admin to confirm.
    #[error("the other server holds this server's new key until its admin confirms it")]
    KeyHeld,
    #[error(transparent)]
    Dial(#[from] DialError),
    /// The other server answered with what is not a server's.
    #[error("the other server answered with an id that is not one: {0}")]
    Unexpected(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl PairError {
    /// What went wrong, as a span's `outcome` says it.
    fn kind(&self) -> &'static str {
        match self {
            PairError::NotALink => "not_a_link",
            PairError::NoCode => "no_code",
            PairError::WrongKind => "wrong_kind",
            PairError::Itself => "itself",
            PairError::Starting => "starting",
            PairError::AlreadyPaired => "already_paired",
            PairError::KeyHeld => "key_held",
            PairError::Dial(e) => dial_kind(e),
            PairError::Unexpected(_) => "unexpected",
            PairError::Store(_) => "store",
        }
    }
}

/// A pairing refusal, as a span's `outcome` says it.
fn refused_kind(refused: &PairingRefused) -> &'static str {
    match refused {
        PairingRefused::RateLimited { .. } => "rate_limited",
        PairingRefused::ServerIdChanged => "server_id_changed",
        PairingRefused::KeyRefused => "key_refused",
        PairingRefused::AlreadyPaired => "already_paired",
        PairingRefused::InviteExpired => "invite_expired",
        PairingRefused::InviteExhausted => "invite_exhausted",
        PairingRefused::WrongInviteKind => "wrong_invite_kind",
        PairingRefused::InviteInvalid => "invite_invalid",
        PairingRefused::SameServerId => "same_server_id",
        _ => "refused",
    }
}

impl std::fmt::Debug for Federation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Federation")
            .field("server_id", &self.server_id)
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

/// What went wrong with a dial or a pair's answer, as a span's `outcome`
/// says it: a fixed word, never what the other server sent.
pub(crate) fn dial_kind(e: &DialError) -> &'static str {
    match e {
        DialError::Unreachable(_) => "unreachable",
        DialError::Broken(_) => "broken",
        DialError::Refused(_) => "refused",
        DialError::OutOfTurn => "out_of_turn",
        DialError::NotShared => "not_shared",
        DialError::NotFound => "not_found",
        DialError::Unavailable => "unavailable",
        DialError::NotGranted(_) => "not_granted",
        DialError::Failed(_) => "failed",
        DialError::NoRandomness(_) => "no_randomness",
    }
}

/// `outcome` recorded on the span this runs in: `ok`, or `kind` of the
/// error.
pub(crate) fn record_outcome<T, E, K: AsRef<str>>(
    result: &Result<T, E>,
    kind: impl FnOnce(&E) -> K,
) {
    let span = tracing::Span::current();
    match result {
        Ok(_) => span.record("outcome", "ok"),
        Err(e) => span.record("outcome", kind(e).as_ref()),
    };
}

/// Text a peer sent, as the log takes it when nothing has checked it
/// (Z8-07): cut to 64 characters, and logged `?`, so a control character
/// in it is escaped and forges no line.
fn logged(text: &str) -> String {
    text.chars().take(64).collect()
}

impl Federation {
    /// Federation for server `server_id`, called `name`, over `auth`'s
    /// store and limits, sharing from `catalog`, and caching what its pairs
    /// share as `replica` says.
    pub fn new(
        auth: Auth,
        catalog: Arc<dyn Catalog>,
        server_id: ServerId,
        name: ServerName,
        replica: ReplicaSettings,
    ) -> Self {
        let links = Arc::new(Links::default());
        let cache = Arc::new(PeerCache::new(
            auth.store().clone(),
            replica.dir,
            FileLimits {
                per_origin: replica.cache_max_bytes,
                total: replica.cache_total_bytes,
            },
            links.clone(),
        ));
        Self {
            auth,
            catalog,
            server_id,
            name,
            live: Live::default(),
            attached: OnceLock::new(),
            cache,
            links,
            syncing: KeyedLocks::default(),
            dialing: KeyedLocks::default(),
            redials: redial::Redials::new(replica.play_dial_wait),
            me: OnceLock::new(),
            pairing: Arc::default(),
            answering: answer::Answering::default(),
            sync_every: parking_lot::Mutex::new(replica.sync_every),
            limits: parking_lot::Mutex::new(replica.limits),
            max_streams: Arc::new(AtomicUsize::new(replica.limits.max_streams)),
            wake: Arc::default(),
            notices: replica::Notices::default(),
            owed: parking_lot::Mutex::default(),
            plays: Arc::default(),
            device_grants: parking_lot::Mutex::default(),
            download_sessions: Arc::default(),
            downloads: OnceLock::new(),
            subtitle_downloads: OnceLock::new(),
            revoked: tokio::sync::broadcast::Sender::new(REVOKED_KEPT),
            relay_hosts: RelayHosts::default(),
            stats: stats::Stats::default(),
            #[cfg(test)]
            holds: test_holds::Holds::default(),
        }
    }

    /// The walks kept for the pairs go out of date as `changes` says
    /// (RFC-007): the catalog's.
    #[must_use]
    pub fn following_plex(mut self, changes: Arc<spoolframe_plex::Changes>) -> Self {
        self.answering.follow(changes);
        self
    }

    /// What it counts, for the metrics (P3-14).
    pub fn stats(&self) -> &stats::Stats {
        &self.stats
    }

    /// Count the live pairs, those online, and the cache's bytes, for the
    /// metrics: a few reads of the store, made every few seconds rather
    /// than at each scrape. A read that fails keeps the last count.
    pub async fn take_census(&self) {
        let peers = match self.store().federation_peers().await {
            Ok(peers) => peers,
            Err(e) => {
                tracing::warn!(error = %e, "cannot count the paired servers");
                return;
            }
        };
        let live: Vec<PeerRecord> = peers.into_iter().filter(PeerRecord::live).collect();
        let online = live.iter().filter(|p| self.online(&p.server_id)).count();
        let cache_bytes = match self.store().cached_bytes_total().await {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the federation cache's size");
                self.stats.counts().census.cache_bytes
            }
        };
        self.stats.set_census(stats::Census {
            peers: live.len() as u64,
            online: online as u64,
            cache_bytes,
        });
    }

    /// The pairs' relays on any host are kept and dialled, for a test
    /// whose own relay is on loopback (M8-07 holds every other to a public
    /// host): this server's alone.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_inner_relays(mut self, inner: bool) -> Self {
        self.relay_hosts.inner = inner;
        self
    }

    /// Close and forget the link to `origin`, as a failed sync does: for
    /// tests of what dials it again.
    #[cfg(any(test, feature = "test-support"))]
    pub fn drop_link(&self, origin: &ServerId) {
        self.links.drop_origin(origin);
    }

    /// This server's downloads (P8-07): what it cancels for a pair's users
    /// when a grant or the pair ends, and where its users hear of their
    /// downloads of the pairs' items. Once, at start.
    pub fn attach_downloads(&self, downloads: Arc<crate::downloads::Downloads>) {
        let _ = self.downloads.set(downloads);
    }

    /// The endpoint is up: what dials from it, holds its connections and
    /// tells where it is. The replica starts (P8-02).
    pub fn attach(self: &Arc<Self>, endpoint: Endpoint, connections: Connections, told: Told) {
        self.knows_itself();
        if self
            .attached
            .set(Attached {
                endpoint,
                connections,
                told,
            })
            .is_ok()
        {
            self.start_replica();
        }
    }

    /// As [`Federation::attach`], without starting the replica: a test
    /// dials and syncs when it says.
    #[cfg(test)]
    pub(crate) fn attach_quietly(self: &Arc<Self>, endpoint: Endpoint) {
        self.knows_itself();
        let told = Told::new(
            endpoint.clone(),
            Default::default(),
            Vec::new(),
            None,
            Default::default(),
        );
        let _ = self.attached.set(Attached {
            endpoint,
            connections: Connections::new(Default::default()),
            told,
        });
    }

    /// This federation is `self`, for what it runs on its own, and its
    /// cache dials a pair for a play through it.
    fn knows_itself(self: &Arc<Self>) {
        let _ = self.me.set(Arc::downgrade(self));
        self.cache.plays_through(Arc::downgrade(self));
    }

    /// What the pairs share with this server, cached: the backend of
    /// every `fed:` id ([`crate::catalog::LiveCatalog::set_peers`]).
    pub fn peer_catalog(&self) -> Arc<PeerCache> {
        self.cache.clone()
    }

    /// The handler for `spoolframe/federation/1`.
    pub fn protocol(self: &Arc<Self>) -> FederationProtocol<Self, Self, Self> {
        let name = self.name.clone();
        FederationProtocol::new(
            self.clone(),
            self.clone(),
            self.clone(),
            self.server_id.clone(),
            Arc::new(move || name.get()),
            self.live.clone(),
        )
        .with_max_streams(self.max_streams.clone())
    }

    fn store(&self) -> &crate::store::Store {
        self.auth.store()
    }

    /// The auth its sessions are kept in: for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// What telling a server this one unpaired takes; `None` before the
    /// endpoint is up.
    fn telling(&self) -> Option<Telling> {
        Some(Telling {
            endpoint: self.attached.get()?.endpoint.clone(),
            hello: self.hello(),
            store: self.store().clone(),
            pairing: self.pairing.clone(),
        })
    }

    /// What this server says of itself to another.
    fn hello(&self) -> PeerHello {
        PeerHello {
            protocol_version: PROTOCOL_VERSION,
            server_id: self.server_id.to_string(),
            name: self.name.get(),
        }
    }

    /// Pair with the server whose `federation` invite `link` is, as admin
    /// `by` (SB's side, P8-01): dial it, check it is not paired here
    /// already, redeem the code, and keep its row.
    #[tracing::instrument(
        name = "federation pair",
        skip_all,
        fields(peer.server_id = tracing::field::Empty, outcome = tracing::field::Empty)
    )]
    pub async fn redeem_link(&self, link: &str, by: &str) -> Result<PeerRecord, PairError> {
        let paired = self.pair_by_link(link, by).await;
        if let Ok(peer) = &paired {
            tracing::Span::current().record("peer.server_id", peer.server_id.as_str());
        }
        record_outcome(&paired, PairError::kind);
        paired
    }

    /// [`Federation::redeem_link`], in its span.
    async fn pair_by_link(&self, link: &str, by: &str) -> Result<PeerRecord, PairError> {
        let Aim {
            attached,
            code,
            server,
            key,
            addr,
            addrs,
            relays,
        } = self.aim(link).await?;
        let _pairing = self.pairing.pairing(&key.to_string());
        let (dialed, info) = Dialed::connect(&attached.endpoint, addr, self.hello()).await?;
        let paired = async {
            let theirs = self.pairable(&info).await?;
            let mine = crate::invites::server_link(
                crate::identity::endpoint_key(&attached.endpoint.id()),
                self.name.get(),
                Some(attached.told.clone()),
            )
            .await;
            let paired = dialed
                .redeem(RedeemPairing {
                    code,
                    addrs: mine.addrs.iter().map(ToString::to_string).collect(),
                    relays: mine.relays,
                })
                .await
                .map_err(|e| match e {
                    DialError::Refused(PairingRefused::AlreadyPaired) => PairError::AlreadyPaired,
                    e => e.into(),
                })?;
            // The other server has paired from here on: if this side keeps
            // nothing, it is told so, best effort, rather than left with a
            // pair this one does not know.
            let kept = if paired.server_id != theirs.as_str() {
                Err(PairError::Unexpected(paired.server_id))
            } else {
                self.store()
                    .add_peer(
                        NewPeer {
                            server_id: &theirs,
                            endpoint_id: &key,
                            display_name: &server_name(info.name.clone()),
                            addrs: &addrs,
                            relays: &relays,
                        },
                        by,
                    )
                    .await
                    .map_err(|e| match e {
                        PeerError::Store(e) => PairError::Store(e),
                        _ => PairError::AlreadyPaired,
                    })
            };
            if let Err(e) = &kept {
                tracing::warn!(
                    peer = %server.fmt_short(),
                    error = %e,
                    "paired, but the pair cannot be kept here: telling the other server"
                );
                if let Err(e) = dialed.unpaired().await {
                    tracing::warn!(
                        peer = %server.fmt_short(),
                        error = %e,
                        "the other server could not be told: its admin unpairs it"
                    );
                }
            }
            kept
        }
        .await;
        dialed.close();
        let peer = paired?;
        tracing::info!(
            peer = %server.fmt_short(),
            server_id = %peer.server_id,
            name = %peer.display_name,
            by,
            "paired with another server"
        );
        // The replica connects to it at once (P8-02).
        self.wake.notify_one();
        Ok(peer)
    }
}

/// Where a `federation` invite link points (SB's side), checked as far
/// as it can be before dialing.
struct Aim<'a> {
    attached: &'a Attached,
    code: String,
    server: EndpointId,
    /// `server`, as a pair keeps it.
    key: EndpointKey,
    addr: EndpointAddr,
    /// The addresses and relays kept of the link's.
    addrs: Vec<String>,
    relays: Vec<String>,
}

/// What looking a `federation` invite up before redeeming it found
/// (P8-01): the server that made it, as it says, and its key's
/// fingerprint, for the admin to compare with what its own admin reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairLookup {
    pub name: String,
    pub server_id: ServerId,
    pub fingerprint: String,
    /// The admin who made it, when they have a display name.
    pub inviter: Option<String>,
    /// Unix seconds; `0` when the other server did not say, for an invite
    /// used up or revoked that may be the one that made a half-made pair
    /// (see [`Federation::look_up_link`]).
    pub expires_at: i64,
}

impl Federation {
    /// The invite `link` names, if it is one this server can redeem: one
    /// with a code, not an account's, not this server's own, and not of a
    /// server paired here already.
    async fn aim(&self, link: &str) -> Result<Aim<'_>, PairError> {
        let invite = parse_link(link).ok_or(PairError::NotALink)?;
        let code = invite.code.clone().ok_or(PairError::NoCode)?;
        if invite.kind == InviteLinkKind::PortableAccount {
            return Err(PairError::WrongKind);
        }
        let attached = self.attached.get().ok_or(PairError::Starting)?;
        let server =
            crate::identity::endpoint_id(&invite.server).map_err(|_| PairError::NotALink)?;
        if server == attached.endpoint.id() {
            return Err(PairError::Itself);
        }
        if self
            .store()
            .live_peer_by_endpoint(&invite.server)
            .await?
            .is_some()
        {
            return Err(PairError::AlreadyPaired);
        }
        let dial_at = kept_addrs(invite.addrs.iter().copied());
        let relays = kept_relays(self.relay_hosts, invite.relays.iter().cloned());
        Ok(Aim {
            attached,
            code,
            server,
            key: invite.server,
            addr: endpoint_addr(self.relay_hosts, server, dial_at.iter().copied(), &relays),
            addrs: dial_at.iter().map(ToString::to_string).collect(),
            relays,
        })
    }

    /// The server id of the server dialed, which said `info`, if this
    /// server may pair with it: a stranger to it, and not paired here.
    async fn pairable(&self, info: &PeerInfo) -> Result<ServerId, PairError> {
        let theirs = ServerId::parse(&info.server_id)
            .map_err(|_| PairError::Unexpected(info.server_id.clone()))?;
        if theirs == self.server_id {
            return Err(PairError::Itself);
        }
        match info.standing {
            // Paired there and, below, not here: half a pair, left by a
            // `Paired` reply lost. Redeeming the invite that made it again
            // makes the other half; another invite is refused as
            // `AlreadyPaired`, and its admin unpairs first.
            Standing::Stranger | Standing::Paired => {}
            Standing::KeyHeld => return Err(PairError::KeyHeld),
            _ => return Err(PairError::AlreadyPaired),
        }
        if self
            .store()
            .live_peer_by_server_id(&theirs)
            .await?
            .is_some()
        {
            return Err(PairError::AlreadyPaired);
        }
        Ok(theirs)
    }

    /// Look the `federation` invite `link` up without redeeming it (SB's
    /// side, P8-01): dial the server that made it as pairing would, hear
    /// its name, and ask its client protocol whether the code still works,
    /// as an app looks an invite up, on the strangers' budget. A code that
    /// does not work is refused as redeeming it would be. With a pair the
    /// other server keeps and this one does not (its `Paired` reply was
    /// lost), the invite that made it is used up, expired or revoked since
    /// as likely as not, and redeeming it again repairs the pair: such an
    /// invite is found, and redeeming says whether it is that one.
    pub async fn look_up_link(&self, link: &str) -> Result<PairLookup, PairError> {
        let Aim {
            attached,
            code,
            key,
            addr,
            ..
        } = self.aim(link).await?;
        let (dialed, info) =
            Dialed::connect(&attached.endpoint, addr.clone(), self.hello()).await?;
        dialed.close();
        let theirs = self.pairable(&info).await?;
        // `pairable` let a pair the other server keeps through: this one
        // keeps none of it.
        let half_paired = info.standing == Standing::Paired;
        let hello = self.client_hello();
        let (client, _) = PlayClient::connect(&attached.endpoint, addr, hello).await?;
        let answered = client
            .call(None, Request::LookupInvite(LookupInvite { code }), None)
            .await;
        client.close();
        let refused = |reason| PairError::Dial(DialError::Refused(reason));
        let found = |inviter, expires_at| PairLookup {
            name: server_name(info.name.clone()),
            server_id: theirs.clone(),
            // The key this server dials, not what the other says of
            // itself: the admins compare it.
            fingerprint: key.fingerprint(),
            inviter,
            expires_at,
        };
        match answered?.response {
            Response::Ok(Reply::InviteLookup { outcome }) => match outcome {
                InviteLookupOutcome::Valid {
                    kind: LinkedKind::Federation,
                    inviter,
                    expires_at,
                    ..
                } => Ok(found(inviter, expires_at)),
                InviteLookupOutcome::Valid { .. } => Err(PairError::WrongKind),
                InviteLookupOutcome::Expired { at } if half_paired => Ok(found(None, at)),
                InviteLookupOutcome::Used | InviteLookupOutcome::Revoked if half_paired => {
                    Ok(found(None, 0))
                }
                InviteLookupOutcome::Expired { .. } => Err(refused(PairingRefused::InviteExpired)),
                InviteLookupOutcome::Used => Err(refused(PairingRefused::InviteExhausted)),
                _ => Err(refused(PairingRefused::InviteInvalid)),
            },
            Response::Err(ProtocolError::RateLimited { retry_after_ms }) => {
                Err(refused(PairingRefused::RateLimited {
                    retry_after_secs: retry_after_ms.div_ceil(1000),
                }))
            }
            other => Err(PairError::Dial(DialError::Unreachable(format!(
                "the other server did not look the invite up: {other:?}"
            )))),
        }
    }

    /// This server's hello as a client of another server's client
    /// protocol: the other sees it as a device, called by this server's
    /// name.
    fn client_hello(&self) -> Hello {
        Hello {
            protocol_version: spoolframe_protocol::PROTOCOL_VERSION,
            client_name: "spoolframe-server".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            platform: Platform::Unknown,
            device_name: Some(self.name.get()),
            capabilities: None,
            experimental: vec![spoolframe_protocol::experimental::FEDERATION.into()],
            // A device's `ChangeAudio` on a play through this server is
            // passed to the other as this connection's: unnamed, the other
            // would refuse it as a request it does not know.
            features: spoolframe_protocol::Feature::ChangeAudio.into(),
            language: None,
        }
    }

    /// Every pair, live or not, as the store keeps them.
    pub async fn peers(&self) -> Result<Vec<PeerRecord>, StoreError> {
        self.store().federation_peers().await
    }

    /// Pair `id`, live or not.
    pub async fn peer(&self, id: &PeerId) -> Result<Option<PeerRecord>, StoreError> {
        self.store().federation_peer(id).await
    }

    /// The new keys kept for pair `id`, held and rejected.
    pub async fn held_keys(&self, id: &PeerId) -> Result<Vec<HeldKey>, StoreError> {
        self.store().held_peer_keys(id).await
    }

    /// The new key live pair `id`'s admin said to expect, in its time.
    pub async fn expected_key(&self, id: &PeerId) -> Result<Option<ExpectedKey>, StoreError> {
        self.store().expected_peer_key(id).await
    }

    /// The live pair whose server id is `server_id`.
    pub async fn live_peer_by_server_id(
        &self,
        server_id: &ServerId,
    ) -> Result<Option<PeerRecord>, StoreError> {
        self.store().live_peer_by_server_id(server_id).await
    }

    /// The live pair whose server id is `text`, if it is one: `None` for
    /// text that is not a server id, as no pair has it.
    pub async fn live_peer_named(&self, text: &str) -> Result<Option<PeerRecord>, StoreError> {
        match text.parse::<ServerId>() {
            Ok(id) => self.live_peer_by_server_id(&id).await,
            Err(_) => Ok(None),
        }
    }

    /// Whether `endpoint_id` is a live pair's key.
    pub async fn is_paired(&self, endpoint_id: &EndpointKey) -> Result<bool, StoreError> {
        Ok(self
            .store()
            .live_peer_by_endpoint(endpoint_id)
            .await?
            .is_some())
    }

    /// Whether `endpoint_id` has a federation connection open now.
    pub fn connected(&self, endpoint_id: &EndpointKey) -> bool {
        crate::identity::endpoint_id(endpoint_id).is_ok_and(|endpoint| self.live.has(&endpoint))
    }

    /// Pair `peer` as it is now: the same row, while it is live.
    async fn pair_now(&self, peer: &PeerRecord) -> Result<Option<PeerRecord>, StoreError> {
        Ok(self
            .store()
            .live_peer_by_server_id(&peer.server_id)
            .await?
            .filter(|now| now.id == peer.id))
    }

    /// The live pair whose server id is `server_id`, if it is pinned to
    /// `key` now (C8-01): what a connection to or from that key is
    /// answered as, and kept on.
    async fn pair_at(
        &self,
        server_id: &ServerId,
        key: &EndpointKey,
    ) -> Result<Option<PeerRecord>, StoreError> {
        Ok(self
            .store()
            .live_peer_by_server_id(server_id)
            .await?
            .filter(|now| now.endpoint_id == *key))
    }

    /// Whether pair `peer` is still live and pinned to the key it was read
    /// with: what a connection dialled at that key is kept on (C8-01).
    async fn still_pinned(&self, peer: &PeerRecord) -> Result<bool, StoreError> {
        Ok(self
            .pair_at(&peer.server_id, &peer.endpoint_id)
            .await?
            .is_some_and(|now| now.id == peer.id))
    }

    /// Pair `peer`'s key answered this server's dial as `answered_as`,
    /// another server id (C8-06): the caller closed the connection; this
    /// says so and keeps it for the Federation page, as an incoming
    /// hello's.
    async fn identity_refused(&self, peer: &PeerRecord, answered_as: &str) {
        tracing::warn!(
            peer = %peer.endpoint_id,
            name = %peer.display_name,
            server_id = ?logged(answered_as),
            "a paired server's key answered under another server id: refused"
        );
        self.note_identity_refused(&peer.endpoint_id).await;
    }

    /// Keep that the pair pinned to `endpoint_id` said it is another
    /// server (C8-06), for the Federation page, which says so with Unpair.
    async fn note_identity_refused(&self, endpoint_id: &EndpointKey) {
        if let Err(e) = self.store().peer_identity_refused(endpoint_id).await {
            tracing::warn!(error = %e, "cannot keep that a paired server's id changed");
        }
    }

    /// The keys revoked from now: an old key once its pair's new one is
    /// confirmed, and an unpaired server's. What a relay was told of them
    /// no longer holds.
    pub fn revocations(&self) -> tokio::sync::broadcast::Receiver<EndpointId> {
        self.revoked.subscribe()
    }

    /// `endpoint_id` is no pair's now: the relays are told.
    fn revoke(&self, endpoint_id: &EndpointKey) {
        if let Ok(endpoint) = crate::identity::endpoint_id(endpoint_id) {
            // No relay connected is fine.
            let _ = self.revoked.send(endpoint);
        }
    }

    /// Close every federation connection `endpoint_id` has, as unpaired,
    /// for `reason`.
    fn close_key(&self, endpoint_id: &EndpointKey, reason: &'static str) {
        if let Ok(endpoint) = crate::identity::endpoint_id(endpoint_id) {
            self.live.close(&endpoint, close::UNPAIRED, reason);
        }
    }

    /// Pair `peer`'s row is revoked, by this side's admin or the other's:
    /// what it held goes. The relays forget its friend tier at once, its
    /// users' sessions here and this server's plays through it end, the
    /// downloads made for its users are cancelled, and the cache of what it
    /// shared is dropped but for what a user here holds (P8-02). The
    /// sessions and plays end before the slower cleanup, so nothing of the
    /// pair's is used meanwhile.
    async fn pair_ended(&self, peer: &PeerRecord) {
        self.revoke(&peer.endpoint_id);
        self.end_remote_sessions(&peer.id, None);
        self.close_plays(&peer.id);
        #[cfg(test)]
        self.holds.unpairing.here().await;
        self.cancel_served_downloads(peer, None).await;
        self.forget_origin(&peer.server_id).await;
        #[cfg(test)]
        self.holds.unpairing.here().await;
    }

    /// Unpair `id` (P8-01): revoke this side's row and its grants
    /// (P8-03), clean up after it ([`Federation::pair_ended`]), close the
    /// other's connections, and tell it, best effort, so it revokes its
    /// own. The row as it was; `None` for no live pair.
    #[tracing::instrument(name = "federation unpair", skip_all, fields(peer.id = %id))]
    pub async fn unpair(&self, id: &PeerId, by: &str) -> Result<Option<PeerRecord>, StoreError> {
        let Some(peer) = self.store().revoke_peer(id).await? else {
            return Ok(None);
        };
        tracing::info!(
            peer = %peer.endpoint_id,
            server_id = %peer.server_id,
            name = %peer.display_name,
            by,
            "unpaired from another server"
        );
        self.pair_ended(&peer).await;
        self.close_key(&peer.endpoint_id, "unpaired");
        if let (Some(telling), Some(addr)) = (self.telling(), peer_addr(self.relay_hosts, &peer)) {
            tokio::spawn(telling.unpaired(addr));
        }
        Ok(Some(peer))
    }

    /// Confirm `endpoint_id`, a key held for pair `id`: the pin moves to
    /// it, and the old key's connections are closed, with those of the
    /// pair's other held keys. What the old key held goes (F8-03): the
    /// tokens minted for it, with the pin; the proxied sessions it opened,
    /// those being redeemed among them; this server's connections to it,
    /// the replica's and its users' plays' (C8-01), the replica dialling
    /// the new key at once; and its friend tier on the relays. A device's
    /// own tokens and sessions are not the key's, and stay.
    #[tracing::instrument(name = "federation key confirm", skip_all, fields(peer.id = %id))]
    pub async fn confirm_key(
        &self,
        id: &PeerId,
        endpoint_id: &EndpointKey,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let old = self
            .store()
            .federation_peer(id)
            .await?
            .ok_or_else(|| PeerError::NoSuchPeer(id.clone()))?;
        let others = self.store().held_peer_keys(id).await?;
        let peer = self.store().confirm_peer_key(id, endpoint_id).await?;
        tracing::info!(
            server_id = %peer.server_id,
            name = %peer.display_name,
            old = %old.endpoint_id,
            new = %peer.endpoint_id,
            by,
            "a paired server's new key confirmed"
        );
        let gone = std::iter::once(&old.endpoint_id).chain(
            others
                .iter()
                .map(|k| &k.endpoint_id)
                .filter(|k| *k != endpoint_id),
        );
        for key in gone {
            self.close_key(key, "the pair moved to a new key");
        }
        let ended = self
            .auth
            .remote_sessions()
            .end_bound_to(&old.endpoint_id, |u| u.peer == peer.id);
        self.auth.remote_sessions_ended(
            ended,
            format_args!("pair {} moved to a new key", peer.server_id),
        );
        // A dial or sync of the old key on its way finds the pin moved as
        // it is kept or written (`replica.rs`, `proxy.rs`).
        self.links.drop_origin(&peer.server_id);
        self.close_plays(&peer.id);
        self.revoke(&old.endpoint_id);
        self.wake.notify_one();
        Ok(peer)
    }

    /// Reject `endpoint_id`, a key held for pair `id`: its connections
    /// are closed, and it is refused, not held again, for a day.
    #[tracing::instrument(name = "federation key reject", skip_all, fields(peer.id = %id))]
    pub async fn reject_key(
        &self,
        id: &PeerId,
        endpoint_id: &EndpointKey,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let peer = self.store().reject_peer_key(id, endpoint_id).await?;
        tracing::info!(
            server_id = %peer.server_id,
            name = %peer.display_name,
            rejected = %endpoint_id,
            by,
            "a key that said it is a paired server was rejected"
        );
        self.close_key(endpoint_id, "key rejected");
        Ok(peer)
    }

    /// Expect `fingerprint` (as `fingerprint::parse` writes it) as live
    /// pair `id`'s new key, or none, by admin `by` (M8-06): see
    /// [`crate::store::Store::expect_peer_key`].
    pub async fn expect_key(
        &self,
        id: &PeerId,
        fingerprint: Option<&str>,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let peer = self.store().expect_peer_key(id, fingerprint, by).await?;
        match fingerprint {
            Some(fingerprint) => tracing::info!(
                server_id = %peer.server_id,
                name = %peer.display_name,
                expected = fingerprint,
                by,
                "a paired server's new key is expected: held past the others until confirmed"
            ),
            None => tracing::info!(
                server_id = %peer.server_id,
                name = %peer.display_name,
                by,
                "a paired server's new key is no longer expected"
            ),
        }
        Ok(peer)
    }

    /// Call live pair `id` `alias` here, or by what it called itself
    /// (`None`), by admin `by`: what its libraries' server is named to
    /// clients from now.
    pub async fn rename(
        &self,
        id: &PeerId,
        alias: Option<&str>,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let peer = self.store().set_peer_alias(id, alias).await?;
        tracing::info!(
            server_id = %peer.server_id,
            name = %peer.display_name,
            alias = peer.alias.as_deref().unwrap_or(""),
            by,
            "a paired server was renamed here"
        );
        self.links.told();
        Ok(peer)
    }

    /// Show live pair `id`'s own Home row to this server's users, or not,
    /// by admin `by`.
    pub async fn show_home_row(
        &self,
        id: &PeerId,
        shown: bool,
        by: &str,
    ) -> Result<PeerRecord, PeerError> {
        let peer = self.store().set_peer_home_row(id, shown).await?;
        tracing::info!(
            server_id = %peer.server_id,
            name = %peer.display_name,
            shown,
            by,
            "a paired server's Home row was turned on or off"
        );
        Ok(peer)
    }
}

/// What telling a server this one unpaired takes, apart from the
/// federation: it runs on a task of its own.
struct Telling {
    endpoint: Endpoint,
    hello: PeerHello,
    store: crate::store::Store,
    pairing: Arc<pairing_keys::PairingKeys>,
}

impl Telling {
    /// Tell the server at `addr` that this one unpaired: once, and only
    /// logged however it goes. Not if the two paired again since, or a
    /// pairing with it began before the other server greeted the notice's
    /// connection: the notice names no pair, and the other server would
    /// take it for the new one. A pairing that begins after that greeting
    /// is safe: the other server revokes only the pair the connection
    /// greeted.
    async fn unpaired(self, addr: EndpointAddr) {
        let peer = addr.id;
        let hex = peer.to_string();
        let key = crate::identity::endpoint_key(&peer);
        let Some(telling) = self.pairing.telling(&hex) else {
            tracing::info!(
                peer = %peer.fmt_short(),
                "pairing again with the unpaired server: it is not told"
            );
            return;
        };
        match self.store.live_peer_by_endpoint(&key).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                tracing::info!(
                    peer = %peer.fmt_short(),
                    "paired again before the unpaired server was told: it is not told"
                );
                return;
            }
            Err(e) => {
                tracing::warn!(
                    peer = %peer.fmt_short(),
                    error = &e as &dyn std::error::Error,
                    "the unpaired server is not told: whether it was paired again cannot be read"
                );
                return;
            }
        }
        let told = async {
            let (dialed, info) = Dialed::connect(&self.endpoint, addr, self.hello).await?;
            let told = if telling.spoiled() {
                tracing::info!(
                    peer = %peer.fmt_short(),
                    "pairing again with the unpaired server: it is not told"
                );
                Ok(())
            } else if info.standing == Standing::Paired {
                dialed.unpaired().await
            } else {
                // It holds no pair with this server already.
                Ok(())
            };
            dialed.close();
            told
        }
        .await;
        match told {
            Ok(()) => tracing::info!(peer = %peer.fmt_short(), "the unpaired server was told"),
            Err(e) => tracing::warn!(
                peer = %peer.fmt_short(),
                error = %e,
                "the unpaired server could not be told: it keeps its side until its admin unpairs"
            ),
        }
    }
}

/// Where server `id` may be dialled: its `addrs` and `relays` hints, the
/// relays on the hosts `hosts` allow.
fn endpoint_addr(
    hosts: RelayHosts,
    id: EndpointId,
    addrs: impl IntoIterator<Item = SocketAddr>,
    relays: &[String],
) -> EndpointAddr {
    EndpointAddr::from_parts(
        id,
        addrs.into_iter().map(TransportAddr::Ip).chain(
            relays
                .iter()
                // A pair's kept before M8-07 is held to it here too.
                .filter(|r| hosts.allow(r))
                .filter_map(|r| r.parse::<RelayUrl>().ok())
                .map(TransportAddr::Relay),
        ),
    )
}

/// Where pair `peer` may be dialled: its key with its `addrs` and
/// `relays` hints, as [`endpoint_addr`] takes them; `None` for a key that
/// does not read.
fn peer_addr(hosts: RelayHosts, peer: &PeerRecord) -> Option<EndpointAddr> {
    let id = crate::identity::endpoint_id(&peer.endpoint_id).ok()?;
    Some(endpoint_addr(hosts, id, parsed(&peer.addrs), &peer.relays))
}

/// Whether `addr` may be dialled as another server's: not loopback,
/// unspecified, multicast or broadcast, nor port 0. Private, LAN, CGNAT
/// and link-local addresses are kept: two home servers on one LAN or
/// tailnet pair over them.
fn dialable(addr: SocketAddr) -> bool {
    use std::net::IpAddr;
    let refused = match addr.ip().to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || v6.is_multicast(),
    };
    !refused && addr.port() != 0
}

/// Forget `key`'s connection in `open` if it is still `closing` (by
/// pointer): a newer one kept since stays. The caller closes `closing`.
/// True if it was forgotten.
fn forget_kept<K: std::hash::Hash + Eq, V, C>(
    open: &mut std::collections::HashMap<K, V>,
    key: &K,
    closing: &Arc<C>,
    kept: impl FnOnce(&V) -> &Arc<C>,
) -> bool {
    let kept = open.get(key).is_some_and(|v| Arc::ptr_eq(kept(v), closing));
    if kept {
        open.remove(key);
    }
    kept
}

/// The `ip:port` hints among `addrs` that read as one.
fn parsed(addrs: &[String]) -> impl Iterator<Item = SocketAddr> + '_ {
    addrs.iter().filter_map(|a| a.parse().ok())
}

/// The `addrs` that may be dialled, at most [`MAX_HINTS`]: what another
/// server's addresses are kept as.
fn kept_addrs(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|a| dialable(*a))
        .take(MAX_HINTS)
        .collect()
}

/// Which hosts another server's relays may be on: public ones
/// ([`public_relay`]), or any for a test whose own relay is on loopback.
#[derive(Debug, Clone, Copy, Default)]
struct RelayHosts {
    #[cfg(any(test, feature = "test-support"))]
    inner: bool,
}

impl RelayHosts {
    /// Whether relay URL `relay` is on a host allowed.
    fn allow(self, relay: &str) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.inner {
            return true;
        }
        public_relay(relay)
    }
}

/// The `relays` that are HTTPS relay URLs on a host `hosts` allow, at most
/// [`MAX_HINTS`]: what another server's relays are kept as.
fn kept_relays(hosts: RelayHosts, relays: impl IntoIterator<Item = String>) -> Vec<String> {
    relays
        .into_iter()
        .filter(|r| r.starts_with("https://") && is_relay_url(r) && hosts.allow(r))
        .take(MAX_HINTS)
        .collect()
}

/// Whether relay URL `relay`, another server's, names a public host
/// (M8-07): this server dials it, and hands it to its devices to dial, so
/// a pair must not point either at a host inside their networks (the
/// cloud's metadata address, a router, a service on loopback). An address
/// that is not public by [`crate::wan::not_public`] is refused, as are
/// `localhost` and names that only a local network resolves (one label,
/// `.local`, `.localhost`, `.internal`, `.lan`, `.home.arpa`). Two servers
/// on one LAN pair over their addresses, which keep private ones; a relay
/// is for reaching across the internet. A public name that resolves to an
/// inner address is not caught here: its TLS must still prove the name.
fn public_relay(relay: &str) -> bool {
    let Ok(url) = url::Url::parse(relay) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Ipv4(ip)) => crate::wan::not_public(ip.into()).is_none(),
        Some(url::Host::Ipv6(ip)) => crate::wan::not_public(ip.into()).is_none(),
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            let local = [".local", ".localhost", ".internal", ".lan", ".home.arpa"];
            name.contains('.')
                && name != "localhost"
                && !local.iter().any(|suffix| name.ends_with(suffix))
        }
        None => false,
    }
}

/// A redemption's hints, as [`kept_addrs`] and [`kept_relays`] keep
/// them, written for the store.
fn hints(hosts: RelayHosts, redeem: &RedeemPairing) -> (Vec<String>, Vec<String>) {
    let addrs = kept_addrs(parsed(&redeem.addrs))
        .iter()
        .map(ToString::to_string)
        .collect();
    (addrs, kept_relays(hosts, redeem.relays.iter().cloned()))
}

/// A redemption's refusal, for the server that asked.
fn refusal(e: RedeemError) -> PairingRefused {
    match e {
        RedeemError::Expired => PairingRefused::InviteExpired,
        RedeemError::Exhausted => PairingRefused::InviteExhausted,
        RedeemError::WrongKind => PairingRefused::WrongInviteKind,
        RedeemError::RateLimited { retry_after } => rate_limited(retry_after),
        RedeemError::Store(e) => {
            tracing::error!(error = %e, "cannot check a pairing invite");
            PairingRefused::InviteInvalid
        }
        _ => PairingRefused::InviteInvalid,
    }
}

fn rate_limited(retry_after: std::time::Duration) -> PairingRefused {
    PairingRefused::RateLimited {
        retry_after_secs: retry_after.as_secs().max(1),
    }
}

#[async_trait::async_trait]
impl Peers for Federation {
    type Error = StoreError;
    type Pair = PeerId;

    async fn known(&self, endpoint: EndpointId) -> Result<Option<ServerId>, StoreError> {
        let known = self
            .store()
            .live_peer_by_endpoint(&crate::identity::endpoint_key(&endpoint))
            .await?
            .map(|p| p.server_id);
        #[cfg(test)]
        self.holds.knowing.here().await;
        Ok(known)
    }

    /// In a `federation hello` span: the identity check of a server that
    /// dials this one, against the pair pinned to its key or its id.
    #[tracing::instrument(
        name = "federation hello",
        skip_all,
        fields(peer.server_id = %server_id, outcome = tracing::field::Empty)
    )]
    async fn hello(
        &self,
        endpoint: EndpointId,
        known: Option<&ServerId>,
        server_id: &ServerId,
        name: &str,
    ) -> Result<Greeted<PeerId>, HelloFailed<StoreError>> {
        let greeted = match self.standing(endpoint, known, server_id).await {
            Ok(Greeted::Paired(peer)) => {
                self.hello_named(&peer, name).await;
                Ok(Greeted::Paired(peer.id.clone()))
            }
            Ok(Greeted::KeyHeld) => Ok(Greeted::KeyHeld),
            Ok(Greeted::Stranger) => Ok(Greeted::Stranger),
            Err(e) => Err(e),
        };
        tracing::Span::current().record(
            "outcome",
            match &greeted {
                Ok(Greeted::Paired(_)) => "paired",
                Ok(Greeted::KeyHeld) => "key_held",
                Ok(Greeted::Stranger) => "stranger",
                Err(HelloFailed::Refused(refused)) => refused_kind(refused),
                Err(HelloFailed::Lookup(_)) => "store_error",
            },
        );
        greeted
    }

    #[tracing::instrument(
        name = "federation pair redeem",
        skip_all,
        fields(peer.server_id = %server_id, outcome = tracing::field::Empty)
    )]
    async fn redeem(
        &self,
        endpoint: EndpointId,
        server_id: &ServerId,
        hello: &PeerHello,
        redeem: &RedeemPairing,
    ) -> Result<PeerId, PairingRefused> {
        let redeemed = self.redeemed(endpoint, server_id, hello, redeem).await;
        record_outcome(&redeemed, refused_kind);
        redeemed
    }

    #[tracing::instrument(name = "federation unpaired", skip_all)]
    async fn unpaired(
        &self,
        endpoint: EndpointId,
        pair: &PeerId,
    ) -> Result<UnpairedHere, StoreError> {
        let Some(peer) = self
            .store()
            .revoke_peer_if(pair, &crate::identity::endpoint_key(&endpoint))
            .await?
        else {
            return Ok(UnpairedHere::NoLivePair);
        };
        tracing::info!(
            peer = %endpoint.fmt_short(),
            server_id = %peer.server_id,
            name = %peer.display_name,
            "a paired server unpaired: its pair is revoked here too"
        );
        self.pair_ended(&peer).await;
        Ok(UnpairedHere::Revoked)
    }
}

impl Federation {
    /// Live pair `endpoint` said hello as `name`: what it is called here,
    /// if it renamed itself. Best effort: the hello stands either way.
    async fn hello_named(&self, peer: &PeerRecord, name: &str) {
        if let Err(e) = self.renamed_itself(peer, name.to_owned()).await {
            tracing::warn!(error = %e, "cannot keep a paired server's new name");
        }
    }

    /// [`Peers::hello`], in its span. A stranger only when the store said
    /// there is no pair: a pair told so drops what it cached of this
    /// server, so a store error is no standing at all.
    async fn standing(
        &self,
        endpoint: EndpointId,
        known: Option<&ServerId>,
        server_id: &ServerId,
    ) -> Result<Greeted<PeerRecord>, HelloFailed<StoreError>> {
        let store = self.store();
        let key = crate::identity::endpoint_key(&endpoint);
        if let Some(pinned) = known {
            if pinned != server_id {
                self.note_identity_refused(&key).await;
                return Err(PairingRefused::ServerIdChanged.into());
            }
            // The row greeted, read now: the pair this connection's
            // unpairing revokes, and no pair made again after it.
            return match store
                .live_peer_by_endpoint(&key)
                .await
                .map_err(HelloFailed::Lookup)?
            {
                Some(peer) if peer.server_id == *server_id => Ok(Greeted::Paired(peer)),
                // Paired again since it connected, under another id.
                Some(_) => Err(PairingRefused::ServerIdChanged.into()),
                // Unpaired since it connected.
                None => Ok(Greeted::Stranger),
            };
        }
        let Some(paired) = store
            .live_peer_by_server_id(server_id)
            .await
            .map_err(HelloFailed::Lookup)?
        else {
            return Ok(Greeted::Stranger);
        };
        // Each key has its own count of guesses: this budget is what keys
        // made by the thousand share.
        self.auth.stranger_attempt().map_err(rate_limited)?;
        let held = store
            .hold_peer_key(&paired.id, &key)
            .await
            .map_err(HelloFailed::Lookup)?;
        match held {
            KeyHold::New => {
                tracing::warn!(
                    peer = %endpoint.fmt_short(),
                    server_id = %server_id,
                    name = %paired.display_name,
                    "a paired server presents a new key: held until an admin confirms it"
                );
                Ok(Greeted::KeyHeld)
            }
            KeyHold::Held => Ok(Greeted::KeyHeld),
            KeyHold::Rejected => Err(PairingRefused::KeyRefused.into()),
            KeyHold::Full => {
                tracing::warn!(
                    peer = %endpoint.fmt_short(),
                    server_id = %server_id,
                    name = %paired.display_name,
                    "a new key for a paired server is dropped: as many as are held \
                     wait for an admin already"
                );
                Err(PairingRefused::KeyRefused.into())
            }
            // Unpaired since it was looked up.
            KeyHold::NoPeer => Ok(Greeted::Stranger),
        }
    }

    /// What redeeming `redeem` from `key` is when `key` is a live pair's:
    /// the pair, for the invite that made it, else `AlreadyPaired`.
    /// `None` for a key with no live pair.
    async fn paired_by(
        &self,
        key: &EndpointKey,
        server_id: &ServerId,
        redeem: &RedeemPairing,
    ) -> Result<Option<PeerId>, PairingRefused> {
        let store = self.store();
        let failed = |e| refusal(RedeemError::Store(e));
        if let Some(code) = crate::invites::InviteCode::parse(&redeem.code)
            && let Some(peer) = store
                .live_peer_by_invite(&code.hash(), key, server_id)
                .await
                .map_err(failed)?
        {
            tracing::info!(
                server_id = %peer.server_id,
                name = %peer.display_name,
                "a server redeemed the pairing invite that paired it again: its pair stands"
            );
            return Ok(Some(peer.id.clone()));
        }
        match store.live_peer_by_endpoint(key).await.map_err(failed)? {
            Some(_) => Err(PairingRefused::AlreadyPaired),
            None => Ok(None),
        }
    }

    /// [`Peers::redeem`], in its span.
    async fn redeemed(
        &self,
        endpoint: EndpointId,
        server_id: &ServerId,
        hello: &PeerHello,
        redeem: &RedeemPairing,
    ) -> Result<PeerId, PairingRefused> {
        let hex = endpoint.to_string();
        let key = crate::identity::endpoint_key(&endpoint);
        // A live pair's key: the same invite again, from the server it
        // paired, its `Paired` reply lost, is answered again, and no use
        // taken though the invite is used up since. Any other is
        // `AlreadyPaired`, as it always was: no guess is counted and the
        // strangers' budget is not spent, so a pair can neither drain it
        // nor tell a good code from a bad one.
        if let Some(pair) = self.paired_by(&key, server_id, redeem).await? {
            return Ok(pair);
        }
        // On the strangers' budget first, as an account invite is (PX-10).
        self.auth.stranger_attempt().map_err(rate_limited)?;
        let _pairing = self.pairing.pairing(&hex);
        let hash =
            crate::invites::usable_code(&self.auth, &hex, &redeem.code, InviteKind::Federation)
                .await
                .map_err(refusal)?;
        let (addrs, relays) = hints(self.relay_hosts, redeem);
        let paired = self
            .store()
            .pair_by_invite(
                &hash,
                NewPeer {
                    server_id,
                    endpoint_id: &key,
                    display_name: &hello.name,
                    addrs: &addrs,
                    relays: &relays,
                },
            )
            .await
            .map_err(|e| refusal(RedeemError::Store(e)))?;
        match paired {
            PairRedeemed::Paired(peer) => {
                tracing::info!(
                    peer = %endpoint.fmt_short(),
                    server_id = %peer.server_id,
                    name = %peer.display_name,
                    invite = ?peer.invite_id,
                    "a server redeemed a pairing invite"
                );
                Ok(peer.id.clone())
            }
            PairRedeemed::AlreadyPaired => Err(PairingRefused::AlreadyPaired),
            // Revoked, expired or used up since it was looked at.
            PairRedeemed::Refused(InviteState::Expired) => Err(PairingRefused::InviteExpired),
            PairRedeemed::Refused(InviteState::Exhausted) => Err(PairingRefused::InviteExhausted),
            PairRedeemed::Refused(_) => Err(PairingRefused::InviteInvalid),
        }
    }
}

/// A connection's place among the held ones, given back when it closes.
#[derive(Debug)]
pub struct Held {
    connections: Connections,
    id: usize,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.connections.remove(self.id);
    }
}

impl Strangers for Federation {
    type Held = Held;

    fn admit(
        &self,
        connection: &iroh::endpoint::Connection,
        peer: Option<&ServerId>,
    ) -> Option<Held> {
        let attached = self.attached.get()?;
        attached
            .connections
            .admit_federation(connection, peer.cloned())?;
        Some(Held {
            connections: attached.connections.clone(),
            id: connection.stable_id(),
        })
    }

    fn strayed(&self, endpoint: EndpointId) {
        // Counted only within the strangers' budget: the limiter holds at
        // most so many keys and makes room by forgetting the oldest, so
        // keys made by the thousand must not fill it faster than sign-in
        // attempts can. Past the budget a stray is not counted, and its
        // endpoint reaches no redemption, which spends the same budget.
        if self.auth.stranger_attempt().is_err() {
            return;
        }
        let source = endpoint.to_string();
        // Never taken back: a wrong code stays counted the same way.
        let _ = self.auth.guess(format!("invite@{source}"), Some(source));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_hints_that_read_are_kept_and_no_more_than_the_limit() {
        let redeem = RedeemPairing {
            code: String::new(),
            addrs: ["nowhere", "203.0.113.7:7420"]
                .into_iter()
                .map(str::to_owned)
                .chain((0..MAX_HINTS + 3).map(|i| format!("10.0.0.{}:7420", i % 250)))
                .collect(),
            relays: vec![
                "ftp://relay.example.org".into(),
                "https://relay.example.org".into(),
            ],
        };
        let (addrs, relays) = hints(RelayHosts::default(), &redeem);
        assert_eq!(addrs.len(), MAX_HINTS);
        assert_eq!(addrs[0], "203.0.113.7:7420");
        assert_eq!(relays, ["https://relay.example.org"]);
    }

    /// Where no other server is, nothing is dialled: loopback,
    /// unspecified, multicast, broadcast, and relays not over HTTPS. A
    /// LAN's and a tailnet's addresses are kept.
    #[test]
    fn hints_that_lead_nowhere_else_are_dropped_and_a_lan_s_kept() {
        let refused = [
            "127.0.0.1:7420",
            "[::1]:7420",
            "0.0.0.0:7420",
            "[::]:7420",
            "224.0.0.251:7420",
            "[ff02::1]:7420",
            "255.255.255.255:7420",
            "[::ffff:127.0.0.1]:7420",
            "203.0.113.7:0",
        ];
        let kept = [
            "10.1.2.3:7420",
            "172.16.0.9:7420",
            "192.168.1.20:7420",
            "100.64.0.7:7420",
            "[fd00::7]:7420",
            "[fe80::1]:7420",
            "203.0.113.7:7420",
        ];
        let addrs = kept_addrs(refused.iter().chain(&kept).map(|a| a.parse().unwrap()));
        let relays = kept_relays(
            RelayHosts::default(),
            [
                "http://relay.example.org",
                "https://relay.example.org",
                "https:///x",
            ]
            .map(str::to_owned),
        );
        assert_eq!(
            addrs,
            kept.map(|a| a.parse::<SocketAddr>().unwrap()).to_vec()
        );
        assert_eq!(relays, ["https://relay.example.org"]);
    }

    /// M8-07: another server's relay on a host that is not public is not
    /// kept, nor dialled, a pair's kept from before among them.
    #[test]
    fn a_relay_on_a_host_that_is_not_public_is_dropped() {
        let inner = [
            "https://169.254.169.254/",
            "https://127.0.0.1",
            "https://10.0.0.1:443",
            "https://[::1]",
            "https://[fe80::1]",
            "https://localhost",
            "https://relay.internal",
            "https://printer.local.",
            "https://router",
        ];
        let public = ["https://relay.example.org", "https://1.1.1.1"];
        let all = || inner.iter().chain(&public).map(|r| (*r).to_owned());
        assert_eq!(kept_relays(RelayHosts::default(), all()), public);
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let stored: Vec<String> = all().collect();
        let dialled = |hosts| endpoint_addr(hosts, id, [], &stored).relay_urls().count();
        assert_eq!(dialled(RelayHosts::default()), public.len());
        // A test's server that allows inner relays dials every one, and
        // only that one does.
        let inner = RelayHosts { inner: true };
        assert_eq!(dialled(inner), stored.len());
        assert_eq!(kept_relays(inner, all()).len(), stored.len());
    }

    #[test]
    fn a_wrong_code_and_a_store_error_are_told_alike() {
        assert_eq!(refusal(RedeemError::Invalid), PairingRefused::InviteInvalid);
        assert_eq!(
            refusal(RedeemError::WrongKind),
            PairingRefused::WrongInviteKind
        );
        assert_eq!(
            refusal(RedeemError::RateLimited {
                retry_after: std::time::Duration::from_millis(10)
            }),
            PairingRefused::RateLimited {
                retry_after_secs: 1
            }
        );
    }
}
