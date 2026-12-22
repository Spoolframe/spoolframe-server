//! A stand-in server that can stop answering without closing anything:
//! the connection stays up and QUIC keeps acknowledging packets, but no
//! request on it is answered. That is what a client sees when the server
//! side of a connection quietly died (an app suspended by iOS comes back
//! to it), and it is worse than a lost path: nothing in QUIC times it out.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointId, RelayMode, SecretKey};
use spoolframe_protocol::codec::{decode, read_frame_bytes, request_type, write_frame};
use spoolframe_protocol::streams::{bi, uni};
use spoolframe_protocol::{
    AuthMethod, CLIENT_ALPN, DeviceSignInRequest, EndpointKey, Error, Event, Features,
    PROTOCOL_VERSION, Reply, Request, Response, ServerId, ServerInfo, SessionId, UserSummary,
};
use spoolframe_types::Role;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct State {
    /// Each connection's "stop answering" switch, in the order accepted.
    connections: Mutex<Vec<Arc<AtomicBool>>>,
    /// No connection, open or new, answers anything.
    frozen: AtomicBool,
    /// Requests of these types are never answered; others are.
    stalled: Mutex<HashSet<String>>,
    /// Each request's type and the connection (from 0) it came on.
    requests: Mutex<Vec<(usize, String)>>,
    /// Each request's type, its place in [`ARRIVALS`], and the request.
    invocations: Mutex<Vec<(String, u64, spoolframe_protocol::rpc::RpcRequest)>>,
    /// The length advertised by binary replies and the bytes actually sent.
    body: Mutex<(u64, Vec<u8>)>,
    /// Binary replies' bytes go out this many at a time, this far apart:
    /// a slow link, or an encode still writing.
    trickle: Mutex<Option<(usize, std::time::Duration)>>,
    /// The addresses the `ServerAddresses` event pushes (PX-12).
    told: Mutex<Vec<SocketAddr>>,
    /// The relays the `ServerAddresses` event lists.
    relays: Mutex<Vec<String>>,
    /// A device signed in here: from then on each connection is pushed
    /// the addresses after its Hello, as the server pushes a device that
    /// kept its session.
    signed_in: AtomicBool,
    /// Each connection's events stream (from 0), opened at its Hello.
    events: Mutex<HashMap<usize, Arc<tokio::sync::Mutex<SendStream>>>>,
    /// What `ServerInfo` and `DeviceSignInStarted` give as the web UI.
    web_url: Mutex<Option<String>>,
    /// Every connection accepted, to close them all at once.
    open: Mutex<Vec<Connection>>,
    /// `Hello` is refused as the server refuses another protocol revision.
    refuse_hellos: AtomicBool,
    /// `SetPinRequired` is refused as invalid.
    refuse_pin_required: AtomicBool,
    /// Answer `LeaveServer` with `LastAdmin` (PX-47), and `WhoAmI` that
    /// the user cannot leave.
    last_admin: AtomicBool,
    /// The protocol revision `ServerInfo` says, when not this build's.
    protocol: Mutex<Option<u32>>,
    /// The server id `ServerInfo` says, when not the one made from the key.
    server_id: Mutex<Option<String>>,
    /// The key `ServerInfo` says, as text, when not the stub's own.
    endpoint_text: Mutex<Option<String>>,
    /// `ServerInfo` says accounts are made without an invite, as no
    /// server does yet.
    open_sign_up: AtomicBool,
    /// The regular features it has, of which `ServerInfo` names those a
    /// `Hello` named.
    features: Mutex<Features>,
    /// `AwaitDeviceSignIn` is answered (approved) but each of this many
    /// first answers is lost: its connection is cut before it goes out.
    lost_answers: std::sync::atomic::AtomicUsize,
    /// The operation the device sign-in was decided for, once it was:
    /// only that operation is answered `LoggedIn` (replayed); any other
    /// finds it handed over already.
    decided_for: Mutex<Option<spoolframe_protocol::OperationId>>,
    /// Sessions made for device sign-ins.
    device_sessions: std::sync::atomic::AtomicUsize,
    /// The type of each stalled request whose stream the client stopped:
    /// it gave up on it.
    stopped: Mutex<Vec<String>>,
    /// Stalled requests waiting now are answered after all.
    released: tokio::sync::Notify,
    /// `Logout` is not answered: its connection is closed with
    /// `close::SIGNED_OUT` first, as the server signs a device out when
    /// its last session ends, before the answer goes out.
    sign_out_on_logout: AtomicBool,
    /// The playbacks it holds, by handle; and how many it started.
    playbacks: Mutex<(HashSet<String>, usize)>,
    /// Where its one paired server is to be dialled, as `RemoteHints`
    /// tells a device of every `fed:` item.
    paired: Mutex<Option<spoolframe_protocol::federation::RemoteHints>>,
    /// How many play tokens `RemoteGrant` gave.
    grants: std::sync::atomic::AtomicUsize,
    /// Playbacks it ended, as an idle expiry does: a read of one is
    /// `PlaybackExpired`.
    ended: Mutex<HashSet<String>>,
    /// Requests of these types are refused, as a server error.
    refused: Mutex<HashSet<String>>,
    /// The place in [`ARRIVALS`] of each read of an ended playback.
    expired_reads: Mutex<Vec<u64>>,
    /// The size of the file each playback started plays, when not 1000.
    playback_size: Mutex<Option<u64>>,
    /// Every playback's revision, as `PlaybackRevision` gives it: a media
    /// read at another is refused with `RevisionConflict`.
    revision: std::sync::atomic::AtomicU64,
    /// Each media read moves the playback on before it is answered.
    move_on_read: AtomicBool,
    /// How many media reads arrived.
    media_reads: std::sync::atomic::AtomicUsize,
}

