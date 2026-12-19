//! `spoolframe/client/1` on one connection (ARCHITECTURE §20, §33).
//!
//! Each bidirectional stream the client opens is one RPC. The first
//! request must be `Hello`; after it the server opens the events stream.
//! Only the pre-auth requests are served without a session.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointId};
use spoolframe_catalog::CatalogError;
use spoolframe_protocol::close;
use spoolframe_protocol::codec::{self, write_frame};
use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
use spoolframe_protocol::rpc::{
    PlaybackRevision, RpcReply, RpcRequest, RpcResponse, ServerInstance,
};
use spoolframe_protocol::streams::{bi, reset, uni};
use spoolframe_protocol::trace::TraceParent;
use spoolframe_protocol::{ArtworkRequest, MAX_READ, MediaRead, PlaybackHandle};
use spoolframe_protocol::{
    AuthMethod, Error, Event, Hello, PinProof, Reply, Request, Response, ServerInfo, SessionId,
};
use spoolframe_types::{ArtworkId, MediaKind, SubtitleFormat};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::admission::{Peer, SIGN_OUT_DRAIN};
use crate::announce::ServerName;
use crate::announce::Told;
use crate::artwork::{Artwork, ArtworkError};
use crate::auth::{LoginError, UnlockError};
use crate::connected::ConnectedDevice;
use crate::connection_id::ConnectionId;
use crate::connection_registry::Registry;
use crate::connections::{Connections, RemotePlace};
use crate::events::{Addresses, EventStreams};
use crate::passkeys::{CeremonyError, SignInError};
use crate::playback::{OriginEnd, OriginError, PlaybackError, Playbacks, Refusal};
use crate::principal::Who;
use crate::refusals::{self, Channel, Kind};
use crate::remote_sessions::{Reach, RemoteAsk};
use crate::services::{PlaybackUrls, Services};
use crate::store::passkeys::PasskeyError;
use crate::watch::WatchError;
use crate::wire_errors::{catalog_error, download_error, internal};

mod answers;
mod classify;
mod errors;
mod locks;
mod operations;
mod serve;
use serve::*;
mod preauth;
mod resources;
mod wire;
use locks::*;
use wire::*;
mod path;
pub use classify::remote_ask;
use classify::{addon_item, playback_of, subtitle_heard};
use path::*;
mod replies;
use errors::*;
use replies::*;
use spoolframe_protocol::{Feature, Features};
use spoolframe_services::body::Body;
use spoolframe_services::catalog_service::Searched;
use spoolframe_services::context;
use spoolframe_services::session::{self, SessionError};
use spoolframe_services::vod::{Control, Controlled, Replan, VodError};

/// The regular features this server has: what it names, of those a
/// client's `Hello` named. A feature not here is off for every
/// connection, though this build knows its name.
pub(crate) fn features() -> Features {
    Feature::October2026
        | Feature::DownloadAddons
        | Feature::Diagnostics
        | Feature::PhoneSignIn
        | Feature::RecentlyPlayedRow
        | Feature::RatingSources
        | Feature::MetaLibraries
        | Feature::ChangeAudio
        | Feature::CatalogChanges
        | Feature::NextUpRemove
        | Feature::SavePosition
}

/// Whether a client that named `features` in its `Hello` stops when its
/// connection is closed `REPLACED` (`close::REPLACED`), rather than take
/// it for a lost one and dial again. No feature or field says so, and the
/// protocol must not grow one in a fix: `spoolframe:save-position` stands
/// for it. The SDK learnt both in the same release (0.22), the close
/// before the feature, so every SDK that names the feature stops on it,
/// and a 0.21 SDK, which dials again, names neither. An app that leaves
/// the feature out is only never replaced, as with a 0.21 server.
pub(crate) fn stops_when_replaced(features: Features) -> bool {
    features.contains(Feature::SavePosition)
}

/// How long shutdown waits to deliver `ShuttingDown` to one client.
const SHUTDOWN_NOTICE: Duration = Duration::from_millis(500);

/// What a paired server's session's request has to run to its end beyond
/// the server's wait for its kind (`policy::server_wait`): its work goes
/// on though the connection it came on closes, but not for ever.
const REMOTE_ANSWER_GRACE: Duration = Duration::from_secs(30);

/// The client protocol handler shared by every connection.
#[derive(Debug, Clone)]
pub struct ClientProtocol {
    connections: Connections,
    services: Services,
    info: Arc<ServerInfo>,
    /// What `info` calls the server, as it is now (P3-10).
    name: ServerName,
    /// The events stream of each connection that said Hello, and what
    /// pushes the server's addresses on them (PX-12).
    addresses: Addresses,
    instance: String,
    /// client/1's outcomes, held against the pools every protocol shares.
    operations: Arc<operations::ClientOperations>,
    /// What the session service keeps beside the services: this server
    /// as a device meets it, and the ceremonies begun on it (ties,
    /// portable sign-ins, pairing requests).
    desk: Arc<session::Desk>,
    /// The HTTP playback port (PX-49), when it is on: what turns the
    /// `http-playback` experimental feature on.
    http_playback: Option<Arc<dyn PlaybackUrls>>,
    /// Everything kept of each open connection, one entry each, gone as
    /// its accept loop ends: what every feature's listeners keep.
    registry: Registry,
    /// Who each connection acts as, by session: what every feature's
    /// listeners ask. The registry's.
    users: crate::connection_users::ConnectionUsers,
    /// The connections told of playlist changes (PX-40).
    playlist_listeners: crate::events::PlaylistListeners,
    /// The items each connection asked the tracks of or plays, told of
    /// their subtitle timings (PX-03).
    subtitle_listeners: crate::events::SubtitleListeners,
    /// The items each connection with `spoolframe:catalog-changes` asked
    /// for, which it is told of as they change in Plex (RFC-007).
    item_listeners: crate::content_teller::ItemListeners,
    /// The connections told of their users' downloads (PX-38) and likes
    /// (PX-51).
    download_listeners: crate::events::DownloadListeners,
    /// The connections that named the experimental `federation` feature
    /// (P8-02): told `LibrariesChanged`.
    federation_listeners: crate::events::FederationListeners,
    /// The regular features each connection has on, agreed at its
    /// `Hello`: what it is told (profile and watch events) and asks.
    features: crate::events::ConnectionFeatures,
    /// Play history (PX-52): every playback's play, and those of a paired
    /// server's items reported by `UpdateWatchProgress` (P8-03).
    plays: Arc<crate::watch::Plays>,
    /// The playbacks a paired server's user's session started (P8-04), by
    /// handle, with the connection that started them: told
    /// `PlaybackEnded` when one ends but by its own stop.
    remote_plays: RemotePlays,
}

