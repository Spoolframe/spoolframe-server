//! Keeping one server connected.
//!
//! A link holds a server's current connection and its state. Once
//! connected, a supervisor task watches the connection; when it is lost,
//! or the server says it is shutting down, it dials the pinned key again
//! with backoff. After a shutdown notice the state says the server is
//! restarting ([`ConnectionState::ServerRestarting`]), not only that the
//! connection was lost. Sessions live on the server and are bound to this
//! device's key, not to a connection, so they keep working afterwards.
//!
//! A connection can also die without closing: the app was suspended and
//! the server's side of it is gone, but QUIC here has not noticed yet. A
//! request that gets no answer, and then no `Pong`, drops it
//! ([`Link::drop_dead`]): it is closed, and the supervisor dials again.
//!
//! The server may also close a connection for a reason it gives
//! ([`spoolframe_protocol::close`]). Signed out, the device has no session
//! there: they are ended here, and nothing dials again until a call needs
//! it. Refused as the server is full, the supervisor stops too, and so it
//! does when a dial fails in a way dialling again cannot fix: the server
//! speaks another protocol revision, or is not the server pinned. The
//! state watch says why ([`StateWatch::stopped`]).
//!
//! Any other failed dial is tried again after [`FIRST_RETRY`], doubling
//! up to [`MAX_RETRY`], each wait moved by up to [`JITTER`] either way.

use crate::link_meter::LinkMeter;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tracing::Instrument as _;

use iroh::EndpointId;
use iroh::endpoint::RecvStream;
use iroh::endpoint::{Connection, ConnectionError};
use spoolframe_protocol::codec::read_frame;
use spoolframe_protocol::downloads::Followed;
use spoolframe_protocol::streams::uni;
use spoolframe_protocol::{Event, ServerInfo, SessionId};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::client::{Client, DialHints, Inner};
use crate::connection::{ServerConnection, closed_by_server, replaced};
use crate::error::SdkError;

/// The first wait after a connection is lost: a blip is dialled again at
/// once.
const FIRST_RETRY: Duration = Duration::from_millis(250);
/// The longest wait between two dials, before [`JITTER`]. A server that
/// stays unreachable is tried every few minutes, not every few seconds:
/// a phone left with an app open is not to dial all night.
const MAX_RETRY: Duration = Duration::from_secs(5 * 60);
/// How far each wait is moved at random, either way, as a share of it:
/// devices that lost a server together do not all dial it in step.
const JITTER: f64 = 0.2;
/// The longest a call fails at once after a first dial failed
/// ([`Link::held_back`]). Shorter than [`MAX_RETRY`]: nothing dials such a
/// server in the background, so only a call finds it back.
const FIRST_DIAL_HOLD_MAX: Duration = Duration::from_secs(30);
/// How long after a server's shutdown notice its redials are shown as
/// [`ConnectionState::ServerRestarting`]: about when the waits between
/// them reach [`MAX_RETRY`] (250 ms doubled 11 times, some 8.5 minutes).
/// Measured in time, not dials: a call that hurries a redial does not cut
/// it short.
const RESTARTING_FOR: Duration = Duration::from_secs(510);
/// How long a call waits for a reconnect before it fails.
pub(crate) const CALL_WAIT: Duration = Duration::from_secs(10);
/// How much longer than its `Ping` a call waits for a [`Link::check`]:
/// the check drops a dead connection only after the ping's time limit.
const CHECK_MARGIN: Duration = Duration::from_millis(500);

/// Where a server's connection stands, for the app to show.
///
/// `#[non_exhaustive]`: a later SDK may say more, so a `match` on it in
/// Rust needs a `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[non_exhaustive]
pub enum ConnectionState {
    /// Not connected, and not trying to be.
    Disconnected,
    /// The first dial.
    Connecting,
    Connected,
    /// The connection was lost; dialling again, `attempt` from 1.
    Reconnecting {
        attempt: u32,
    },
    /// The server said it is shutting down, as it does when it stops or
    /// restarts, and its connection went; dialling again, with `attempt`
    /// from 1. Show "Server is restarting…" here, not an error. It is
    /// `Connected` once the server is back, as after `Reconnecting`.
    /// Should the server stay away for about 8.5 minutes (when the SDK
    /// waits five minutes between dials, as for any server that stays
    /// unreachable), it is `Reconnecting` from then on; should a dial fail
    /// in a way dialling again cannot fix, `Disconnected`
    /// ([`StateWatch::stopped`]).
    ServerRestarting {
        attempt: u32,
    },
}

/// The way packets go to a server now, for a player's diagnostics.
///
/// Iroh says whether its selected path is a relay or an IP address, not
/// how an IP path came about, so a hole punched through NAT and an open
/// port look the same. What the address is does tell the local network
/// apart: `Lan` is a private, link-local or loopback address, as this
/// device sees it. It is not what the server counted: the server also goes
/// by `network.lan_prefixes` and `network.wan_prefixes`, which a device
/// can't see, so a WireGuard peer it counts off the LAN is `Lan` here. To
/// show what the server counted, use [`crate::Playback::wan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum ConnectionPath {
    /// Straight to the server at a private address, as this device sees
    /// it: on the local network, or on a VPN.
    Lan { addr: SocketAddr },
    /// Straight to a public address, across the internet: through an open
    /// port or a hole punched in NAT.
    Direct { addr: SocketAddr },
    /// Through a relay server: one the server told this device of, with
    /// [`crate::ClientOptions::relays`] on.
    Relay,
    /// Not connected now, or no path selected yet.
    Unknown,
}

impl ConnectionPath {
    /// The path to `addr`, an IP path's remote address.
    pub(crate) fn of_ip(addr: SocketAddr) -> Self {
        if is_local(addr.ip()) {
            Self::Lan { addr }
        } else {
            Self::Direct { addr }
        }
    }
}

/// An address that is only reachable on this network.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        },
    }
}

/// A link's state, why the SDK stopped dialling, and how many times the
/// server signed this device out, sent together so a watcher never sees
/// one without the others: a sign-out and the stop it causes are one
/// change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) state: ConnectionState,
    /// Set only with [`ConnectionState::Disconnected`].
    pub(crate) stopped: Option<SdkError>,
    pub(crate) sign_outs: u64,
    /// How many connections were opened: one more than before is a new
    /// one, in place of a connection lost ([`StateWatch::connected_after`]).
    pub(crate) connects: u64,
}

/// Changes of one server's [`ConnectionState`].
#[derive(Debug, Clone)]
pub struct StateWatch(watch::Receiver<Status>);

impl StateWatch {
    pub fn current(&self) -> ConnectionState {
        self.0.borrow().state
    }

    /// The next state; `None` once the client is gone.
    pub async fn changed(&mut self) -> Option<ConnectionState> {
        self.0.changed().await.ok()?;
        Some(self.0.borrow_and_update().state)
    }