/// The order requests arrived in, across every stub: what came after
/// what, between two servers.
static ARRIVALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn arrived() -> u64 {
    ARRIVALS.fetch_add(1, Ordering::SeqCst)
}

pub struct Stub {
    endpoint: Endpoint,
    state: Arc<State>,
    task: tokio::task::JoinHandle<()>,
}

impl Stub {
    pub async fn start() -> Self {
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![CLIENT_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        Self::serving(endpoint)
    }

    /// A stub that lets a client have at most `streams` requests open at
    /// once, as the server lets a stranger have 4.
    pub async fn start_limited(streams: u32) -> Self {
        use iroh::endpoint::{QuicTransportConfig, VarInt};
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![CLIENT_ALPN.to_vec()])
            .transport_config(
                QuicTransportConfig::builder()
                    .max_concurrent_bidi_streams(VarInt::from_u32(streams))
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        Self::serving(endpoint)
    }

    /// How many times a client said it was blocked by the stream limit,
    /// over every connection open now.
    pub fn streams_blocked(&self) -> u64 {
        self.state
            .open
            .lock()
            .iter()
            .map(|c| c.stats().frame_rx.streams_blocked_bidi)
            .sum()
    }

    /// A stub with key `key`, bound only on `addrs` (at most one of each
    /// address family), so that it answers there and nowhere else.
    pub async fn start_on(key: SecretKey, addrs: &[SocketAddr]) -> Self {
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![CLIENT_ALPN.to_vec()])
            .clear_ip_transports();
        for addr in addrs {
            builder = builder.bind_addr(*addr).unwrap();
        }
        Self::serving(builder.bind().await.unwrap())
    }

    fn serving(endpoint: Endpoint) -> Self {
        let state = Arc::new(State::default());
        let task = tokio::spawn(accept(endpoint.clone(), state.clone()));
        Self {
            endpoint,
            state,
            task,
        }
    }

    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// The server id `ServerInfo` says.
    pub fn server_id(&self) -> String {
        server_id_of(self.endpoint.id(), &self.state)
    }

    pub fn addrs(&self) -> Vec<std::net::SocketAddr> {
        self.endpoint.addr().ip_addrs().copied().collect()
    }