/// [`ClientProtocol::remote_plays`].
type RemotePlays = Arc<parking_lot::Mutex<HashMap<String, ConnectionId>>>;

/// One signed-in request's context: what every answer reads.
struct Cx<'a> {
    connection: &'a Connection,
    /// The connection's state: its id, its locks, its link.
    state: &'a ConnectionState,
    hello: &'a Hello,
    caller: context::Caller,
    session: SessionId,
    who: Who,
    expected_revision: Option<u64>,
}

/// What one connection has said so far.
#[derive(Debug)]
struct ConnectionState {
    /// Its id, never another's: what everything kept of it is keyed by,
    /// and what its playbacks name it by, so they are known as a killed
    /// app's once it closes or a newer one opens. Not the connection's
    /// `stable_id`, which a later connection may get again.
    id: ConnectionId,
    /// Its limits, and its streams being answered (PX-10).
    peer: Arc<Peer>,
    hello: OnceLock<Hello>,
    /// The Hello's capabilities, shared: each request's
    /// [`context::Negotiated`] holds them without copying them.
    capabilities: OnceLock<Option<Arc<spoolframe_types::ClientCapabilities>>>,
    /// Profile locks (P2-08).
    locks: parking_lot::Mutex<Locks>,
    /// The paths its packets went by, as the log names them (`lan`,
    /// `direct` or `relay`, and where), the one now last: a relay, then a
    /// direct path, is a hole punched. Empty before one is known
    /// ([`going_by`]).
    paths: parking_lot::Mutex<Vec<LinkPath>>,
    /// Changes of its path since it opened, every one: the link lines
    /// count them per interval, where the log of each is coalesced.
    switches: std::sync::atomic::AtomicU64,
    /// Which path changes are logged (a flapping path once in a while).
    path_log: parking_lot::Mutex<crate::link_stats::PathLog>,
    /// What tells the LAN from the WAN (PX-46).
    uplink: Arc<crate::uplink::Uplink>,
    /// Its UDP bytes sent and received counted into the metrics so far.
    counted: parking_lot::Mutex<(u64, u64)>,
    /// Whether it punched a hole, as its paths say (P3-14).
    punch: parking_lot::Mutex<crate::link_stats::HolePunch>,
    metrics: Arc<crate::metrics::Metrics>,
    /// Its path is on the LAN and has held there ([`LanHold`]), or was on
    /// it from the start: its WAN plays were let go of then, and one that
    /// was admitted off the LAN and starts only now is let go of at once
    /// ([`crate::uplink::Admission::started`]). While a move onto the LAN
    /// is still pending, the hold lets go of it with the rest.
    lan_held: std::sync::atomic::AtomicBool,
}

impl ConnectionState {
    /// The path now; [`LinkPath::Unknown`] while it is not known.
    fn path(&self) -> LinkPath {
        self.paths
            .lock()
            .last()
            .cloned()
            .unwrap_or(LinkPath::Unknown)
    }

    /// Whether its path is on the LAN and has held there
    /// ([`ConnectionState::lan_held`]).
    fn lan_held(&self) -> bool {
        self.lan_held.load(std::sync::atomic::Ordering::Acquire)
    }

    /// What holds a playback started or controlled on this connection,
    /// as the vod service takes it: its number, and its link.
    fn seat(&self) -> context::Seat<'_> {
        context::Seat {
            connection: self.id,
            link: self,
        }
    }

    /// Its packets go by `path` now: an attempt to punch a hole, or its
    /// success, counted (P3-14).
    fn path_is(&self, path: &LinkPath) {
        let punch = self.punch.lock().path(path.kind());
        if let Some(punch) = punch {
            self.metrics.hole_punch(punch);
        }
    }

    /// Count what `connection` carried since the last count into the
    /// metrics, as the path it goes by now; and, with `rtt`, that path's
    /// round-trip time. Its bytes are the whole connection's, every path's,
    /// so none is lost as paths close.
    fn count_link(&self, connection: &iroh::endpoint::Connection, rtt: bool) {
        let stats = connection.stats();
        let (sent, received) = (stats.udp_tx.bytes, stats.udp_rx.bytes);
        // One reading of the path for its bytes and its round trip.
        let link = self.path();
        let kind = link.kind();
        {
            let mut counted = self.counted.lock();
            self.metrics.link_bytes(
                kind,
                sent.saturating_sub(counted.0),
                received.saturating_sub(counted.1),
            );
            *counted = (sent.max(counted.0), received.max(counted.1));
        }
        let paths = connection.paths();
        if rtt && let Some(path) = paths.iter().find(|p| link.is(p.remote_addr())) {
            self.metrics.link_rtt(kind, path.rtt());
        }
    }

    /// Every path it went by, oldest first, for the log.
    fn paths(&self) -> String {
        let paths = self.paths.lock();
        if paths.is_empty() {
            LinkPath::Unknown.to_string()
        } else {
            paths
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" -> ")
        }
    }
}