    /// Why the SDK stopped dialling this server by itself, while it is
    /// [`ConnectionState::Disconnected`] for that reason; `None` in every
    /// other state, and after [`crate::Client::forget`] or
    /// [`crate::Client::close`]. Read it when [`StateWatch::changed`]
    /// gives `Disconnected`, and show it in place of "Reconnecting…":
    ///
    /// - [`SdkError::UpdateRequired`]: the app and the server speak
    ///   different protocol revisions;
    /// - [`SdkError::IdentityChanged`], [`SdkError::ServerIdChanged`] or
    ///   [`SdkError::WrongServer`]: the server is not the one pinned;
    /// - [`SdkError::SignInRequired`]: the server signed this device out
    ///   ([`crate::Client::signed_out`]);
    /// - [`SdkError::ServerFull`]: the server holds no more devices that
    ///   are not signed in;
    /// - [`SdkError::ConnectionReplaced`]: this device's identity
    ///   connected to the server again from elsewhere;
    /// - [`SdkError::UnknownServer`]: the server is no longer known.
    ///
    /// None of these goes away by dialling again, so the SDK does not. The
    /// next call dials once, and fails the same way until the cause is
    /// fixed. Every other failure (the server is unreachable, it did not
    /// answer in time) is dialled again with backoff, as
    /// [`ConnectionState::Reconnecting`] or
    /// [`ConnectionState::ServerRestarting`].
    pub fn stopped(&self) -> Option<SdkError> {
        self.0.borrow().stopped.clone()
    }

    /// How many connections the link has opened so far.
    pub(crate) fn connects(&self) -> u64 {
        self.0.borrow().connects
    }

    /// Returns once the link is connected on a connection opened after
    /// the `seen`th, with how many it opened by then: the connection was
    /// lost and another one opened, however quickly. `None` once the
    /// client is gone.
    pub(crate) async fn connected_after(&mut self, seen: u64) -> Option<u64> {
        let status = self
            .0
            .wait_for(|s| s.state == ConnectionState::Connected && s.connects > seen)
            .await
            .ok()?;
        Some(status.connects)
    }

    /// The whole status this watches, sign-outs too.
    pub(crate) fn into_status(self) -> watch::Receiver<Status> {
        self.0
    }
}

/// Each time a server signs this device out: it closed the connection
/// because the device's last session there ended ([`crate::Client::signed_out`]).
#[derive(Debug, Clone)]
pub struct SignOutWatch {
    status: watch::Receiver<Status>,
    /// The sign-outs counted when last told.
    told: u64,
}

impl SignOutWatch {
    /// Returns at the next sign-out; `None` once the client is gone. A
    /// sign-out since the last call returns at once, so none goes unseen
    /// between two calls, or before the client went; several are told as
    /// one.
    pub async fn next(&mut self) -> Option<()> {
        loop {
            let sign_outs = self.status.borrow_and_update().sign_outs;
            if sign_outs != self.told {
                self.told = sign_outs;
                return Some(());
            }
            self.status.changed().await.ok()?;
        }
    }
}

pub(crate) struct Link {
    id: EndpointId,
    state: watch::Sender<Status>,
    /// The sessions a sign-out ended: a call in one is
    /// [`SdkError::SignInRequired`] without a dial.
    ended: Mutex<HashSet<String>>,
    current: Mutex<Option<Arc<ServerConnection>>>,
    /// What the latest connection's Hello said, kept while it reconnects.
    info: Mutex<Option<ServerInfo>>,
    /// One first dial at a time.
    dialing: tokio::sync::Mutex<()>,
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Cuts the supervisor's wait between dials short ([`Link::hurry`]).
    hurry: tokio::sync::Notify,
    /// The first dials that failed in a row with no supervisor yet, and
    /// how long calls wait before the next ([`Link::held_back`]).
    first_dials: Mutex<Option<Failed>>,
    /// One more on each [`Link::dial_now`]: a first dial that failed
    /// under an older count holds no call back, even one that was on the
    /// way as the app asked.
    wakes: AtomicU64,
    /// [`Link::close`]d: the client dropped it (the server was forgotten,
    /// or its relays changed). A dial on the way when it closed keeps
    /// nothing, and no supervisor starts or goes on. A watch, so the
    /// supervisor's waits end on it ([`Link::closing`]): it stops between
    /// steps, never inside one, so a write to storage it began is
    /// finished.
    closed: watch::Sender<bool>,
    /// How fast media comes from the server, across connections.
    meter: Arc<LinkMeter>,
    /// How many [`Link::check`]s of the open connection are under way.
    checks: watch::Sender<u32>,
}

/// A check of a link's open connection, from [`Link::check`]: calls wait
/// until it is dropped. A drop guard, so a cancelled `resume` does not
/// leave calls waiting.
pub(crate) struct Check(Arc<Link>);

impl Drop for Check {
    fn drop(&mut self) {
        self.0.checks.send_modify(|n| *n -= 1);
    }
}

impl Link {
    pub fn new(id: EndpointId) -> Arc<Self> {
        Arc::new(Self {
            id,
            state: watch::Sender::new(Status {
                state: ConnectionState::Disconnected,
                stopped: None,
                sign_outs: 0,
                connects: 0,
            }),
            ended: Mutex::default(),
            current: Mutex::default(),
            info: Mutex::default(),
            dialing: tokio::sync::Mutex::default(),
            supervisor: Mutex::default(),
            hurry: tokio::sync::Notify::new(),
            first_dials: Mutex::default(),
            wakes: AtomicU64::new(0),
            closed: watch::Sender::new(false),
            meter: Arc::default(),
            checks: watch::Sender::new(0),
        })
    }

    /// How fast media comes from the server.
    pub fn meter(&self) -> Arc<LinkMeter> {
        self.meter.clone()
    }

    pub fn id(&self) -> EndpointId {
        self.id
    }

    pub fn watch(&self) -> StateWatch {
        StateWatch(self.state.subscribe())
    }

    pub fn sign_outs(&self) -> SignOutWatch {
        let status = self.state.subscribe();
        let told = status.borrow().sign_outs;
        SignOutWatch { status, told }
    }

    /// Whether the server signed this device out of `session`.
    pub fn has_ended(&self, session: &SessionId) -> bool {
        self.ended.lock().contains(session.expose())
    }

    /// The server signed this device out of `sessions`.
    pub fn end(&self, sessions: impl IntoIterator<Item = String>) {
        self.ended.lock().extend(sessions);
    }

    /// The path of the connection now; `Unknown` without one.
    pub fn path(&self) -> ConnectionPath {
        self.open()
            .map_or(ConnectionPath::Unknown, |conn| conn.path())
    }

    /// The connection, if it is open. Never dials.
    pub fn open(&self) -> Option<Arc<ServerConnection>> {
        self.current
            .lock()
            .clone()
            .filter(|c| c.conn.close_reason().is_none())
    }

    /// What the server said in the latest connection's Hello; `None`
    /// before the first.
    pub fn info(&self) -> Option<ServerInfo> {
        self.info.lock().clone()
    }

    /// Whether the latest Hello listed `feature`, without copying the
    /// rest of it; `None` before the first.
    pub(crate) fn has_feature(&self, feature: spoolframe_protocol::Feature) -> Option<bool> {
        self.info
            .lock()
            .as_ref()
            .map(|info| info.features.contains(feature))
    }