    /// The sockets it is bound on, ports and all.
    pub fn bound(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    /// The connections open now stop answering for good; new ones answer.
    /// The server is alive, its old connections are not.
    pub fn kill_open_connections(&self) {
        for conn in self.state.connections.lock().iter() {
            conn.store(true, Ordering::SeqCst);
        }
    }

    /// Close every connection open now, as a server that restarted does.
    /// New ones are taken.
    pub fn close_open_connections(&self) {
        for conn in self.state.open.lock().drain(..) {
            conn.close(0u32.into(), b"restarting");
        }
    }

    /// Refuse `LeaveServer` as the last admin's (PX-47), and say so in
    /// `WhoAmI`.
    pub fn refuse_leaving(&self) {
        self.state.last_admin.store(true, Ordering::SeqCst);
    }

    /// Refuse every `SetPinRequired` from now on, as invalid.
    pub fn refuse_pin_required(&self) {
        self.state.refuse_pin_required.store(true, Ordering::SeqCst);
    }

    /// Refuse every `Hello` from now on, as a server refuses one of
    /// another protocol revision.
    pub fn refuse_hellos(&self) {
        self.state.refuse_hellos.store(true, Ordering::SeqCst);
    }

    /// Have the regular features `features` from the next `Hello` on.
    pub fn have_features(&self, features: Features) {
        *self.state.features.lock() = features;
    }

    /// Answer `Hello` with protocol revision `revision` from now on.
    pub fn speak_protocol(&self, revision: u32) {
        *self.state.protocol.lock() = Some(revision);
    }

    /// Answer `Hello` with server id `id` from now on: another server
    /// under this one's key.
    pub fn answer_as_server_id(&self, id: &str) {
        *self.state.server_id.lock() = Some(id.to_owned());
    }

    /// Answer `Hello` saying its key is `text`, as text, from now on.
    pub fn answer_as_endpoint(&self, text: &str) {
        *self.state.endpoint_text.lock() = Some(text.to_owned());
    }

    /// Nothing is answered, on any connection, until [`Stub::thaw`].
    pub fn freeze(&self) {
        self.state.frozen.store(true, Ordering::SeqCst);
    }

    /// Answer again; connections killed stay dead.
    pub fn thaw(&self) {
        self.state.frozen.store(false, Ordering::SeqCst);
    }

    /// Approve the device sign-in at its first wait, making one session,
    /// but lose the first `times` answers to it: each connection is cut
    /// before its answer goes out, as on a link that drops. The answer is
    /// replayed to the same operation only, as the server does.
    pub fn approve_and_lose_answers(&self, times: usize) {
        self.state.lost_answers.store(times, Ordering::SeqCst);
    }

    /// Close the connection a `Logout` comes on with `close::SIGNED_OUT`
    /// instead of answering it: the device's last session ended, and the
    /// sign-out reaches the device before any answer.
    pub fn sign_out_on_logout(&self) {
        self.state.sign_out_on_logout.store(true, Ordering::SeqCst);
    }

    /// How many sessions device sign-ins made here.
    pub fn device_sessions(&self) -> usize {
        self.state.device_sessions.load(Ordering::SeqCst)
    }

    /// Never answer a request of type `kind` (`"libraries"`), as a server
    /// that is slow at it; everything else, `Ping` too, is answered.
    pub fn stall(&self, kind: &str) {
        self.state.stalled.lock().insert(kind.to_owned());
    }

    /// Answer the stalled requests waiting now, and no longer stall `kind`.
    pub fn release(&self, kind: &str) {
        self.state.stalled.lock().remove(kind);
        self.state.released.notify_waiters();
    }

    /// How many stalled requests of type `kind` the client stopped
    /// waiting for, by stopping their streams.
    pub fn stopped(&self, kind: &str) -> usize {
        self.state
            .stopped
            .lock()
            .iter()
            .filter(|k| *k == kind)
            .count()
    }

    /// How many of the connections it accepted are open still.
    pub fn open_connections(&self) -> usize {
        self.state
            .open
            .lock()
            .iter()
            .filter(|c| c.close_reason().is_none())
            .count()
    }

    /// Why each connection the client closed was closed, as the client
    /// said it.
    pub fn close_reasons(&self) -> Vec<Vec<u8>> {
        self.state
            .open
            .lock()
            .iter()
            .filter_map(|c| match c.close_reason() {
                Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) => {
                    Some(close.reason.to_vec())
                }
                _ => None,
            })
            .collect()
    }

    /// How many connections it has accepted.
    pub fn connections(&self) -> usize {
        self.state.connections.lock().len()
    }

    /// How many requests of type `kind` arrived, answered or not.
    pub fn count(&self, kind: &str) -> usize {
        self.requests_of(kind).len()
    }

    /// Tell a signed-in device `addrs`, whether the stub is bound there
    /// or not, from the next push on.
    pub fn tell(&self, addrs: &[SocketAddr]) {
        *self.state.told.lock() = addrs.to_vec();
    }

    /// List `relays` in the `ServerAddresses` event from the next push on.
    pub fn tell_relays(&self, relays: &[&str]) {
        *self.state.relays.lock() = relays.iter().map(|r| (*r).to_owned()).collect();
    }

    /// Push the addresses to every connection that said Hello, as the
    /// server does when they change.
    pub async fn push(&self) {
        let indices: Vec<usize> = self.state.events.lock().keys().copied().collect();
        for index in indices {
            push(&self.state, index).await;
        }
    }

    /// Push a `PlaybackShare` event (PX-46) to every connection that said
    /// Hello, as the server does when a playback's share of its uplink
    /// moves.
    pub async fn push_share(&self, handle: &str, max_bitrate: Option<u64>) {
        let streams: Vec<_> = self.state.events.lock().values().cloned().collect();
        let event = Event::PlaybackShare {
            handle: spoolframe_protocol::PlaybackHandle::from(handle.to_owned()),
            max_bitrate,
        };
        for events in streams {
            let _ = write_frame(&mut *events.lock().await, &event).await;
        }
    }

    /// Push a `WatchChanged` event for `items` to every connection that
    /// said Hello, as the server does when another device of the user
    /// changes their watch state.
    pub async fn push_watch_changed(&self, items: Vec<spoolframe_types::MediaId>) {
        let streams: Vec<_> = self.state.events.lock().values().cloned().collect();
        let event = Event::WatchChanged { items };
        for events in streams {
            let _ = write_frame(&mut *events.lock().await, &event).await;
        }
    }

    /// Push `LibrariesChanged` to every connection that said Hello, as
    /// the server does when a library is shared, changed or revoked.
    pub async fn push_libraries_changed(&self) {
        let streams: Vec<_> = self.state.events.lock().values().cloned().collect();
        for events in streams {
            let _ = write_frame(&mut *events.lock().await, &Event::LibrariesChanged).await;
        }
    }