/// What every classifier of client/1 answers for `request`, on one line:
/// a row of the blessed `request_classes.txt` (spoolframe-server's
/// `tests/it/request_classes.rs`), which holds the classes unchanged while
/// the classifiers are rewritten. In order: the catalog's and a
/// playback's service enters the hidden scope, abandoned when unwaited,
/// retry-safe, the operation's pool, its reservation in bytes, the
/// strangers' budget, kept briefly, names a playback, hears subtitle
/// timings, needs downloads (of a local user), a download add-on's item,
/// a paired server's rows, before sign-in, the feature it needs, and the
/// service that answers it.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn class_row(request: &Request) -> String {
    use classify::{Abandon, Budget, DownloadsGate, Keep, Rows, Scope};
    let yes = |b: bool| if b { 'Y' } else { '-' };
    let class = classify::of(request);
    let feature = request
        .feature()
        .map_or_else(|| "-".to_owned(), |f| format!("{f:?}"));
    format!(
        "{} {} {} {} {:<9} {:>8} {} {} {} {} {} {} {} {} {feature} {:?}",
        yes(class.scope == Scope::Catalog),
        yes(class.scope == Scope::Vod),
        yes(class.abandon == Abandon::WhenUnwaited),
        yes(spoolframe_protocol::policy::op_id_since_0_22(request)),
        class.pool.as_str(),
        class.reserve.bytes(),
        yes(class.budget == Budget::Strangers),
        yes(class.keep == Keep::Briefly),
        yes(playback_of(request).is_some()),
        yes(subtitle_heard(request).is_some()),
        // As a local user's request is gated.
        yes(matches!(
            class.downloads,
            DownloadsGate::Offered | DownloadsGate::OfferedUnlessRemote
        )),
        yes(addon_item(request).is_some()),
        yes(class.rows == Rows::Federated),
        yes(request.is_pre_auth()),
        class.service,
    )
}

/// How the extractors, which read a request's fields and keep a wildcard
/// (`Request` is `#[non_exhaustive]`), disagree with `request`'s class,
/// if they do: two lists that must name the same requests.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn extractors_disagree(request: &Request) -> Option<String> {
    use classify::{Carries, DownloadsGate};
    let class = classify::of(request);
    let checks = [
        (
            "playback_of",
            playback_of(request).is_some(),
            class.carries == Carries::Handle,
        ),
        (
            "subtitle_heard",
            subtitle_heard(request).is_some(),
            class.carries == Carries::SubtitleItem,
        ),
        (
            "addon_item",
            addon_item(request).is_some(),
            class.downloads == DownloadsGate::OwnItemsOffered,
        ),
    ];
    let wrong: Vec<String> = checks
        .iter()
        .filter(|(_, extracted, classed)| extracted != classed)
        .map(|(name, extracted, classed)| format!("{name} {extracted}, class {classed}"))
        .collect();
    (!wrong.is_empty()).then(|| wrong.join("; "))
}

/// The connection's link as services ask it (RFC-016 §3.2): one reading of
/// its path now, as a request plans, admits and answers with.
impl context::Link for ConnectionState {
    fn reading(&self) -> context::LinkReading {
        self.path().reading()
    }

    fn lan_held(&self) -> bool {
        ConnectionState::lan_held(self)
    }
}

/// What the device said of itself in `hello`, as services take it.
fn client_info(hello: &Hello) -> context::ClientInfo {
    context::ClientInfo {
        platform: hello.platform,
        device_name: hello.device_name.clone(),
        client_name: hello.client_name.clone(),
        language: hello.language.clone(),
    }
}

use crate::admission::going_by;

/// The runtime's parts the client/1 handler answers with, each its own:
/// what [`ClientProtocol::new`] is built from.
#[derive(Debug)]
pub struct ClientDeps {
    /// The endpoint it is served on: its id is the server's.
    pub endpoint: Endpoint,
    /// Where the server can be dialled, as a signed-in device is told.
    pub told: Told,
    /// The open connections, every protocol's.
    pub connections: Connections,
    /// What the server is called, as it is now.
    pub name: ServerName,
    /// The services every request is answered by.
    pub services: Services,
    /// The HTTP playback port (PX-49), when it is on.
    pub http_playback: Option<Arc<dyn PlaybackUrls>>,
    /// The pools every protocol's retried mutations share (RFC-016
    /// §3.7): the runtime's, so a second handler counts against the same.
    pub budgets: crate::operations::Budgets,
}