    fn set(&self, conn: Option<Arc<ServerConnection>>, state: ConnectionState) {
        let opened = conn.is_some();
        if let Some(conn) = &conn {
            *self.info.lock() = Some(conn.info.clone());
        }
        *self.current.lock() = conn;
        self.state.send_modify(|s| {
            s.state = state;
            s.stopped = None;
            s.connects += u64::from(opened);
        });
    }

    /// As a new connection opened, for a test with no server.
    #[cfg(test)]
    pub(crate) fn connected_anew(&self) {
        self.state.send_modify(|s| {
            s.state = ConnectionState::Connected;
            s.stopped = None;
            s.connects += 1;
        });
    }

    /// Say `state`, with no reason to have stopped.
    pub(crate) fn show(&self, state: ConnectionState) {
        self.state.send_modify(|s| {
            s.state = state;
            s.stopped = None;
        });
    }

    /// Stop with no connection: `Disconnected`, because of `reason`.
    pub(crate) fn stop(&self, reason: SdkError) {
        *self.current.lock() = None;
        self.state.send_modify(|s| {
            s.state = ConnectionState::Disconnected;
            s.stopped = Some(reason);
        });
    }

    /// The server signed this device out: [`Link::stop`] for
    /// [`SdkError::SignInRequired`] and a sign-out counted, in one change.
    pub(crate) fn sign_out(&self) {
        *self.current.lock() = None;
        self.state.send_modify(|s| {
            s.state = ConnectionState::Disconnected;
            s.stopped = Some(SdkError::SignInRequired);
            s.sign_outs += 1;
        });
    }

    /// The open connection: as it is, after the supervisor's reconnect, or
    /// from a first dial made here.
    ///
    /// Its span says which (`path`: `open`, `reconnected`, `dialed`) and
    /// holds the waits: for a resume's check, the supervisor, another
    /// call's dial, and this one's.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.connection",
        skip_all,
        fields(path = tracing::field::Empty)
    )]
    pub async fn connection(
        self: &Arc<Self>,
        client: &Client,
    ) -> Result<Arc<ServerConnection>, SdkError> {
        // The app comes back and sends a request as it calls `resume`:
        // the connection may look open and be dead. Wait for the check,
        // not the request's whole time limit on a dead connection.
        let limit = client.inner.timeouts.ping + CHECK_MARGIN;
        let _ = tokio::time::timeout(limit, self.checks.subscribe().wait_for(|n| *n == 0))
            .instrument(tracing::trace_span!(target: "spoolframe_perf", "sdk.check_wait"))
            .await;
        let path = |path: &'static str| {
            tracing::Span::current().record("path", path);
        };
        if let Some(conn) = self.open() {
            path("open");
            return Ok(conn);
        }
        if self.supervised() {
            // A call waits CALL_WAIT; the supervisor's wait may be minutes.
            self.hurry();
            if let Some(conn) = self
                .reconnected()
                .instrument(tracing::trace_span!(target: "spoolframe_perf", "sdk.reconnect_wait"))
                .await?
            {
                path("reconnected");
                return Ok(conn);
            }
        }
        let _dialing = self
            .dialing
            .lock()
            .instrument(tracing::trace_span!(target: "spoolframe_perf", "sdk.dial_lock"))
            .await;
        if let Some(conn) = self.open() {
            path("open");
            return Ok(conn);
        }
        if self.is_closed() {
            return Err(self.closed_error());
        }
        // Taken before the dial: an address heard or given while it is on
        // the way, or the app's `resume`, is not held back by its failure.
        let asked = Asked {
            wake: self.wakes.load(Ordering::Acquire),
            hints: client.dial_hints(self.id),
        };
        if let Some(error) = self.held_back(&asked) {
            path("held_back");
            return Err(error);
        }
        self.show(ConnectionState::Connecting);
        path("dialed");
        match client
            .dial(self.id)
            .instrument(tracing::trace_span!(target: "spoolframe_perf", "sdk.dial"))
            .await
        {
            Ok(conn) => {
                let conn = Arc::new(conn);
                // Checked under the supervisor's lock, which `close` takes
                // after it sets `closed`: either this sees it closed, or
                // `close` finds the supervisor and the connection set.
                let mut supervisor = self.supervisor.lock();
                if self.is_closed() {
                    drop(supervisor);
                    conn.conn.close(0u32.into(), b"closed");
                    return Err(self.closed_error());
                }
                self.first_dials.lock().take();
                self.set(Some(conn.clone()), ConnectionState::Connected);
                // A link that replaced one (new addresses, relays) dials
                // here, not in the supervisor: what the cache kept of the
                // server through the old one is caught up all the same,
                // by the supervisor, once it hears the server's events.
                *supervisor = Some(tokio::spawn(supervise(
                    self.clone(),
                    Arc::downgrade(&client.inner),
                    conn.clone(),
                )));
                Ok(conn)
            }
            Err(e) if gives_up(&e) => {
                self.first_dials.lock().take();
                self.stop(e.clone());
                Err(e)
            }
            Err(e) if e.is_transport() => {
                self.first_dial_failed(e.clone(), asked);
                self.show(ConnectionState::Disconnected);
                Err(e)
            }
            // Not the network (storage, the protocol): the next call
            // tries again at once, as before.
            Err(e) => {
                self.first_dials.lock().take();
                self.show(ConnectionState::Disconnected);
                Err(e)
            }
        }
    }

    /// A first dial `asked` so failed with `error`, one of the network's:
    /// the next waits as the supervisor's do ([`Backoff`]), from now, for
    /// at most [`FIRST_DIAL_HOLD_MAX`].
    fn first_dial_failed(&self, error: SdkError, asked: Asked) {
        let mut failed = self.first_dials.lock();
        let mut backoff = failed.take().map(|f| f.backoff).unwrap_or_default();
        let until = tokio::time::Instant::now() + backoff.next_wait().min(FIRST_DIAL_HOLD_MAX);
        *failed = Some(Failed {
            backoff,
            until,
            error,
            asked,
        });
    }

    /// The error of the first dial that failed last, while the wait after
    /// it lasts: a call then fails at once with it, rather than dial a
    /// server that was just found down. `None` once the wait is over, the
    /// app asked for the server since ([`Link::dial_now`]), or the server
    /// is dialled differently now than then (`asked`: an address heard on
    /// the LAN, given, or an invite's).
    fn held_back(&self, asked: &Asked) -> Option<SdkError> {
        self.first_dials
            .lock()
            .as_ref()
            .filter(|f| &f.asked == asked && tokio::time::Instant::now() < f.until)
            .map(|f| f.error.clone())
    }

    /// A call, or the app coming back, wants this server now: should the
    /// supervisor be waiting between dials, it dials at once instead of
    /// sleeping out a wait of up to [`MAX_RETRY`]. Should it be dialling,
    /// it dials again at once if that one fails.
    pub(crate) fn hurry(&self) {
        self.dial_now();
        self.hurry.notify_one();
    }

    /// The app wants this server now: a call dials at once, though a
    /// first dial failed a moment ago, or fails while this is asked
    /// ([`Link::held_back`]). The waits after a failure still grow: a
    /// server down stays down.
    pub(crate) fn dial_now(&self) {
        self.wakes.fetch_add(1, Ordering::AcqRel);
    }

    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Returns once the link is [`Link::close`]d; at once if it is.
    async fn closing(&self) {
        // The sender is the link's own, so it outlives this wait.
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }

    /// What a dial on a closed link gives: the client no longer keeps
    /// this server.
    fn closed_error(&self) -> SdkError {
        SdkError::UnknownServer(self.id.to_string())
    }

    /// Whether a supervisor other than the task asking runs: the one of
    /// the dial that made the current connection.
    fn supervised_elsewhere(&self) -> bool {
        let me = tokio::task::try_id();
        self.supervisor
            .lock()
            .as_ref()
            .is_some_and(|t| !t.is_finished() && Some(t.id()) != me)
    }

    pub(crate) fn supervised(&self) -> bool {
        self.supervisor
            .lock()
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// Wait up to [`CALL_WAIT`] for the supervisor to reconnect. The
    /// state may still say `Connected` of a connection just closed, until
    /// the supervisor has seen it go: what counts is an open connection.
    /// `None` when the supervisor stopped instead (the device was signed
    /// out, or the server is full): the caller dials.
    async fn reconnected(&self) -> Result<Option<Arc<ServerConnection>>, SdkError> {
        let deadline = tokio::time::Instant::now() + CALL_WAIT;
        let mut state = self.state.subscribe();
        loop {
            if let Some(conn) = self.open() {
                return Ok(Some(conn));
            }
            if state.borrow_and_update().state == ConnectionState::Disconnected {
                return Ok(None);
            }
            match tokio::time::timeout_at(deadline, state.changed()).await {
                Ok(Ok(())) => {}
                _ => {
                    return Err(SdkError::Unreachable(format!(
                        "{}: not back within {CALL_WAIT:?}",
                        self.id
                    )));
                }
            }
        }
    }

    /// `resume` is checking whether the open connection answers: calls
    /// wait in [`Link::connection`] until the returned guard is dropped.
    pub(crate) fn check(self: &Arc<Self>) -> Check {
        self.checks.send_modify(|n| *n += 1);
        Check(self.clone())
    }

    /// `conn` has stopped answering: close it, so that no call uses it
    /// again and the supervisor dials anew. Nothing changes if it was
    /// already replaced.
    pub fn drop_dead(&self, conn: &Arc<ServerConnection>) {
        tracing::info!(server = %self.id, "the connection stopped answering; dropping it");
        let supervised = self.supervised();
        {
            let mut current = self.current.lock();
            if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
                *current = None;
                self.show(if supervised {
                    ConnectionState::Reconnecting { attempt: 1 }
                } else {
                    ConnectionState::Disconnected
                });
            }
        }
        conn.conn.close(0u32.into(), b"no answer");
    }

    /// Stop: no more reconnects, and the connection closed. For good: a
    /// dial on the way keeps nothing.
    ///
    /// The supervisor is not aborted: aborting it in the middle of
    /// saving what the server told could cut a storage write short. It
    /// sees the link closed at its next wait, which ends on it, and
    /// returns. Every step between two waits ends by itself: a dial
    /// within the client's timeouts, a storage write when the storage is
    /// done. So no abort is kept even as a fallback.
    pub fn close(&self) {
        self.closed.send_replace(true);
        // Detached, not aborted: it stops on its own.
        drop(self.supervisor.lock().take());
        if let Some(conn) = self.current.lock().take() {
            conn.conn.close(0u32.into(), b"closed");
        }
        self.show(ConnectionState::Disconnected);
    }
}