    /// Say `ShuttingDown` to every connection that said Hello, as the
    /// server does on SIGTERM: it takes no new connection from then on,
    /// writes the notice, finishes the events stream, and waits up to
    /// 500 ms for the client to stop it. The connections stay open until
    /// [`Stub::stop`].
    pub async fn say_shutting_down(&self) {
        self.task.abort();
        let streams: Vec<_> = self.state.events.lock().values().cloned().collect();
        for events in streams {
            let mut events = events.lock().await;
            if write_frame(&mut *events, &Event::ShuttingDown)
                .await
                .is_ok()
                && events.finish().is_ok()
            {
                let wait = std::time::Duration::from_millis(500);
                let _ = tokio::time::timeout(wait, events.stopped()).await;
            }
        }
    }

    /// Be paired with the server `hints` name: `RemoteHints` answers
    /// them, `RemoteGrant` a play token, and a `RedeemPlayToken` of it on
    /// any stub a session for that one item.
    pub fn pair_with(&self, hints: spoolframe_protocol::federation::RemoteHints) {
        *self.state.paired.lock() = Some(hints);
    }

    /// How many play tokens of the paired server were granted.
    pub fn grants(&self) -> usize {
        self.state.grants.load(Ordering::SeqCst)
    }

    /// End every playback it holds, as the server's idle expiry does: a
    /// read of one is `PlaybackExpired` from now on.
    // Only the crate's own tests (src/managed/routed_tests.rs, which
    // includes this file) ask it.
    #[allow(dead_code)]
    pub fn end_playbacks(&self) {
        let held: Vec<String> = self.state.playbacks.lock().0.drain().collect();
        self.state.ended.lock().extend(held);
    }

    /// Refuse every request of type `kind` (`"save_position"`) from now
    /// on, as a server that failed at it.
    pub fn refuse(&self, kind: &str) {
        self.state.refused.lock().insert(kind.to_owned());
    }

    /// Answer requests of type `kind` again ([`Stub::refuse`]).
    // Only the crate's own tests (src/managed/routed_tests.rs) use it.
    #[allow(dead_code)]
    pub fn accept(&self, kind: &str) {
        self.state.refused.lock().remove(kind);
    }

    /// Move every playback on to `revision` without a control reply
    /// saying so: as a seek applied whose answer was lost, or a paired
    /// origin's move.
    #[allow(dead_code)]
    pub fn move_playbacks_to(&self, revision: u64) {
        self.state.revision.store(revision, Ordering::SeqCst);
    }

    /// Move every playback on once more as each media read arrives,
    /// before it is answered, while `moving`.
    #[allow(dead_code)]
    pub fn move_playbacks_on_each_read(&self, moving: bool) {
        self.state.move_on_read.store(moving, Ordering::SeqCst);
    }

    /// How many media reads arrived.
    #[allow(dead_code)]
    pub fn media_reads(&self) -> usize {
        self.state.media_reads.load(Ordering::SeqCst)
    }

    /// Start each playback from now on on a file of `size` bytes: another
    /// file than before, which a resume does not swap in.
    pub fn playback_size(&self, size: u64) {
        *self.state.playback_size.lock() = Some(size);
    }

    /// How many playbacks were started.
    pub fn playbacks_started(&self) -> usize {
        self.state.playbacks.lock().1
    }

    /// Say `url` is the server's web UI from now on.
    pub fn web_url(&self, url: &str) {
        *self.state.web_url.lock() = Some(url.to_owned());
    }

    /// Say in `ServerInfo` that it is not invite-only.
    pub fn open_sign_up(&self) {
        self.state.open_sign_up.store(true, Ordering::SeqCst);
    }

    pub fn body(&self, announced: u64, bytes: &[u8]) {
        *self.state.body.lock() = (announced, bytes.to_vec());
    }

    /// Send binary replies `piece` bytes at a time, `every` apart.
    pub fn trickle(&self, piece: usize, every: std::time::Duration) {
        *self.state.trickle.lock() = Some((piece, every));
    }

    pub fn invocations(&self, kind: &str) -> Vec<spoolframe_protocol::rpc::RpcRequest> {
        self.stamped(kind).into_iter().map(|(_, r)| r).collect()
    }

    /// Each request of type `kind` with its place in the order requests
    /// arrived in, across every stub.
    pub fn stamped(&self, kind: &str) -> Vec<(u64, spoolframe_protocol::rpc::RpcRequest)> {
        self.state
            .invocations
            .lock()
            .iter()
            .filter(|(name, _, _)| name == kind)
            .map(|(_, at, request)| (*at, request.clone()))
            .collect()
    }

    /// The place, in the order requests arrived in, of each read of a
    /// playback it ended ([`Stub::end_playbacks`]).
    // Only the crate's own tests (src/managed/routed_tests.rs, which
    // includes this file) ask it.
    #[allow(dead_code)]
    pub fn expired_reads(&self) -> Vec<u64> {
        self.state.expired_reads.lock().clone()
    }