impl ClientProtocol {
    /// The handler, and the tasks that tell its connections what changes.
    /// Called within the runtime: it spawns those tasks.
    pub fn new(deps: ClientDeps) -> Self {
        let ClientDeps {
            endpoint,
            told,
            connections,
            name,
            services,
            http_playback,
            budgets,
        } = deps;
        let info = server_info(&endpoint, &name, &services);
        let desk = Arc::new(session::Desk::new(
            endpoint.id(),
            name.clone(),
            told.clone(),
            services.auth.store().clock(),
        ));
        let registry = Registry::new(crate::connection_users::ConnectionUsers::default());
        let addresses = Addresses {
            streams: EventStreams::new(registry.clone()),
            connections: connections.clone(),
            told,
        };
        tokio::spawn(addresses.clone().tell_changes());
        // PX-46: a WAN playback that ends gives its share back, and the
        // others are told theirs once starts and ends settle.
        let uplink = Arc::downgrade(&services.uplink);
        services.playbacks.on_end(Box::new(move |handle| {
            if let Some(uplink) = uplink.upgrade() {
                uplink.ended(handle);
            }
        }));
        // PX-52: every playback's play is kept, from its start to its end,
        // however it ends; the HTTP playback port's included.
        let plays = Arc::new(crate::watch::Plays::new(services.watch.clone()));
        services.playbacks.observe(plays.clone());
        tokio::spawn(crate::events::tell_shares(
            Arc::downgrade(&services.uplink),
            addresses.streams.clone(),
        ));
        // Read on the blocking pool, so telling the LAN reads memory only.
        tokio::spawn(crate::uplink::Uplink::keep_subnets(Arc::downgrade(
            &services.uplink,
        )));
        let users = registry.users().clone();
        let playlist_listeners = crate::events::PlaylistListeners::new(registry.clone());
        tokio::spawn(crate::events::tell_playlist_news(
            services.playlists.news(),
            playlist_listeners.clone(),
            addresses.streams.clone(),
        ));
        let subtitle_listeners = crate::events::SubtitleListeners::new(registry.clone());
        tokio::spawn(crate::events::tell_subtitle_news(
            services.subtitle_timings.changes(),
            subtitle_listeners.clone(),
            addresses.streams.clone(),
        ));
        let download_listeners = crate::events::DownloadListeners::new(registry.clone());
        tokio::spawn(crate::events::tell_download_news(
            services.downloads.subscribe(),
            download_listeners.clone(),
            addresses.streams.clone(),
        ));
        tokio::spawn(crate::events::tell_liked_news(
            services.playlists.news(),
            download_listeners.clone(),
            addresses.streams.clone(),
        ));
        let federation_listeners = crate::events::FederationListeners::new(registry.clone());
        if let Some(federation) = &services.federation {
            tokio::spawn(crate::events::tell_libraries_news(
                federation.libraries_changed(),
                federation_listeners.clone(),
                addresses.streams.clone(),
            ));
        }
        tokio::spawn(crate::events::tell_sharing_news(
            services.sharing.changes(),
            users.clone(),
            addresses.streams.clone(),
        ));
        tokio::spawn(crate::connection_users::forget_ended_sessions(
            services.auth.clone(),
            users.clone(),
        ));
        let features = crate::events::ConnectionFeatures::new(registry.clone());
        tokio::spawn(crate::events::tell_watch_news(
            services.watch.changes(),
            users.clone(),
            features.clone(),
            addresses.streams.clone(),
        ));
        // RFC-007: what changed in Plex, to connections with the feature.
        let item_listeners = crate::content_teller::ItemListeners::new(registry.clone());
        if let Some(live) = &services.live {
            tokio::spawn(
                crate::content_teller::Teller {
                    live: Arc::downgrade(live),
                    users: users.clone(),
                    features: features.clone(),
                    items: item_listeners.clone(),
                    sharing: Arc::downgrade(&services.sharing),
                    store: services.auth.store().clone(),
                    streams: addresses.streams.clone(),
                }
                .tell(),
            );
        }
        tokio::spawn(crate::content_teller::forget_on_sharing(
            services.sharing.changes(),
            users.clone(),
            item_listeners.clone(),
        ));
        services.auth.on_profile(crate::events::ProfileTeller {
            users: users.clone(),
            features: features.clone(),
            connections: connections.clone(),
            streams: addresses.streams.clone(),
        });
        // P8-04: a paired server's user's playback that ends here other than
        // by its own stop is told to its connection, so a server playing it
        // on ends its own at once.
        let remote_plays = RemotePlays::default();
        let playbacks = Arc::downgrade(&services.playbacks);
        let (ends, streams) = (remote_plays.clone(), addresses.streams.clone());
        services.playbacks.on_end(Box::new(move |handle| {
            let Some(device) = ends.lock().remove(handle) else {
                return;
            };
            let Some(playbacks) = playbacks.upgrade() else {
                return;
            };
            streams.send(
                device,
                spoolframe_protocol::Event::PlaybackEnded {
                    handle: PlaybackHandle::from(handle.to_owned()),
                    error: playback_refusal(playbacks.gone(handle)),
                },
            );
        }));
        Self {
            connections,
            services,
            info: Arc::new(info),
            name,
            addresses,
            instance: uuid::Uuid::now_v7().to_string(),
            operations: Arc::new(operations::new(budgets)),
            desk,
            http_playback,
            registry,
            users,
            playlist_listeners,
            subtitle_listeners,
            item_listeners,
            download_listeners,
            federation_listeners,
            features,
            plays,
            remote_plays,
        }
    }