/// Watch `conn`; when it is lost, dial again until connected, and watch
/// that one. Ends when the client is gone or forgets the server.
async fn supervise(link: Arc<Link>, client: Weak<Inner>, mut conn: Arc<ServerConnection>) {
    loop {
        if link.is_closed() {
            return;
        }
        let lost = until_lost(&link, &conn, &client).await;
        if link.is_closed() {
            return;
        }
        let reason = conn.conn.close_reason();
        let current = link.current.lock().clone().filter(|current| {
            !Arc::ptr_eq(current, &conn) && current.conn.close_reason().is_none()
        });
        match after_close(reason.as_ref(), current) {
            AfterClose::Redial => {}
            AfterClose::SignedOut => {
                signed_out(&link, &client).await;
                return;
            }
            AfterClose::Watch(current) => {
                // The supervisor of the dial that made it watches it
                // already: two would hear its events twice, and each
                // dial again once it is lost.
                if link.supervised_elsewhere() {
                    tracing::info!(server = %link.id, "the server closed an older connection");
                    return;
                }
                tracing::info!(
                    server = %link.id,
                    "the server closed an older connection; watching the current one"
                );
                conn = current;
                continue;
            }
            AfterClose::Stop(error) => {
                tracing::info!(server = %link.id, error = %error, "not reconnecting");
                link.stop(error);
                return;
            }
        }
        match lost {
            Lost::Restarting => {
                tracing::info!(server = %link.id, "the server is shutting down; reconnecting");
            }
            Lost::Closed => tracing::info!(server = %link.id, "connection lost; reconnecting"),
        }
        let dialled = redial(&link, lost, || {
            let client = client.upgrade();
            let id = link.id;
            async move { Some((Client { inner: client? }).dial(id).await) }
        })
        .await;
        let Some((dialled, attempt)) = dialled else {
            return;
        };
        conn = Arc::new(dialled);
        if link.is_closed() {
            conn.conn.close(0u32.into(), b"closed");
            return;
        }
        tracing::info!(server = %link.id, attempt, "reconnected");
        link.set(Some(conn.clone()), ConnectionState::Connected);
    }
}

/// What the supervisor does once the connection it watched has closed
/// with `reason`, `current` being the link's connection now if it is
/// another, open one.
#[derive(Debug, PartialEq)]
enum AfterClose<C> {
    /// Lost: dial again.
    Redial,
    /// The server signed the device out ([`signed_out`]).
    SignedOut,
    /// The server closed an older connection: watch the current one.
    Watch(C),
    /// No dial: the connection the device made after this one, from
    /// elsewhere with its key, is the current one there.
    Stop(SdkError),
}

fn after_close<C>(reason: Option<&ConnectionError>, current: Option<C>) -> AfterClose<C> {
    let Some(reason) = reason else {
        return AfterClose::Redial;
    };
    if closed_by_server(reason) == Some(SdkError::SignInRequired) {
        return AfterClose::SignedOut;
    }
    if !replaced(reason) {
        return AfterClose::Redial;
    }
    match current {
        Some(current) => AfterClose::Watch(current),
        None => AfterClose::Stop(SdkError::ConnectionReplaced),
    }
}

/// RFC-007: a server that says what changes in Plex said nothing to a
/// device away from it, so every catalog read kept of it is marked
/// stale, and those a screen shows are read again now. A server without
/// `spoolframe:catalog-changes` is left as before: its reads go stale
/// with age alone.
fn caught_up(client: &Weak<Inner>, id: EndpointId, conn: &ServerConnection) {
    if !conn
        .info
        .features
        .contains(spoolframe_protocol::Feature::CatalogChanges)
    {
        return;
    }
    if let Some(catalog) = client.upgrade().and_then(|inner| inner.catalog.clone()) {
        catalog.reconnected(&id.to_string());
    }
}