    /// The connection (from 0) each request of type `kind` arrived on.
    pub fn requests_of(&self, kind: &str) -> Vec<usize> {
        self.state
            .requests
            .lock()
            .iter()
            .filter(|(_, k)| k == kind)
            .map(|(conn, _)| *conn)
            .collect()
    }

    /// Stop, and return once the addresses it was bound on are free, so a
    /// stub started next on the same address binds there.
    ///
    /// iroh closes its UDP sockets only when the last handle on the
    /// endpoint is gone, and `close` does not wait for that: the accept
    /// task holds a clone until tokio drops it, each events stream in
    /// `state` holds its connection and with it the socket, and the
    /// tasks still serving streams drop theirs only when next polled.
    pub async fn stop(self) {
        let bound = self.endpoint.bound_sockets();
        self.task.abort();
        let _ = self.task.await;
        self.endpoint.close().await;
        self.state.events.lock().clear();
        self.state.open.lock().clear();
        drop(self.endpoint);
        drop(self.state);
        until_free(&bound).await;
    }
}

/// Wait until nothing holds a UDP socket on any of `addrs`.
async fn until_free(addrs: &[SocketAddr]) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    for addr in addrs {
        while let Err(err) = probe(*addr) {
            assert!(
                err.kind() == std::io::ErrorKind::AddrInUse
                    && tokio::time::Instant::now() < deadline,
                "{addr} was never freed: {err}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// Bind `addr` as iroh does, and let it go. iroh's IPv6 socket is IPv6
/// only; std's would be dual-stack, and so also need the IPv4 port of the
/// same number, which any other socket on the machine may hold for as
/// long as it likes (another test's endpoint, in CI: "[::]:59305 was
/// never freed").
pub fn probe(addr: SocketAddr) -> std::io::Result<()> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.bind(&addr.into())
}

async fn accept(endpoint: Endpoint, state: Arc<State>) {
    while let Some(incoming) = endpoint.accept().await {
        let Ok(conn) = incoming.await else {
            continue;
        };
        let dead = Arc::new(AtomicBool::new(false));
        let index = {
            let mut connections = state.connections.lock();
            connections.push(dead.clone());
            connections.len() - 1
        };
        state.open.lock().push(conn.clone());
        let id = endpoint.id();
        tokio::spawn(serve(conn, id, index, dead, state.clone()));
    }
}

async fn serve(
    conn: Connection,
    id: EndpointId,
    index: usize,
    dead: Arc<AtomicBool>,
    state: Arc<State>,
) {
    while let Ok((send, recv)) = conn.accept_bi().await {
        tokio::spawn(stream(
            conn.clone(),
            id,
            index,
            dead.clone(),
            state.clone(),
            send,
            recv,
        ));
    }
}

async fn stream(
    conn: Connection,
    id: EndpointId,
    index: usize,
    dead: Arc<AtomicBool>,
    state: Arc<State>,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    let Ok(stream_kind) = recv.read_u8().await else {
        return;
    };
    let Ok(bytes) = read_frame_bytes(&mut recv).await else {
        return;
    };
    if stream_kind == bi::RESOURCE {
        use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
        let request: ResourceRequest = decode(&bytes).unwrap();
        if let ResourceRequest::Media { request: read, .. } = &request
            && state.ended.lock().contains(read.handle.as_str())
        {
            state.expired_reads.lock().push(arrived());
            let expired = ResourceResponse::Error {
                error: Error::PlaybackExpired,
            };
            if write_frame(&mut send, &expired).await.is_ok() {
                let _ = send.finish();
            }
            let _ = send.stopped().await;
            return;
        }
        if let ResourceRequest::Media { revision, .. } = &request {
            state.media_reads.fetch_add(1, Ordering::SeqCst);
            let current = if state.move_on_read.load(Ordering::SeqCst) {
                state.revision.fetch_add(1, Ordering::SeqCst) + 1
            } else {
                state.revision.load(Ordering::SeqCst)
            };
            if *revision != current {
                let conflict = ResourceResponse::Error {
                    error: Error::RevisionConflict { revision: current },
                };
                if write_frame(&mut send, &conflict).await.is_ok() {
                    let _ = send.finish();
                }
                let _ = send.stopped().await;
                return;
            }
        }
        let (length, bytes) = state.body.lock().clone();
        let metadata = match request {
            ResourceRequest::Media { revision, .. } => ResourceMetadata::Media {
                size: length,
                complete: true,
                epoch: 0,
                revision,
            },
            ResourceRequest::Artwork { .. } => ResourceMetadata::Artwork {
                content_type: "image/png".into(),
                etag: "stub".into(),
                faces: None,
            },
            _ => panic!("unexpected resource"),
        };
        let sent = write_frame(&mut send, &ResourceResponse::Ready { length, metadata }).await;
        let trickle = *state.trickle.lock();
        let written = match (sent, trickle) {
            (Err(_), _) => false,
            (Ok(_), None) => send.write_all(&bytes).await.is_ok(),
            (Ok(_), Some((piece, every))) => {
                let mut ok = true;
                for (i, part) in bytes.chunks(piece.max(1)).enumerate() {
                    if i > 0 {
                        tokio::time::sleep(every).await;
                    }
                    if send.write_all(part).await.is_err() {
                        ok = false;
                        break;
                    }
                }
                ok
            }
        };
        if written {
            let _ = send.finish();
        }
        let _ = send.stopped().await;
        return;
    }
    assert_eq!(stream_kind, bi::RPC);
    let wire: spoolframe_protocol::rpc::RpcRequest = decode(&bytes).unwrap();
    let kind = request_type(&spoolframe_protocol::codec::encode(&wire.envelope).unwrap())
        .unwrap_or_default();
    state.requests.lock().push((index, kind.clone()));
    state
        .invocations
        .lock()
        .push((kind.clone(), arrived(), wire.clone()));
    if kind == "await_device_sign_in" {
        let operation = wire.operation.as_ref().map(|o| o.id.clone());
        let decided = {
            let mut decided = state.decided_for.lock();
            if decided.is_none() {
                // The first wait decides it, and makes its one session.
                *decided = operation.clone();
                state.device_sessions.fetch_add(1, Ordering::SeqCst);
            }
            decided.clone()
        };
        let lost = state
            .lost_answers
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if lost {
            conn.close(0u32.into(), b"cut");
            return;
        }
        let reply = if decided == operation {
            Response::Ok(Reply::LoggedIn {
                session: SessionId::from("stub-session"),
                remembered: false,
                password_change_required: false,
                already_granted: false,
            })
        } else {
            Response::Err(Error::DeviceSignInExpired)
        };
        let response = spoolframe_protocol::rpc::RpcResponse {
            server: spoolframe_protocol::rpc::ServerInstance {
                id: spoolframe_protocol::InstanceId::from(id.to_string()),
                time_ms: 1_000_000,
            },
            reply: reply.into(),
        };
        if spoolframe_protocol::codec::write_reply(&mut send, &response)
            .await
            .is_ok()
        {
            let _ = send.finish();
        }
        let _ = send.stopped().await;
        return;
    }
    if kind == "logout" && state.sign_out_on_logout.load(Ordering::SeqCst) {
        conn.close(spoolframe_protocol::close::SIGNED_OUT.into(), b"signed out");
        return;
    }
    let silent = dead.load(Ordering::SeqCst)
        || state.frozen.load(Ordering::SeqCst)
        || state.stalled.lock().contains(&kind);
    if silent {
        // The stream stays open and unanswered for as long as the
        // connection lasts, until the client stops it, or until a
        // stalled request is released.
        let released = state.released.notified();
        tokio::select! {
            _ = conn.closed() => return,
            stopped = send.stopped() => {
                if stopped.is_ok() {
                    state.stopped.lock().push(kind);
                }
                return;
            }
            _ = released => {}
        }
    }
    // Before the reply, as the server opens the events stream in Hello.
    match kind.as_str() {
        "hello" => {
            if let Ok(mut events) = conn.open_uni().await
                && events.write_u8(uni::EVENTS).await.is_ok()
            {
                state
                    .events
                    .lock()
                    .insert(index, Arc::new(tokio::sync::Mutex::new(events)));
                if state.signed_in.load(Ordering::SeqCst) {
                    push(&state, index).await;
                }
            }
        }
        "login_password" => {
            state.signed_in.store(true, Ordering::SeqCst);
            push(&state, index).await;
        }
        _ => {}
    }
    let response = spoolframe_protocol::rpc::RpcResponse {
        server: spoolframe_protocol::rpc::ServerInstance {
            id: spoolframe_protocol::InstanceId::from(id.to_string()),
            time_ms: 1_000_000,
        },
        reply: if state.refused.lock().contains(&kind) {
            Response::Err(Error::Internal)
        } else {
            answer(id, &state, wire.envelope)
        }
        .into(),
    };
    // A server id a test set that is not one goes out as the text it is,
    // as does a key a test set.
    let unreadable = (kind == "hello")
        .then(|| state.server_id.lock().clone())
        .flatten()
        .filter(|id| id.parse::<spoolframe_protocol::ServerId>().is_err());
    let endpoint = (kind == "hello")
        .then(|| state.endpoint_text.lock().clone())
        .flatten();
    let written = if unreadable.is_some() || endpoint.is_some() {
        let mut value = ciborium::Value::serialized(&response).expect("a reply encodes");
        if let Some(id) = unreadable {
            set_text(&mut value, "server_id", &id);
        }
        if let Some(text) = endpoint {
            set_text(&mut value, "endpoint_id", &text);
        }
        spoolframe_protocol::codec::write_reply(&mut send, &value).await
    } else {
        spoolframe_protocol::codec::write_reply(&mut send, &response).await
    };
    if written.is_ok() {
        let _ = send.finish();
    }
    // Keep the stream until the client has read it.
    let _ = send.stopped().await;
}

/// Push the `ServerAddresses` event on connection `index`'s events stream.
async fn push(state: &State, index: usize) {
    let Some(events) = state.events.lock().get(&index).cloned() else {
        return;
    };
    let event = Event::ServerAddresses {
        addrs: state.told.lock().clone(),
        relays: state.relays.lock().clone(),
        lookup: None,
    };
    let _ = write_frame(&mut *events.lock().await, &event).await;
}

/// The server id a stub with key `id` says unless a test set another:
/// made from its key, so two stubs are two servers (PX-14).
pub fn server_id_for(id: EndpointId) -> String {
    spoolframe_protocol::ServerId::from_bytes(
        id.as_bytes()[..10].try_into().expect("a key is 32 bytes"),
    )
    .to_string()
}

/// `value` with every field `name` in it set to the text `text`.
fn set_text(value: &mut ciborium::Value, name: &str, text: &str) {
    match value {
        ciborium::Value::Map(entries) => {
            for (key, field) in entries {
                if key.as_text() == Some(name) {
                    *field = ciborium::Value::Text(text.to_owned());
                } else {
                    set_text(field, name, text);
                }
            }
        }
        ciborium::Value::Array(values) => values.iter_mut().for_each(|v| set_text(v, name, text)),
        _ => {}
    }
}

/// The server id a stub with key `id` says.
fn server_id_of(id: EndpointId, state: &State) -> String {
    state
        .server_id
        .lock()
        .clone()
        .unwrap_or_else(|| server_id_for(id))
}

/// A stub's answer to a federation request when it is paired with no one.
fn not_paired() -> Response {
    Response::Err(Error::NotFound {
        what: "a paired server".into(),
    })
}

fn answer(
    id: EndpointId,
    state: &State,
    envelope: spoolframe_protocol::RequestEnvelope,
) -> Response {
    let web_url = state.web_url.lock().clone();
    // Alice's session is "stub-session"; anyone else's names them, so two
    // profiles on one device are two sessions.
    let username = envelope
        .session
        .as_ref()
        .and_then(|s| s.expose().strip_prefix("stub-session-"))
        .unwrap_or("alice")
        .to_owned();
    let server_id = server_id_of(id, state);
    let reply = match envelope.request {
        // What the server answers a Hello of another revision.
        Request::Hello(_) if state.refuse_hellos.load(Ordering::SeqCst) => {
            return Response::Err(Error::Unsupported {
                request: "client protocol 15; this server speaks 1: this server needs a newer app"
                    .into(),
            });
        }
        Request::Hello(hello) => Reply::ServerInfo(ServerInfo {
            name: "Stub".into(),
            endpoint_id: EndpointKey::from_bytes(*id.as_bytes()),
            // One that is not a server id is written over it, as text
            // (`set_server_id`).
            server_id: server_id
                .parse()
                .unwrap_or_else(|_| ServerId::from_bytes([0; 10])),
            protocol_version: state.protocol.lock().unwrap_or(PROTOCOL_VERSION),
            server_version: "0".into(),
            auth_methods: vec![AuthMethod::Password],
            web_url,
            // Federation, the one experimental feature a stub has.
            experimental: hello
                .experimental
                .iter()
                .filter(|name| *name == spoolframe_protocol::experimental::FEDERATION)
                .cloned()
                .collect(),
            features: hello.features & *state.features.lock(),
            invite_only: !state.open_sign_up.load(Ordering::SeqCst),
        }),
        Request::BeginDeviceSignIn { .. } => Reply::DeviceSignInStarted {
            request: "stub-request".into(),
            code: "BCDFGHJK".into(),
            expires_in_ms: 60_000,
            web_url,
        },
        Request::Ping => Reply::Pong,
        Request::PlaybackRevision { .. } => Reply::PlaybackRevision {
            revision: state.revision.load(Ordering::SeqCst),
        },
        // "one-time" stands for a password an admin reset to.
        Request::LoginPassword(login) => Reply::LoggedIn {
            session: SessionId::from(if login.username == "alice" {
                "stub-session".into()
            } else {
                format!("stub-session-{}", login.username)
            }),
            remembered: false,
            password_change_required: login.password == "one-time",
            already_granted: false,
        },
        Request::ChangePassword(_) => Reply::Done,
        Request::LeaveServer if state.last_admin.load(Ordering::SeqCst) => {
            return Response::Err(Error::LastAdmin);
        }
        Request::LeaveServer => Reply::Done,
        Request::WhoAmI => Reply::WhoAmI(spoolframe_protocol::WhoAmIReply {
            user: UserSummary {
                user_id: format!("local:{username}").into(),
                display_name: username.clone(),
                username,
                role: Role::Consumer,
                locked: false,
                pin: None,
                portable: Vec::new(),
            },
            can_leave: !state.last_admin.load(Ordering::SeqCst),
        }),
        Request::Libraries => Reply::Libraries {
            libraries: Vec::new(),
        },
        Request::LookupDeviceSignIn { .. } => Reply::DeviceSignInRequest(DeviceSignInRequest {
            device_name: Some("Living room TV".into()),
            client_name: "spoolframe-tvos".into(),
            platform: spoolframe_types::Platform::Tvos,
            requested_at: spoolframe_types::serde_time::unix_seconds::from_wire(0),
            remember: false,
            requested_from: None,
        }),
        Request::ApproveDeviceSignIn { .. } => Reply::Done,
        Request::Search(_) => Reply::Search(spoolframe_protocol::SearchResults::default()),
        Request::Home => Reply::Home(spoolframe_protocol::HomeScreen::default()),
        // The Scope part, for a request in a scope only.
        Request::ItemFilterValues { scope, .. } => Reply::ItemFilterValues {
            values: spoolframe_types::ItemFilterValues {
                filters: scope
                    .map(|_| vec![spoolframe_types::FilterPart::Scope])
                    .unwrap_or_default(),
                ..Default::default()
            },
        },
        // A meta library whose Kids source, on Cabin, is offline.
        Request::Items { .. } => Reply::Items {
            items: Vec::new(),
            total: 0,
            unavailable: Vec::new(),
            unavailable_sources: vec![spoolframe_types::LibrarySource {
                id: "plex:cabin:2".parse().unwrap(),
                title: "Kids".into(),
                server: "Cabin".into(),
            }],
        },
        Request::SetPinRequired { .. } if state.refuse_pin_required.load(Ordering::SeqCst) => {
            return Response::Err(Error::InvalidInput {
                message: "not on this server".into(),
            });
        }
        Request::SetPinRequired { .. } => Reply::Done,
        // A direct play of 1000 bytes, held until stopped or forgotten.
        Request::StartPlayback { .. } => {
            let mut playbacks = state.playbacks.lock();
            playbacks.1 += 1;
            // Numbered across stubs: a restarted stub's first is new.
            static HANDLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = HANDLES.fetch_add(1, Ordering::SeqCst);
            let handle = format!("stub-playback-{n}");
            playbacks.0.insert(handle.clone());
            Reply::PlaybackStarted {
                handle: spoolframe_protocol::PlaybackHandle::from(handle),
                plan: spoolframe_protocol::PlaybackPlan::Direct {
                    container: spoolframe_types::Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: None,
                    source_codec: None,
                },
                size: state.playback_size.lock().unwrap_or(1000),
                chosen: None,
                epoch: 0,
                markers: Default::default(),
                duration: None,
                wan: None,
                seen_path: None,
            }
        }
        Request::RemoteHints { .. } => match state.paired.lock().clone() {
            Some(hints) => Reply::RemoteHints(hints),
            None => return not_paired(),
        },
        Request::RemoteGrant { id, .. } => match state.paired.lock().as_ref() {
            Some(hints) => Reply::RemoteGranted({
                state.grants.fetch_add(1, Ordering::SeqCst);
                spoolframe_protocol::federation::RemoteGranted {
                    token: String::from("stub-play-token").into(),
                    item: id,
                    endpoint_id: hints.endpoint_id,
                    expires_at: 0,
                    download: None,
                }
            }),
            None => return not_paired(),
        },
        Request::RedeemPlayToken(_) => {
            Reply::PlayTokenRedeemed(spoolframe_protocol::federation::PlayTokenRedeemed {
                session: SessionId::from("stub-paired-session"),
                item: "plex:movie:1".parse().expect("an item id"),
                scope: spoolframe_protocol::federation::TokenScope::Play,
            })
        }
        Request::PlaybackProgressSequence { .. } => Reply::PlaybackProgressSequence { sequence: 0 },
        Request::UpdatePlaybackProgress { handle, .. } => {
            if !state.playbacks.lock().0.contains(handle.as_str()) {
                return Response::Err(Error::PlaybackExpired);
            }
            Reply::Done
        }
        Request::StopPlayback { handle } => {
            state.playbacks.lock().0.remove(handle.as_str());
            Reply::Done
        }
        // A paired server's item's progress, and a position saved with no
        // playback, both taken as given.
        Request::UpdateWatchProgress { .. } | Request::SavePosition { .. } => Reply::Done,
        _ => {
            return Response::Err(Error::Unsupported {
                request: "not in the stub".into(),
            });
        }
    };
    Response::Ok(reply)
}

/// Another socket on the machine holds the IPv4 port of the number the
/// stub's IPv6 socket had, as another test's endpoint may: the stub still
/// stops, as nothing of its own is left.
#[tokio::test]
async fn a_stub_stops_while_another_socket_holds_its_ipv6_port_on_ipv4() {
    let (stub, _other) = loop {
        let stub = Stub::start().await;
        let v6 = stub
            .bound()
            .into_iter()
            .find(SocketAddr::is_ipv6)
            .expect("bound on IPv6");
        // Taken already when the stub's own IPv4 socket has that number.
        if let Ok(other) = std::net::UdpSocket::bind(("0.0.0.0", v6.port())) {
            break (stub, other);
        }
        stub.stop().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), stub.stop())
        .await
        .expect("stopped");
}