    /// The session service, with what this handler's desk keeps.
    fn session(&self) -> session::SessionService<'_> {
        self.services.session(&self.desk)
    }

    /// Federation, if the Hello named the experimental feature, whoever
    /// asks: for what is checked before any session is known.
    fn federation_named(&self, hello: &Hello) -> Option<&Arc<crate::federation::Federation>> {
        let asked = hello
            .experimental
            .iter()
            .any(|n| n == spoolframe_protocol::experimental::FEDERATION);
        self.services.federation.as_ref().filter(|_| asked)
    }

    /// The experimental features this server has on (PX-49).
    fn experimental_on(&self) -> Vec<&'static str> {
        crate::protocol_info::experimental_on(
            self.http_playback.is_some(),
            self.services.federation.is_some(),
            self.services.artwork.faces().is_some(),
        )
    }

    /// One stream: its kind byte, then (for RPC) one request and its
    /// response.
    async fn stream(
        &self,
        connection: Connection,
        state: Arc<ConnectionState>,
        mut send: SendStream,
        mut recv: RecvStream,
        place: Option<RemotePlace>,
    ) {
        let _answering = state.peer.answering();
        // What the connection allowed when this stream was taken: a wait
        // in the app's trace before it is the stream limit's or not.
        let (limits, streams) = (state.peer.limits(), state.peer.streams_now());
        let mut place = place;
        // A stream holds one of the peer's few stream credits, and its
        // frame's memory, until its first frame is in (PX-10).
        let first = tokio::time::timeout(self.connections.admission().first_frame, async {
            let kind = recv.read_u8().await?;
            let frame = if kind == bi::RPC || kind == bi::RESOURCE {
                Some(codec::read_frame_bytes_within(&mut recv, state.peer.max_frame()).await)
            } else {
                None
            };
            Ok::<_, std::io::Error>((kind, frame))
        })
        .await;
        let (kind, frame) = match first {
            Ok(Ok(first)) => first,
            // The stream ended before its kind byte.
            Ok(Err(_)) => return,
            Err(_) => {
                tracing::debug!(
                    endpoint = %connection.remote_id().fmt_short(),
                    "a stream's first frame did not arrive in time"
                );
                let code = VarInt::from_u32(reset::FIRST_FRAME_TIMEOUT);
                let _ = send.reset(code);
                let _ = recv.stop(code);
                return;
            }
        };
        let Some(request) = frame else {
            // A kind from a newer client. The stream is refused; the
            // connection carries on.
            tracing::debug!(kind, "refusing a stream of unknown kind");
            let code = VarInt::from_u32(reset::UNKNOWN_STREAM_KIND);
            let _ = send.reset(code);
            let _ = recv.stop(code);
            return;
        };
        if kind == bi::RESOURCE {
            // The place is the stream's: what it sends is the reply.
            let _place = place;
            self.resource(&connection, &state, send, recv, request, (limits, streams))
                .await;
            return;
        }
        // Named once, from its `type` alone, and the name is used
        // wherever the request is named (finding 50). The client chose
        // it: at most 64 characters, on one line (C-12).
        let name = match &request {
            Ok(bytes) => refusals::bounded(&codec::rpc_request_type(bytes).unwrap_or_default()),
            Err(_) => String::new(),
        };
        let (response, span) = match &request {
            Ok(bytes) => {
                // One span per request, named by its type, with how it went,
                // the path its connection takes now and what kind of app
                // asked: never its session, its user or its arguments
                // (P3-14).
                use tracing::Instrument as _;
                let span = tracing::info_span!(
                    "client request",
                    request = name.as_str(),
                    outcome = tracing::field::Empty,
                    connection.path = state.path().kind().as_str(),
                    client.platform = tracing::field::Empty,
                    client.name = tracing::field::Empty,
                    protocol.version = tracing::field::Empty,
                    reply.bytes = tracing::field::Empty,
                    limits,
                    peer.streams = streams,
                );
                // A child of the app's span when the request says which
                // (`RpcRequest::trace`): one trace from the app's tap to
                // the Plex call. Set before the span is first entered.
                if let Some(parent) = codec::rpc_trace(bytes) {
                    crate::telemetry::adopt(&span, parent);
                }
                let began = std::time::Instant::now();
                let (reply, known) = async {
                    match decode_request(bytes) {
                        Ok(wire) => {
                            let known = !matches!(wire.envelope.request, Request::Unknown);
                            let abandonable = classify::of(&wire.envelope.request).abandon
                                == classify::Abandon::WhenUnwaited;
                            let answering = self.answer_whole(
                                &connection,
                                &state,
                                bytes,
                                wire,
                                &name,
                                place.take(),
                            );
                            // A read the client stopped waiting for (a
                            // scope switched, a screen left) is dropped,
                            // its Plex and database reads with it, rather
                            // than answered to no one. A mutation runs to
                            // its end: it is not raced.
                            let reply = if abandonable {
                                tokio::select! {
                                    reply = answering => Some(reply),
                                    _ = send.stopped() => None,
                                }
                            } else {
                                Some(answering.await)
                            };
                            (reply, known)
                        }
                        // A Hello of another revision need not decode as
                        // this one's: it is refused for its revision, which
                        // an app shows, not as malformed.
                        Err(e) => (
                            Some(
                                Response::Err(match SaidHello::of(bytes).protocol_version {
                                    Some(said)
                                        if name == "hello"
                                            && said != spoolframe_protocol::PROTOCOL_VERSION =>
                                    {
                                        wrong_revision(said)
                                    }
                                    _ => Error::Malformed {
                                        message: e.to_string(),
                                    },
                                })
                                .into(),
                            ),
                            false,
                        ),
                    }
                }
                .instrument(span.clone())
                .await;
                let Some(reply) = reply else {
                    span.record("outcome", "abandoned");
                    self.services.metrics.client_request(
                        name.as_str(),
                        "abandoned",
                        began.elapsed(),
                    );
                    return;
                };
                let outcome = match &reply.response {
                    Response::Err(error) => crate::telemetry::error_kind(error),
                    _ => "ok".into(),
                };
                span.record("outcome", outcome.as_str());
                // The type as the metrics name it: one this build knows,
                // as the client chooses what it sends (C-12).
                self.services.metrics.client_request(
                    if known { name.as_str() } else { "unknown" },
                    &outcome,
                    began.elapsed(),
                );
                // Once it has said Hello: a Hello's own span too.
                if let Some(hello) = state.hello.get() {
                    span.record("client.platform", hello.platform.as_str());
                    span.record("client.name", hello.client_name.as_str());
                    span.record("protocol.version", i64::from(hello.protocol_version));
                }
                (reply, span)
            }
            Err(e) => (
                Response::Err(Error::Malformed {
                    message: e.to_string(),
                })
                .into(),
                tracing::Span::none(),
            ),
        };
        if let Response::Err(error) = &response.response {
            self.count_error(error);
            if let Ok(bytes) = &request {
                self.refused(&connection, Frame::Rpc(bytes, &name), error)
                    .await;
            }
            // A frame that could not be read before any Hello was this
            // device's Hello, as far as it can tell.
            if name == "hello" || (request.is_err() && state.hello.get().is_none()) {
                self.hello_refused(&connection, request.as_deref().ok(), error)
                    .await;
            }
        }
        let response = RpcResponse {
            server: self.instance(),
            reply: response,
        };
        // The reply's encoding and writing, under its request's span: the
        // app waits for them too, and a large page costs its time here.
        let write = tracing::info_span!(
            target: crate::metrics::stage::PERF,
            parent: &span,
            "reply.write",
            bytes = tracing::field::Empty,
        );
        let encoded = write.in_scope(|| {
            encode_reply(
                &response,
                self.features.has(state.id, Feature::RatingSources),
            )
        });
        let written = match encoded {
            Ok(bytes) => {
                write.record("bytes", bytes.len());
                span.record("reply.bytes", bytes.len());
                use tracing::Instrument as _;
                codec::write_encoded_reply(&mut send, &bytes)
                    .instrument(write.clone())
                    .await
            }
            Err(e) => Err(e),
        };
        let sent = match written {
            // Nothing of it was written. The client gets the reason, not a
            // stream that ends with no response.
            Err(codec::CodecError::TooLarge { len }) => {
                tracing::warn!(
                    request = name.as_str(),
                    len,
                    "a reply is over the frame limit"
                );
                let refusal = RpcResponse {
                    server: self.instance(),
                    reply: Response::Err(Error::ReplyTooLarge { bytes: len }).into(),
                };
                codec::write_reply(&mut send, &refusal).await
            }
            sent => sent,
        };
        // The request's spans end once its reply is written: not after
        // the client's acknowledgement, a round trip that is the network's.
        drop(write);
        drop(span);
        if let Err(e) = sent {
            tracing::debug!(error = %e, "cannot send a response");
            return;
        }
        let _ = send.finish();
        delivered(&send).await;
    }

    /// `answer`, for a request holding `place`, a paired server's
    /// session's: on a task of its own, within the server's wait for its
    /// kind and a grace, so it runs to its end whole though the connection
    /// closes meanwhile, which ends only the reply; what it holds is the
    /// place. Any other request is answered as it is.
    async fn answer_whole(
        &self,
        connection: &Connection,
        state: &Arc<ConnectionState>,
        bytes: &[u8],
        wire: RpcRequest,
        name: &str,
        place: Option<RemotePlace>,
    ) -> RpcReply {
        let Some(place) = place else {
            return self.answer(connection, state, bytes, wire, name).await;
        };
        let wait =
            spoolframe_protocol::policy::server_wait(&wire.envelope.request) + REMOTE_ANSWER_GRACE;
        let (this, connection, state, bytes, named) = (
            self.clone(),
            connection.clone(),
            state.clone(),
            bytes.to_vec(),
            name.to_owned(),
        );
        let answered = tokio::spawn(async move {
            let _place = place;
            tokio::time::timeout(wait, this.answer(&connection, &state, &bytes, wire, &named)).await
        })
        .await;
        match answered {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                tracing::warn!(
                    request = name,
                    wait_secs = wait.as_secs(),
                    "a paired server's session's request took longer than its wait: given up on"
                );
                Response::Err(Error::Unavailable {
                    message: "the server cannot answer now".into(),
                })
                .into()
            }
            Err(e) => {
                tracing::warn!(request = name, error = %e, "a request's task ended early");
                Response::Err(Error::Unavailable {
                    message: "the server cannot answer now".into(),
                })
                .into()
            }
        }
    }

    fn instance(&self) -> ServerInstance {
        ServerInstance {
            id: self.instance.clone().into(),
            time_ms: crate::operations::now_ms(),
        }
    }

    async fn answer(
        &self,
        connection: &Connection,
        state: &Arc<ConnectionState>,
        bytes: &[u8],
        wire: RpcRequest,
        name: &str,
    ) -> RpcReply {
        // The session a mutation was authenticated with for its operation,
        // handed to its execution so it is not looked up twice (Review
        // 2026-10-11 N2.3): set below, before the execution runs.
        let known: Arc<std::sync::OnceLock<(SessionId, Who)>> = Arc::default();
        // The request as decoded above, handed to its execution: its frame
        // is read once (review 2026-10-12). Owned, as a mutation's
        // execution is spawned.
        let execute = {
            let this = self.clone();
            let connection = connection.clone();
            let state = state.clone();
            let name = name.to_owned();
            let known = known.clone();
            move |wire: RpcRequest| async move {
                let expected = wire.expected_revision;
                // What the revision below is told from, kept before the
                // request goes to its answer.
                let request = match &wire.envelope.request {
                    request @ (Request::ChangeQuality { .. }
                    | Request::ChangeSubtitle { .. }
                    | Request::ChangeAudio { .. }
                    | Request::SeekPlayback { .. }
                    | Request::PlaybackRevision { .. }) => Some(request.clone()),
                    _ => None,
                };
                let response = this
                    .answer_once(&connection, &state, wire, &name, known.get().cloned())
                    .await;
                let playback = match (&response, request) {
                    (Response::Ok(Reply::PlaybackStarted { handle, .. }), _) => {
                        Some(PlaybackRevision {
                            handle: handle.clone(),
                            revision: 0,
                        })
                    }
                    // A quality that gives the same plan restarts nothing, and
                    // its revision stays: told as it is.
                    (
                        Response::Ok(Reply::PlaybackChanged { .. }),
                        Some(Request::ChangeQuality { handle, .. }),
                    ) => this
                        .services
                        .playbacks
                        .revision_of(&handle)
                        .map(|revision| PlaybackRevision { handle, revision }),
                    (
                        Response::Ok(Reply::PlaybackChanged { .. } | Reply::PlaybackSeeked { .. }),
                        Some(
                            Request::ChangeSubtitle { handle, .. }
                            | Request::ChangeAudio { handle, .. }
                            | Request::SeekPlayback { handle, .. },
                        ),
                    ) => Some(PlaybackRevision {
                        handle,
                        revision: expected.expect("checked by control") + 1,
                    }),
                    (
                        Response::Ok(Reply::PlaybackRevision { revision }),
                        Some(Request::PlaybackRevision { handle }),
                    ) => Some(PlaybackRevision {
                        handle,
                        revision: *revision,
                    }),
                    _ => None,
                };
                RpcReply { response, playback }
            }
        };
        if spoolframe_protocol::policy::retry_safe(&wire.envelope.request)
            || matches!(wire.envelope.request, Request::Unknown)
            // Retry-safe before 0.22 and sent with an operation id since:
            // one sent without (an SDK from before) is still done, as it
            // was then, rather than refused.
            || (wire.operation.is_none()
                && spoolframe_protocol::policy::op_id_since_0_22(&wire.envelope.request))
        {
            return execute(wire).await;
        }
        // Preserve the handshake error even for an old or anonymous request.
        if state.hello.get().is_none() {
            return Response::Err(Error::HandshakeRequired).into();
        }
        let Some(operation) = wire.operation.clone() else {
            return Response::Err(Error::Malformed {
                message: "mutation requires an operation ID".into(),
            })
            .into();
        };
        let endpoint = connection.remote_id().to_string();
        let class = operations::class(&wire.envelope.request);
        let fingerprint = *blake3::hash(bytes).as_bytes();
        let now = crate::operations::now_ms();
        let named = operations::named(&operation);
        let cached = match self.operations.lookup(
            class.pool,
            &endpoint,
            &self.instance,
            named,
            fingerprint,
            now,
        ) {
            Ok(cached) => cached,
            Err(refusal) => return Response::Err(operations::refused(refusal)).into(),
        };
        let invocation = if let Some(cached) = cached {
            Ok(cached)
        } else {
            let mut user = None;
            if !class.pool.anonymous() {
                let (session, signed_in) = match self
                    .authenticate_or_remote(connection, state, wire.envelope.session.clone())
                    .await
                {
                    Ok(user) => user,
                    Err(error) => return Response::Err(error).into(),
                };
                if !matches!(wire.envelope.request, Request::UnlockProfile { .. })
                    && let Err(error) = state.locks.lock().use_session(&session)
                {
                    return Response::Err(error).into();
                }
                user = Some(signed_in.principal().to_string());
                let _ = known.set((session, signed_in));
            }
            self.operations.begin(
                crate::operations::Owner {
                    endpoint: &endpoint,
                    user: user.as_deref(),
                },
                &self.instance,
                named,
                fingerprint,
                class,
                crate::operations::now_ms(),
            )
        };
        let invocation = match invocation {
            Ok(invocation) => invocation,
            Err(refusal) => return Response::Err(operations::refused(refusal)).into(),
        };
        let replay = invocation.execute.is_none();
        // What a replay below reads of the request, which its execution
        // may take.
        let relocked = matches!(
            wire.envelope.request,
            Request::UnlockProfile { .. } | Request::SetPinRequired { .. }
        );
        let session = wire.envelope.session.clone();
        if let Some(ticket) = invocation.execute {
            let pending = self.operations.clone();
            // In the request's span: a spawned task starts with none, and
            // what the execution did (a Plex request, its log lines) went
            // to Tempo as traces of their own, the request's span empty.
            let execute = tracing::Instrument::in_current_span(execute(wire));
            tokio::spawn(async move {
                let reply = execute.await;
                pending.finish(
                    ticket,
                    operations::completion(reply),
                    crate::operations::now_ms(),
                );
            });
        }
        let mut outcome = invocation.outcome;
        let reply = match outcome.wait_for(Option::is_some).await {
            Ok(reply) => reply.clone().expect("waited for an outcome"),
            Err(_) => return Response::Err(Error::Internal).into(),
        };
        // A replay can recover an outcome, but cannot restore a PIN
        // unlock from another connection or from before a profile switch.
        if replay && matches!(reply.response, Response::Ok(_)) && relocked {
            let (session, _) = match self
                .authenticate_or_remote(connection, state, session)
                .await
            {
                Ok(user) => user,
                Err(error) => return Response::Err(error).into(),
            };
            if state.locks.lock().locked(&session) {
                return Response::Err(Error::ProfileLocked).into();
            }
        }
        reply
    }

    /// `read`'s playback, checked as every read is: its session's and
    /// endpoint's, at `revision` (the service's); then the session's lock.
    async fn checked_read(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        read: &MediaRead,
        revision: u64,
    ) -> Result<spoolframe_services::vod::ReadCheck, Error> {
        let checked = self
            .services
            .vod()
            .check_read(&connection.remote_id(), read, revision)
            .await
            .map_err(vod_error)?;
        // The lock, in memory, on every read. A session this connection
        // has not looked up yet (a playback started before a reconnect) is
        // looked up first, so a new connection does not skip its lock.
        let known = state.locks.lock().knows(&read.session);
        if !known {
            self.authenticate_unrestricted_or_remote(connection, state, Some(read.session.clone()))
                .await?;
        }
        state.locks.lock().use_session(&read.session)?;
        Ok(checked)
    }

    fn store(&self) -> &crate::store::Store {
        self.services.auth.store()
    }

    /// Open the server→client events stream for `connection`, and tell
    /// `peer` of it, if given.
    async fn open_events(&self, connection: &Connection, id: ConnectionId, peer: Option<&Peer>) {
        let opened = async {
            let mut stream = connection.open_uni().await.map_err(std::io::Error::other)?;
            stream.write_u8(uni::EVENTS).await?;
            Ok::<_, std::io::Error>(stream)
        };
        // A client whose transport allows no stream of the server's own
        // would hold its Hello's answer for the connection's life: it is
        // given what a first frame is, then goes without events.
        let within = self.connections.admission().first_frame;
        match tokio::time::timeout(within, opened).await {
            Ok(Ok(stream)) => {
                // Closed while the stream opened, it is not kept: its
                // registration is gone.
                if let Some(stream) = self.addresses.streams.insert(id, stream)
                    && let Some(peer) = peer
                {
                    peer.events_opened(stream);
                }
            }
            Ok(Err(e)) => tracing::debug!(error = %e, "cannot open the events stream"),
            Err(_) => tracing::debug!(
                ?within,
                "the client opened no stream for the server's events in time; it gets none"
            ),
        }
    }
}