/// How a watched connection ended, from [`until_lost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// It closed, or the link did.
    Closed,
    /// The server said it is shutting down: it is about to close it.
    Restarting,
}

/// Dial with `dial` until it connects, waiting longer after each failure
/// ([`Backoff`]): the connection and the attempt it took. `None` when the
/// client is gone (`dial` gives `None`), or when the SDK gave up on an
/// error dialling again would not fix: then the link is `Disconnected`,
/// and says why ([`StateWatch::stopped`]).
///
/// Each attempt is `Reconnecting`; after a server that said it is
/// restarting, `ServerRestarting` for [`RESTARTING_FOR`] from the notice:
/// from then on it is dialled as any server that stays unreachable, and
/// shown as one.
async fn redial<T, Fut>(link: &Link, lost: Lost, mut dial: impl FnMut() -> Fut) -> Option<(T, u32)>
where
    Fut: Future<Output = Option<Result<T, SdkError>>>,
{
    let mut backoff = Backoff::default();
    let mut attempt = 1;
    let since = tokio::time::Instant::now();
    loop {
        if link.is_closed() {
            return None;
        }
        let state = if lost == Lost::Restarting && since.elapsed() < RESTARTING_FOR {
            ConnectionState::ServerRestarting { attempt }
        } else {
            ConnectionState::Reconnecting { attempt }
        };
        link.set(None, state);
        match dial().await? {
            Ok(conn) => return Some((conn, attempt)),
            Err(e) if gives_up(&e) => {
                tracing::info!(server = %link.id, attempt, error = %e, "not reconnecting");
                link.stop(e);
                return None;
            }
            Err(e) => {
                tracing::debug!(server = %link.id, attempt, error = %e, "reconnect failed");
            }
        }
        // A call coming in cuts the wait short: the server may be back,
        // and the call waits only CALL_WAIT.
        tokio::select! {
            () = tokio::time::sleep(backoff.next_wait()) => {}
            () = link.hurry.notified() => {
                tracing::debug!(server = %link.id, attempt, "hurried; dialling now");
            }
            () = link.closing() => return None,
        }
        attempt += 1;
    }
}

/// Whether the supervisor stops on `error` instead of dialling again: the
/// same dial would fail the same way, and only the user, the app or the
/// server's admin can change that.
pub(crate) fn gives_up(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::UnknownServer(_)
            // Let in again only once signed in.
            | SdkError::ServerFull
            | SdkError::UpdateRequired { .. }
            // Not the server pinned: the user decides, never a retry.
            | SdkError::IdentityChanged { .. }
            | SdkError::ServerIdChanged { .. }
            | SdkError::WrongServer { .. }
            | SdkError::SignInRequired
            // The device's newer connection is the current one.
            | SdkError::ConnectionReplaced
    )
}

/// The first dials that failed in a row, for [`Link::held_back`].
#[derive(Debug)]
struct Failed {
    backoff: Backoff,
    /// No call dials before this.
    until: tokio::time::Instant,
    /// What the last one failed with.
    error: SdkError,
    /// How the last one was asked for.
    asked: Asked,
}

/// How a first dial was asked for: what the app had asked of the link
/// ([`Link::dial_now`]) and where the server was to be found.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    wake: u64,
    hints: DialHints,
}

/// The waits between dials: [`FIRST_RETRY`], doubling up to [`MAX_RETRY`],
/// each moved by up to [`JITTER`] either way.
#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: FIRST_RETRY }
    }
}

impl Backoff {
    fn next_wait(&mut self) -> Duration {
        let wait = self
            .next
            .mul_f64(1.0 + JITTER * (2.0 * unit_random() - 1.0));
        self.next = (self.next * 2).min(MAX_RETRY);
        wait
    }
}

/// A number in `[0, 1)`, random enough to spread waits: std's hasher keys
/// are random per process and per call, so no RNG crate is needed.
fn unit_random() -> f64 {
    use std::hash::{BuildHasher, RandomState};
    let bits = RandomState::new().hash_one(std::time::SystemTime::now());
    // The top 53 bits: as many as an f64 holds exactly.
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// The server closed the connection because this device's last session
/// there ended. It sends that only once no session is left for the
/// device, so every session kept for the server is ended here, before the
/// app is told ([`crate::Client::signed_out`]).
async fn signed_out(link: &Link, client: &Weak<Inner>) {
    tracing::info!(server = %link.id, "signed out by the server; its sessions here are ended");
    if let Some(inner) = client.upgrade() {
        match (Client { inner }).end_every_session(link.id).await {
            Ok(tokens) => link.end(tokens.into_iter().map(|t| t.expose().to_owned())),
            Err(e) => tracing::warn!(server = %link.id, error = %e, "cannot end the sessions kept"),
        }
    }
    link.sign_out();
}

/// Returns when `conn` closes, the server says it is shutting down (then
/// it is about to close, and dialling can start: [`Lost::Restarting`]),
/// or the link is closed.
/// Meanwhile the server's other events on it are applied. Its addresses,
/// pushed once the device is signed in and when they change,
/// replace those it told before.
///
/// Only reading the next event is cut short by a close: an event read is
/// applied in full first, so saving the addresses is never stopped
/// halfway. If the events stream cannot be read, waits for the
/// connection to close instead.
///
/// What the cache kept of the server is caught up ([`caught_up`]) once
/// the events stream is open, not before: a change the server sent
/// between the catch-up's re-reads and the stream's opening would be
/// heard by nobody, and its entry left fresh though it changed.
async fn until_lost(link: &Link, server: &ServerConnection, client: &Weak<Inner>) -> Lost {
    let conn = &server.conn;
    let stop = async {
        tokio::select! {
            _ = conn.closed() => {}
            () = link.closing() => {}
        }
        Lost::Closed
    };
    tokio::pin!(stop);
    let mut recv = tokio::select! {
        lost = &mut stop => return lost,
        recv = events(conn) => match recv {
            Some(recv) => recv,
            None => {
                // No events will come: kept reads go stale all the same.
                caught_up(client, link.id, server);
                return stop.await;
            }
        },
    };
    caught_up(client, link.id, server);
    loop {
        let closed = async {
            conn.closed().await;
        };
        let Some(event) =
            next_event(link.closing(), read_frame::<_, Event>(&mut recv), closed).await
        else {
            return Lost::Closed;
        };
        let Ok(event) = event else {
            return stop.await;
        };
        if apply(event, link.id, client).await.is_break() {
            return Lost::Restarting;
        }
    }
}

/// The next event read (`event`), or `None` once the link is `closing` or
/// the connection `closed`. In that order when more than one is ready: a
/// client that closes stops at once, and a `ShuttingDown` notice already
/// received is read though the connection closed right after it, so the
/// server is shown restarting, not only lost.
async fn next_event<E>(
    closing: impl Future<Output = ()>,
    event: impl Future<Output = E>,
    closed: impl Future<Output = ()>,
) -> Option<E> {
    tokio::select! {
        biased;
        () = closing => None,
        event = event => Some(event),
        () = closed => None,
    }
}

/// The server's events stream on `conn`; `None` if it cannot be read.
async fn events(conn: &Connection) -> Option<RecvStream> {
    let mut recv = conn.accept_uni().await.ok()?;
    (recv.read_u8().await.ok()? == uni::EVENTS).then_some(recv)
}

/// Pass a playlist change from server `id` on; nobody listening is fine.
/// Kept Home and items name the playlists, so they go.
fn tell_playlists(client: &Weak<Inner>, id: EndpointId, change: crate::PlaylistChange) {
    use crate::catalog_cache::Clear;
    let clear = match &change {
        crate::PlaylistChange::Changed { id, .. } | crate::PlaylistChange::Gone { id } => {
            Clear::Playlist(spoolframe_protocol::PlaylistId::from(
                id.clone().into_string(),
            ))
        }
        crate::PlaylistChange::PinsChanged => Clear::Pins,
    };
    clear_catalog(client, id, clear);
    if let Some(inner) = client.upgrade() {
        let _ = inner.playlist_events.send(crate::PlaylistEvent {
            server: crate::client::endpoint_key(&id),
            change,
        });
    }
}

/// Pass a profile change from server `id` on; nobody listening is fine.
fn tell_profiles(client: &Weak<Inner>, id: EndpointId, change: crate::ProfileChange) {
    if let Some(inner) = client.upgrade() {
        let _ = inner.profile_events.send(crate::ProfileEvent {
            server: crate::client::endpoint_key(&id),
            change,
        });
    }
}

/// Forget what `clear` covers of server `id`'s kept catalog reads.
fn clear_catalog(client: &Weak<Inner>, id: EndpointId, clear: crate::catalog_cache::Clear) {
    if let Some(catalog) = client.upgrade().and_then(|inner| inner.catalog.clone()) {
        catalog.clear_server(&id.to_string(), &clear);
    }
}

/// Tell the download manager that `followed` changed on server `id`.
fn tell_music(client: &Weak<Inner>, id: EndpointId, followed: Followed) {
    if let Some(inner) = client.upgrade() {
        inner.downloads.followed_changed(id, followed);
    }
}

/// Apply `event` from server `id`; `Break` on `ShuttingDown`.
async fn apply(event: Event, id: EndpointId, client: &Weak<Inner>) -> std::ops::ControlFlow<()> {
    match event {
        Event::ShuttingDown => return std::ops::ControlFlow::Break(()),
        // For whoever shows playlists; a playlist downloaded is asked
        // about again.
        Event::PlaylistChanged {
            id: playlist,
            revision,
        } => {
            tell_music(
                client,
                id,
                Followed::Playlist {
                    id: playlist.clone(),
                },
            );
            if let Some(inner) = client.upgrade() {
                inner
                    .downloads
                    .playlist_changed(id, playlist.as_str(), Some(revision));
            }
            tell_playlists(
                client,
                id,
                crate::PlaylistChange::Changed {
                    id: spoolframe_protocol::PlaylistId::from(playlist.to_string()),
                    revision,
                },
            );
        }
        Event::PlaylistGone { id: playlist } => {
            tell_music(
                client,
                id,
                Followed::Playlist {
                    id: playlist.clone(),
                },
            );
            if let Some(inner) = client.upgrade() {
                inner
                    .downloads
                    .playlist_changed(id, playlist.as_str(), None);
            }
            tell_playlists(
                client,
                id,
                crate::PlaylistChange::Gone {
                    id: spoolframe_protocol::PlaylistId::from(playlist.to_string()),
                },
            );
        }
        Event::PinsChanged => tell_playlists(client, id, crate::PlaylistChange::PinsChanged),
        // Liked downloaded is asked about again; kept hearts go.
        Event::LikedChanged => {
            clear_catalog(client, id, crate::catalog_cache::Clear::Items);
            tell_music(client, id, Followed::Liked);
            if let Some(inner) = client.upgrade() {
                inner.downloads.liked_changed(id);
            }
        }
        Event::ServerAddresses {
            addrs,
            relays,
            lookup,
        } => {
            if let Some(inner) = client.upgrade()
                && let Err(e) = (Client { inner }).told(id, addrs, relays, lookup).await
            {
                tracing::warn!(server = %id, error = %e, "cannot save the addresses the server told");
            }
        }
        // Followed by the managed playback of `handle`.
        Event::PlaybackShare {
            handle,
            max_bitrate,
        } => {
            tracing::debug!(server = %id, ?max_bitrate, "a playback's share changed");
            if let Some(inner) = client.upgrade() {
                let _ = inner.shares.send(crate::PlaybackShare {
                    handle,
                    max_bitrate,
                });
            }
        }
        // A paired server's item's playback ended where it plays;
        // the next use of it says so, as it would without this.
        Event::PlaybackEnded { error, .. } => {
            tracing::info!(server = %id, %error, "a paired server's item's playback ended");
        }
        // For whoever shows or plays the track.
        Event::SubtitleTimingChanged {
            id: item,
            track,
            timing,
        } => {
            if let Some(inner) = client.upgrade() {
                let _ = inner.subtitle_events.send(crate::SubtitleTimingEvent {
                    server: crate::client::endpoint_key(&id),
                    id: item,
                    track,
                    timing,
                });
            }
        }
        // The download manager asks again at once.
        Event::DownloadChanged { id: download, .. } => {
            if let Some(inner) = client.upgrade() {
                inner.downloads.server_event(id, String::from(download));
            }
        }
        // Experimental: for whoever lists the libraries.
        Event::LibrariesChanged => {
            clear_catalog(client, id, crate::catalog_cache::Clear::Everything);
            if let Some(inner) = client.upgrade() {
                let _ = inner.library_events.send(crate::LibrariesChanged {
                    server: crate::client::endpoint_key(&id),
                });
            }
        }
        // For whoever shows the items: kept reads of them are forgotten
        // first, so a screen that reads them again on the event is told
        // the new state.
        Event::WatchChanged { items } => {
            if let Some(inner) = client.upgrade() {
                if let Some(catalog) = &inner.catalog {
                    catalog.watch_changed(&(crate::client::endpoint_key(&id)).to_string(), &items);
                }
                let _ = inner.watch_events.send(crate::WatchEvent {
                    server: crate::client::endpoint_key(&id),
                    items,
                });
            }
        }
        // RFC-007: what changed in Plex goes stale, and what a screen
        // watches is read again; its screen hears of it as
        // `CatalogChanged` when the answer differs.
        Event::ContentChanged {
            libraries,
            items,
            every_item,
        } => {
            if let Some(catalog) = client.upgrade().and_then(|inner| inner.catalog.clone()) {
                let named = crate::catalog_cache::Named {
                    libraries: libraries.into_iter().collect(),
                    items: items.into_iter().collect(),
                    every_item,
                };
                catalog.content_changed(&id.to_string(), &named);
            }
        }
        // For whoever shows the profile.
        Event::ProfileRemoved { user } => {
            tell_profiles(client, id, crate::ProfileChange::Removed { user });
        }
        // The profile locks again here, before whoever shows it is told.
        Event::PinChanged { user, required } => {
            if let Some(inner) = client.upgrade() {
                inner
                    .downloads
                    .locks
                    .pin_changed(&crate::client::endpoint_key(&id), &user, required)
                    .await;
            }
            tell_profiles(
                client,
                id,
                crate::ProfileChange::PinChanged { user, required },
            );
        }
        _ => {}
    }
    std::ops::ControlFlow::Continue(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> Arc<Link> {
        Link::new(iroh::SecretKey::from_bytes(&[7; 32]).public())
    }

    /// A sign-out the link sent just before it went is told before the
    /// end; one from before the watch began is not.
    #[tokio::test]
    async fn a_sign_out_before_the_link_went_is_told() {
        let link = link();
        link.sign_out();
        let mut sign_outs = link.sign_outs();
        link.sign_out();
        link.show(ConnectionState::Connecting);
        drop(link);
        assert_eq!(
            [sign_outs.next().await, sign_outs.next().await],
            [Some(()), None]
        );
    }

    /// When each dial was made, `dial` failing with `error` until the
    /// `succeed_at`th, which connects.
    async fn dials(link: &Link, error: SdkError, succeed_at: usize) -> Vec<tokio::time::Instant> {
        let made = Mutex::new(Vec::new());
        redial(link, Lost::Closed, || {
            let n = {
                let mut made = made.lock();
                made.push(tokio::time::Instant::now());
                made.len()
            };
            let error = error.clone();
            async move { Some(if n >= succeed_at { Ok(()) } else { Err(error) }) }
        })
        .await;
        made.into_inner()
    }

    /// The waits between dials, under tokio's paused clock: each is the
    /// time the supervisor slept.
    fn waits(made: &[tokio::time::Instant]) -> Vec<Duration> {
        made.windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_server_is_dialled_less_and_less_often_up_to_five_minutes() {
        let made = dials(&link(), SdkError::Unreachable("down".into()), 40).await;
        let waits = waits(&made);
        let five_minutes = Duration::from_secs(300);
        let mut nominal = Duration::from_millis(250);
        for (n, wait) in waits.iter().enumerate() {
            assert!(
                *wait >= nominal.mul_f64(0.8) && *wait <= nominal.mul_f64(1.2),
                "wait {n} was {wait:?}, not {nominal:?} \u{b1}20%: {waits:?}"
            );
            nominal = (nominal * 2).min(five_minutes);
        }
        // A blip is still dialled again quickly...
        assert!(waits[0] <= Duration::from_millis(300), "{waits:?}");
        // ...and a server that stays down is left alone for minutes.
        assert!(
            waits.iter().any(|w| *w >= Duration::from_secs(240)),
            "the waits never grew past {:?}",
            waits.iter().max()
        );
    }

    /// After a long outage the supervisor sleeps for minutes between
    /// dials. A call that comes then hurries it: the server, back by now,
    /// is dialled at once, well within the call's wait.
    #[tokio::test(start_paused = true)]
    async fn a_call_during_a_long_wait_dials_at_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let link = link();
        let up = Arc::new(AtomicBool::new(false));
        let made = Arc::new(Mutex::new(Vec::new()));
        let supervisor = tokio::spawn({
            let (link, up, made) = (link.clone(), up.clone(), made.clone());
            async move {
                redial(&link, Lost::Closed, || {
                    made.lock().push(tokio::time::Instant::now());
                    let up = up.load(Ordering::SeqCst);
                    async move {
                        Some(if up {
                            Ok(())
                        } else {
                            Err(SdkError::Unreachable("down".into()))
                        })
                    }
                })
                .await
            }
        });
        // Down for long enough that the wait after the 12th dial is
        // minutes (250 ms doubled 11 times, up to five minutes).
        while made.lock().len() < 12 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let waits = waits(&made.lock());
        assert!(
            waits.last().is_some_and(|w| *w >= Duration::from_secs(100)),
            "{waits:?}"
        );

        up.store(true, Ordering::SeqCst);
        let called = tokio::time::Instant::now();
        link.hurry();
        let dialled = tokio::time::timeout(CALL_WAIT, supervisor)
            .await
            .expect("the supervisor slept on past the call's wait")
            .unwrap();
        assert_eq!(dialled.map(|(_, attempt)| attempt), Some(13));
        assert!(
            called.elapsed() < Duration::from_secs(1),
            "{:?}",
            called.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_waits_are_spread_so_devices_do_not_dial_in_step() {
        let made = dials(&link(), SdkError::Unreachable("down".into()), 40).await;
        let capped: Vec<Duration> = waits(&made)
            .into_iter()
            .filter(|w| *w >= Duration::from_secs(240))
            .collect();
        assert!(capped.len() > 10, "{capped:?}");
        let first = capped[0];
        assert!(capped.iter().any(|w| *w != first), "{capped:?}");
    }

    /// What dialling again cannot fix stops the supervisor at once, with
    /// the reason on the state watch.
    #[tokio::test(start_paused = true)]
    async fn a_permanent_error_is_dialled_once_and_shown() {
        for error in [
            SdkError::UpdateRequired {
                server_protocol: None,
            },
            SdkError::IdentityChanged {
                saved: spoolframe_protocol::EndpointKey::from_bytes([1; 32]),
                now: spoolframe_protocol::EndpointKey::from_bytes([2; 32]),
                server_id: None,
            },
            SdkError::ServerIdChanged {
                endpoint_id: spoolframe_protocol::EndpointKey::from_bytes([1; 32]),
                saved: spoolframe_protocol::ServerId::from_bytes([1; 10]).to_string(),
                now: spoolframe_protocol::ServerId::from_bytes([2; 10]),
            },
            SdkError::WrongServer {
                expected: "a".into(),
                actual: "b".into(),
            },
            SdkError::ServerFull,
            SdkError::ConnectionReplaced,
            SdkError::UnknownServer("a".into()),
        ] {
            let link = link();
            let watch = link.watch();
            let made = dials(&link, error.clone(), 5).await;
            assert_eq!(made.len(), 1, "{error:?} was dialled again");
            assert_eq!(watch.current(), ConnectionState::Disconnected, "{error:?}");
            assert_eq!(watch.stopped(), Some(error));
        }
    }

    /// When each of the dials after a connection `lost` so was made, from
    /// the first, and the state it was made in; failing until the
    /// `succeed_at`th. `hurried`: each failure hurries the next dial, as
    /// a call does.
    async fn shown(
        lost: Lost,
        succeed_at: usize,
        hurried: bool,
    ) -> Vec<(Duration, ConnectionState)> {
        let link = link();
        let shown = Mutex::new(Vec::new());
        let began = tokio::time::Instant::now();
        redial(&link, lost, || {
            let n = {
                let mut shown = shown.lock();
                shown.push((began.elapsed(), link.watch().current()));
                shown.len()
            };
            if hurried {
                link.hurry();
            }
            async move {
                Some(if n >= succeed_at {
                    Ok(())
                } else {
                    Err(SdkError::Unreachable("down".into()))
                })
            }
        })
        .await;
        shown.into_inner()
    }

    /// The server said it is restarting: so the app is told for some 8.5
    /// minutes (when the waits between dials reach five minutes), and
    /// told it is unreachable, as any other server, from then on.
    #[tokio::test(start_paused = true)]
    async fn a_server_restarting_is_shown_so_for_eight_and_a_half_minutes() {
        let shown = shown(Lost::Restarting, 15, false).await;
        for (at, state) in &shown {
            let restarting = matches!(state, ConnectionState::ServerRestarting { .. });
            assert_eq!(restarting, *at < RESTARTING_FOR, "{at:?}: {state:?}");
        }
        assert!(matches!(
            shown[0].1,
            ConnectionState::ServerRestarting { attempt: 1 }
        ));
        assert!(matches!(
            shown.last().unwrap().1,
            ConnectionState::Reconnecting { attempt: 15 }
        ));
    }

    /// Calls hurry the redials of a server restarting: dialled many times
    /// in a few seconds, it is still shown restarting.
    #[tokio::test(start_paused = true)]
    async fn hurried_redials_of_a_server_restarting_still_show_it_restarting() {
        let shown = shown(Lost::Restarting, 30, true).await;
        assert!(
            shown
                .iter()
                .all(|(_, s)| matches!(s, ConnectionState::ServerRestarting { .. })),
            "{shown:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_lost_otherwise_is_never_shown_restarting() {
        let shown = shown(Lost::Closed, 15, false).await;
        assert!(
            shown
                .iter()
                .all(|(_, s)| matches!(s, ConnectionState::Reconnecting { .. })),
            "{shown:?}"
        );
    }

    /// A shutdown notice read along with the connection's close is read:
    /// the event comes before the close. The link's own close comes first.
    #[tokio::test]
    async fn an_event_received_before_the_close_is_read_first() {
        let ready = || std::future::ready(());
        assert_eq!(
            next_event(std::future::pending(), std::future::ready(1), ready()).await,
            Some(1)
        );
        assert_eq!(
            next_event(ready(), std::future::ready(1), ready()).await,
            None
        );
    }

    fn asked(link: &Link, hints: DialHints) -> Asked {
        Asked {
            wake: link.wakes.load(Ordering::Acquire),
            hints,
        }
    }

    fn down() -> SdkError {
        SdkError::Unreachable("down".into())
    }

    /// A first dial failed: calls are held back with its error for the
    /// wait after it, then dial again.
    #[tokio::test(start_paused = true)]
    async fn a_failed_first_dial_holds_calls_back_for_its_wait() {
        let link = link();
        link.first_dial_failed(down(), asked(&link, DialHints::default()));
        let now = asked(&link, DialHints::default());
        assert_eq!(link.held_back(&now), Some(down()));
        tokio::time::sleep(FIRST_RETRY * 2).await;
        assert_eq!(link.held_back(&now), None);
    }

    /// The app asked for the server while the dial was on its way
    /// (`resume`, `add_address`): its failure holds nothing back.
    #[tokio::test(start_paused = true)]
    async fn a_dial_asked_for_while_one_fails_is_not_held_back() {
        let link = link();
        let before = asked(&link, DialHints::default());
        link.dial_now();
        link.first_dial_failed(down(), before);
        assert_eq!(link.held_back(&asked(&link, DialHints::default())), None);
    }

    /// Somewhere new to dial (the LAN heard it, an invite named it):
    /// the failure before holds nothing back.
    #[tokio::test(start_paused = true)]
    async fn new_hints_end_the_hold() {
        let link = link();
        link.first_dial_failed(down(), asked(&link, DialHints::default()));
        let hints = DialHints {
            manual: Some(vec!["192.0.2.1:4433".parse().unwrap()]),
            ..DialHints::default()
        };
        assert_eq!(link.held_back(&asked(&link, hints)), None);
    }

    /// However many first dials failed, a call is held back at most
    /// [`FIRST_DIAL_HOLD_MAX`]: nothing else dials the server.
    #[tokio::test(start_paused = true)]
    async fn the_hold_is_at_most_thirty_seconds() {
        let link = link();
        for _ in 0..20 {
            link.first_dial_failed(down(), asked(&link, DialHints::default()));
        }
        let now = asked(&link, DialHints::default());
        tokio::time::sleep(FIRST_DIAL_HOLD_MAX).await;
        assert_eq!(link.held_back(&now), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_clears_the_reason() {
        let link = link();
        let watch = link.watch();
        link.stop(SdkError::ServerFull);
        dials(&link, SdkError::Unreachable("down".into()), 2).await;
        assert_eq!(watch.stopped(), None);
    }

    fn closed_with(code: u32) -> ConnectionError {
        ConnectionError::ApplicationClosed(iroh::endpoint::ApplicationClose {
            error_code: iroh::endpoint::VarInt::from_u32(code),
            reason: Default::default(),
        })
    }

    /// The device connected again from elsewhere with its key, after this
    /// connection: dialling again would close that one in turn.
    #[test]
    fn a_replaced_current_connection_stops_the_link() {
        let replaced = closed_with(spoolframe_protocol::close::REPLACED);
        assert_eq!(
            after_close::<()>(Some(&replaced), None),
            AfterClose::Stop(SdkError::ConnectionReplaced)
        );
    }

    /// The server closed an older connection: the newer, current one is
    /// watched, and nothing is dialled.
    #[test]
    fn a_replaced_older_connection_watches_the_current_one() {
        let replaced = closed_with(spoolframe_protocol::close::REPLACED);
        assert_eq!(
            after_close(Some(&replaced), Some("current")),
            AfterClose::Watch("current")
        );
    }

    #[test]
    fn a_connection_lost_otherwise_is_dialled_again() {
        assert_eq!(after_close::<()>(None, None), AfterClose::Redial);
        assert_eq!(
            after_close(Some(&ConnectionError::TimedOut), Some(())),
            AfterClose::Redial
        );
        let signed_out = closed_with(spoolframe_protocol::close::SIGNED_OUT);
        assert_eq!(
            after_close::<()>(Some(&signed_out), None),
            AfterClose::SignedOut
        );
    }

    fn path(addr: &str) -> ConnectionPath {
        ConnectionPath::of_ip(addr.parse().unwrap())
    }

    #[test]
    fn private_link_local_and_loopback_addresses_are_the_lan() {
        for addr in [
            "192.168.86.176:4433",
            "10.0.0.2:4433",
            "172.20.1.1:4433",
            "169.254.3.4:4433",
            "127.0.0.1:4433",
            "[fd12:3456::1]:4433",
            "[fe80::1]:4433",
            "[::1]:4433",
            "[::ffff:192.168.1.10]:4433",
        ] {
            assert!(matches!(path(addr), ConnectionPath::Lan { .. }), "{addr}");
        }
    }

    #[test]
    fn a_public_address_is_direct() {
        for addr in [
            "203.0.113.7:4433",
            "100.64.1.2:4433",
            "[2001:db8::1]:4433",
            "[::ffff:8.8.8.8]:4433",
        ] {
            assert!(
                matches!(path(addr), ConnectionPath::Direct { .. }),
                "{addr}"
            );
        }
    }
}