impl ProtocolHandler for ClientProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let stable = connection.stable_id();
        // Named by its key in the log: who is signed in on it is a matter
        // of each request's session, not of the connection (P1-12).
        let endpoint = connection.remote_id();
        // A device with a live session gets the normal limits; any other
        // is a stranger, held only while there is room for one (PX-10).
        // A portable guest's session (P7-06) gives the limits, not a
        // local user's standing with the strangers' budget.
        // One store query for both (CR-11 L17): every connection asks it
        // before the strangers' cap is checked. A store error makes it a
        // stranger, which fails safe.
        let key = spoolframe_protocol::EndpointKey::from_bytes(*connection.remote_id().as_bytes());
        let (known, local) = match self.store().endpoint_sessions(&key).await {
            Ok(found) => (found.any(), found.local),
            Err(e) => {
                tracing::warn!(error = %e, "cannot look the device's sessions up");
                (false, false)
            }
        };
        // A paired server's user's device, in the session its play token
        // opened (P8-04), kept in memory: one reconnecting mid-play is not
        // a stranger, but its connections are capped (C8-04), as a paired
        // server holding one session could open them without end.
        let remote = if known {
            Vec::new()
        } else {
            self.services.auth.remote_sessions().endpoint_pairs(&key)
        };
        let admitted = if remote.is_empty() {
            self.connections.admit(&connection, known, local)
        } else {
            self.connections.admit_remote(&connection, remote.clone())
        };
        let Some(peer) = admitted else {
            let why: &[u8] = if !remote.is_empty() {
                tracing::info!(
                    endpoint = %endpoint.fmt_short(),
                    "refusing a connection: too many in a paired server's sessions"
                );
                b"too many connections in a paired server's sessions; try again later"
            } else {
                tracing::info!(
                    endpoint = %endpoint.fmt_short(),
                    "refusing a connection: too many devices that are not signed in"
                );
                b"too many devices that are not signed in; try again later"
            };
            connection.close(VarInt::from_u32(close::BUSY), why);
            // Stay until the close is delivered, or the peer never sees why.
            let _ = tokio::time::timeout(SHUTDOWN_NOTICE, connection.closed()).await;
            return Ok(());
        };
        // Every connection starts anonymous, and most that stay so are an
        // app checking in: INFO is for the sign-in, and the disconnect.
        tracing::debug!(endpoint = %endpoint.fmt_short(), known, remote = !remote.is_empty(), "client connected");
        // Before the paths are read, so no change after it goes unseen.
        let path_events = connection.path_events();
        let path = path_now(&connection, &self.services.uplink);
        let lan_held = std::sync::atomic::AtomicBool::new(path.on_lan());
        let id = ConnectionId::next();
        let registration = self.registry.register(id, stable);
        self.services.playbacks.connection_opened(id);
        let state = Arc::new(ConnectionState {
            id,
            peer,
            hello: OnceLock::new(),
            capabilities: OnceLock::new(),
            locks: parking_lot::Mutex::default(),
            paths: parking_lot::Mutex::new(
                (path != LinkPath::Unknown)
                    .then_some(path)
                    .into_iter()
                    .collect(),
            ),
            switches: std::sync::atomic::AtomicU64::new(0),
            path_log: parking_lot::Mutex::default(),
            uplink: self.services.uplink.clone(),
            counted: parking_lot::Mutex::default(),
            punch: parking_lot::Mutex::default(),
            metrics: self.services.metrics.clone(),
            lan_held,
        });
        if let Some(path) = state.paths.lock().last() {
            state.path_is(path);
        }
        tokio::spawn(log_paths(
            connection.weak_handle(),
            path_events,
            Arc::downgrade(&state),
        ));
        tokio::spawn(watch_link(
            connection.weak_handle(),
            spoolframe_protocol::EndpointKey::from_bytes(*connection.remote_id().as_bytes()),
            Arc::downgrade(&state),
            self.services.playbacks.clone(),
        ));

        // A connection let in by a paired server's session owns its streams'
        // tasks: aborted with it, as a paired server's are on federation/1.
        // A local user's run on as before: a request of its that outlives
        // the connection (a sign-out's drain, a mutation's spawned
        // execution) is meant to.
        let mut requests = tokio::task::JoinSet::new();
        let reason = loop {
            let accepted = tokio::select! {
                accepted = connection.accept_bi() => accepted,
                // Those that ended, so the set holds only what is in hand.
                Some(_) = requests.join_next(), if !requests.is_empty() => continue,
            };
            match accepted {
                Ok((send, recv)) => {
                    // Past the remote caps once a token was redeemed on it
                    // (Z8-01): closing, and answering nothing more.
                    if state.peer.refused() {
                        reset_busy(send, recv, &endpoint);
                        continue;
                    }
                    // A remote session's stream takes its pair's place among
                    // the requests in hand before anything of it is read,
                    // resource streams included; past the budget it is
                    // reset `BUSY`. The place also says whose the stream is.
                    let pairs = state.peer.remote_pairs();
                    let place = if pairs.is_empty() {
                        None
                    } else {
                        match self.connections.take_remote_request(&pairs) {
                            Some(place) => Some(place),
                            None => {
                                reset_busy(send, recv, &endpoint);
                                continue;
                            }
                        }
                    };
                    let owned = place.is_some();
                    let this = self.clone();
                    let connection = connection.clone();
                    let state = state.clone();
                    let stream =
                        async move { this.stream(connection, state, send, recv, place).await };
                    if owned {
                        requests.spawn(stream);
                    } else {
                        tokio::spawn(stream);
                    }
                }
                Err(reason) => break reason,
            }
        };
        // Aborted and joined before the connection's place is given back
        // (`remove` below). A request's work runs on apart, to its end.
        requests.abort_all();
        while requests.join_next().await.is_some() {}

        // What it carried since the last count: the rest of its bytes.
        state.count_link(&connection, false);
        // Everything kept of it goes, and nothing noted later is kept.
        drop(registration);
        self.connections.remove(stable);
        self.services.connected.closed(stable);
        self.services.playbacks.connection_closed(id);
        let signed_in = state.peer.was_signed_in();
        if signed_in || !hung_up(&reason) {
            tracing::info!(
                endpoint = %endpoint.fmt_short(),
                users = %state.peer.users(),
                %reason,
                signed_in,
                paths = %state.paths(),
                "client disconnected"
            );
        } else {
            tracing::debug!(
                endpoint = %endpoint.fmt_short(),
                %reason,
                signed_in,
                paths = %state.paths(),
                "client disconnected"
            );
        }
        self.end_playbacks_unless_back(connection.remote_id());
        Ok(())
    }

    /// Tell every client the server is going away, before the router
    /// closes the connections.
    async fn shutdown(&self) {
        self.services.previews.stop();
        self.services.index_ahead.stop();
        self.services.ocr_ahead.stop();
        let notices = self
            .addresses
            .streams
            .drain()
            .into_iter()
            .map(|stream| async move {
                let mut stream = stream.lock().await;
                write_frame(&mut *stream, &Event::ShuttingDown).await?;
                stream.finish().map_err(std::io::Error::other)?;
                // Wait for the client to acknowledge it; closing the
                // connection first could drop the frame.
                let _ = stream.stopped().await;
                Ok::<_, codec::CodecError>(())
            });
        deliver(notices).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C-13: shutdown notices went to clients one at a time, each given
    /// `SHUTDOWN_NOTICE`, so N clients that did not take theirs held the
    /// shutdown up N times as long.
    #[tokio::test(start_paused = true)]
    async fn clients_that_do_not_take_their_notice_hold_shutdown_up_once_together() {
        let started = tokio::time::Instant::now();
        deliver((0..8).map(|_| std::future::pending::<Result<(), codec::CodecError>>())).await;
        let took = started.elapsed();
        assert!(
            took <= SHUTDOWN_NOTICE,
            "8 clients held shutdown up {took:?}"
        );
    }

    #[test]
    fn the_shared_probe_allowance_matches_the_media_probers_default() {
        assert_eq!(
            spoolframe_protocol::policy::wait::PROBE,
            spoolframe_media::Prober::DEFAULT_TIMEOUT
        );
    }
}
