//! The HTTP playback port (PX-49): a playback's HLS, or its file, over
//! plain HTTP, for a player with no Iroh: an AirPlay receiver first, a TV
//! player later.
//!
//! Off unless `http_playback.listen` is set. Nothing is served without a
//! token: a signed-in client asks for a URL for one of its playbacks over
//! Iroh (`HttpPlaybackUrl`, the `http-playback` experimental feature), and
//! the token in it is bound to that playback. It ends when the playback
//! does (its client stops it, an admin does, P3-15, it idles out), and
//! after [`Settings::idle`] with no request. A wrong or ended token is
//! `404`; there is no listing and no other route.
//!
//! A playback with a live token outlives its device's connection: a phone
//! that AirPlays and locks leaves, and the Apple TV plays on. It is not
//! ended when its device is gone past the grace, as other playbacks are,
//! but as any playback ends: stopped, signed out, or idle.
//!
//! The playback is the one the client planned and plays: the same encode,
//! counted once against the encode budget, read here from the transcode
//! and segment store as the client's own reads are, with no QUIC hop. A
//! read here keeps it playing, as the client's own reads do.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use spoolframe_hls_bridge::{
    Bridge, Chunk, Error as BridgeError, FileRead, Kind, ManifestKind, Segment, ServeLimits,
    Source, Stream, Subtitle,
};
use spoolframe_protocol::experimental::HttpPlaybackRefusal;
use spoolframe_protocol::{Error, MediaRead, PlaybackHandle, PlaybackPlan, SessionId};
use spoolframe_types::Delivery;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::clock::Clock;
use crate::encode::Conversion;
use crate::federation::{ORIGIN_STALL, Stalling};
use crate::playback::{
    OriginEnd, OriginError, OriginRead, Playback, PlaybackError, Refusal, RemoteOrigin, Sidecar,
    Using,
};
use crate::reads::{RangeOf, direct_range};
use crate::services::{PlaybackUrls, Services};

/// How long a token lives with no request (PX-49): as long as an idle
/// playback does ([`crate::playback::IDLE`]), so a TV paused for a while
/// finds its URL, and its playback, still there.
pub const IDLE: Duration = crate::playback::IDLE;

/// The most a piece of a segment read from its file holds, handed to the
/// player as it is read.
const PIECE: u64 = 256 << 10;

pub use crate::services::HttpPlaybackSettings as Settings;

/// What a token serves: its playback's shape when it was made. A token
/// for another shape (a re-plan from direct play to HLS) is made anew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Direct,
    Hls,
}

/// What addresses the port's socket accepts on: which of the server's a
/// URL may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// This one alone.
    One(IpAddr),
    /// Every IPv4 address (`0.0.0.0`).
    AnyV4,
    /// Every IPv6 address (`[::]`), and every IPv4 one too unless the
    /// socket is IPv6-only (`net.ipv6.bindv6only`).
    AnyV6 { v6_only: bool },
}

impl Bound {
    fn of(addr: SocketAddr, v6_only: bool) -> Self {
        match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => Self::AnyV4,
            IpAddr::V6(ip) if ip.is_unspecified() => Self::AnyV6 { v6_only },
            ip => Self::One(ip),
        }
    }

    fn accepts(self, ip: IpAddr) -> bool {
        match self {
            Self::One(one) => one == ip,
            Self::AnyV4 => ip.is_ipv4(),
            Self::AnyV6 { v6_only } => ip.is_ipv6() || !v6_only,
        }
    }
}

/// The host a URL names: an address the port accepts on. For a client on
/// the LAN, reached at `lan`, that one if the port accepts on it; else
/// another of the same interface's of the family the port listens on (a
/// phone on the LAN by IPv6, and a port on `0.0.0.0`); else one of a LAN
/// interface the server tells LAN devices. For any other client
/// `address`. `NoAddress` with none to name: a URL no player can reach is
/// worse than none.
fn host_for(
    bound: Bound,
    lan: Option<IpAddr>,
    address: Option<&str>,
    interfaces: &[crate::announce::Interface],
) -> Result<String, HttpPlaybackRefusal> {
    let Some(lan) = lan else {
        return address
            .map(str::to_owned)
            .ok_or(HttpPlaybackRefusal::RelayOnly);
    };
    let ip = match bound {
        Bound::One(ip) => ip,
        _ if bound.accepts(lan) => lan,
        _ => {
            // The port's family: the client's is the other one.
            let v4 = lan.is_ipv6();
            let named = |ip: &IpAddr| {
                ip.is_ipv4() == v4
                    && !ip.is_unspecified()
                    && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
            };
            let same = interfaces
                .iter()
                .find(|i| i.addrs.contains(&lan))
                .and_then(|i| i.addrs.iter().copied().find(named));
            let told = || {
                interfaces
                    .iter()
                    .filter(|i| !crate::announce::is_virtual(&i.name))
                    .flat_map(|i| i.addrs.iter().copied())
                    .find(|ip| named(ip) && !ip.is_loopback() && for_the_lan(*ip))
            };
            same.or_else(told).ok_or(HttpPlaybackRefusal::NoAddress)?
        }
    };
    Ok(match ip {
        IpAddr::V6(ip) => format!("[{ip}]"),
        ip => ip.to_string(),
    })
}

/// Whether a URL may name `ip`, of another interface than the client's:
/// a private one of IPv4, not one the Internet reaches the host at; any
/// of IPv6 (link-local ones are left out before), whose global ones are
/// the LAN's too.
fn for_the_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private(),
        IpAddr::V6(_) => true,
    }
}

/// Whether `listener`, on an IPv6 address, takes IPv6 alone: the
/// system's `net.ipv6.bindv6only` decides it for `[::]`.
fn v6_only(listener: &TcpListener) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let mut on: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the descriptor is the listener's, open while it is borrowed;
    // `on` is the int IPV6_V6ONLY is read into, and `len` its size.
    let read = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&raw mut on).cast(),
            &raw mut len,
        )
    };
    if read != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(on != 0)
}

/// The port, listening, and the tokens it serves.
pub struct HttpPlayback {
    bridge: Bridge<ServerSource>,
    addr: SocketAddr,
    bound: Bound,
    settings: Settings,
    services: Services,
    clock: Clock,
    /// Each playback's token, by handle, and what it serves.
    tokens: parking_lot::Mutex<HashMap<String, (String, Shape)>>,
    /// When each token was last asked for anything, or made, by the
    /// server's clock: the bridge says when a request comes.
    asked: Arc<parking_lot::Mutex<HashMap<String, std::time::Instant>>>,
    tasks: parking_lot::Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for HttpPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpPlayback")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl HttpPlayback {
    /// Listen as `settings` say, serving `services`' playbacks; `None` when
    /// the port is off.
    pub async fn start(
        settings: &Settings,
        services: &Services,
    ) -> std::io::Result<Option<Arc<Self>>> {
        let Some(listen) = settings.listen else {
            return Ok(None);
        };
        let listener = TcpListener::bind(listen).await?;
        let addr = listener.local_addr()?;
        let bound = Bound::of(addr, addr.is_ipv6() && v6_only(&listener)?);
        let clock = services.auth.store().clock().clone();
        let asked: Arc<parking_lot::Mutex<HashMap<String, std::time::Instant>>> = Arc::default();
        let hearing = (asked.clone(), clock.clone());
        let bridge = Bridge::new().on_request(move |token| {
            let (asked, clock) = &hearing;
            // Only a token still served; one swept meanwhile stays gone.
            if let Some(at) = asked.lock().get_mut(token) {
                *at = clock.now();
            }
        });
        let this = Arc::new(Self {
            bridge,
            addr,
            bound,
            settings: settings.clone(),
            services: services.clone(),
            clock,
            tokens: parking_lot::Mutex::default(),
            asked,
            tasks: parking_lot::Mutex::default(),
        });
        let bridge = this.bridge.clone();
        let limits = ServeLimits::exposed(settings.max_connections, settings.header_timeout);
        let serving = tokio::spawn(async move {
            bridge.serve_with(listener, limits).await;
            tracing::error!(%addr, "HTTP playback stopped listening");
        });
        let every = (settings.idle / 4).clamp(Duration::from_secs(1), Duration::from_secs(30));
        let weak = Arc::downgrade(&this);
        let sweeping = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(this) = weak.upgrade() else {
                    return;
                };
                this.sweep();
            }
        });
        // A playback's token ends with it, however it ends.
        let weak = Arc::downgrade(&this);
        services.playbacks.on_end(Box::new(move |handle| {
            if let Some(this) = weak.upgrade() {
                this.forget(handle);
            }
        }));
        *this.tasks.lock() = vec![serving, sweeping];
        tracing::info!(%addr, "HTTP playback listening");
        Ok(Some(this))
    }

    /// Where it listens.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop listening, and end every token.
    pub fn stop(&self) {
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
        let tokens: Vec<(String, Shape)> = self.tokens.lock().drain().map(|(_, t)| t).collect();
        for (token, _) in tokens {
            self.end(&token);
        }
    }

    /// The URL `handle`'s `playback` is fetched at, for its own session and
    /// device: by `lan`, the server's address on the client's LAN path, if
    /// it reached the server by one, or one the port listens on of the same
    /// interface ([`host_for`]); else `http_playback.address`. Its live
    /// token again if it has one for the same shape. `interfaces` are
    /// this host's ([`crate::announce::interfaces`]), read by the caller
    /// on the blocking pool.
    pub(crate) fn url(
        &self,
        handle: &PlaybackHandle,
        playback: &Playback,
        lan: Option<IpAddr>,
        interfaces: &[crate::announce::Interface],
    ) -> Result<String, HttpPlaybackRefusal> {
        let host = host_for(
            self.bound,
            lan,
            self.settings.address.as_deref(),
            interfaces,
        )?;
        let shape = match &playback.conversion {
            None => Shape::Direct,
            Some(conversion) if conversion.delivery == Delivery::Hls => Shape::Hls,
            Some(_) => return Err(HttpPlaybackRefusal::Unsupported),
        };
        let token = {
            let mut tokens = self.tokens.lock();
            let live = tokens.get(handle.as_str()).filter(|(token, made)| {
                *made == shape && self.bridge.last_request(token).is_some()
            });
            match live {
                Some((token, _)) => token.clone(),
                None => {
                    if let Some((old, _)) = tokens.remove(handle.as_str()) {
                        self.end(&old);
                    }
                    // No token without OS randomness: the port does not
                    // serve this playback, and the client streams it over
                    // the connection instead, as with the port off.
                    let token = self.register(handle, playback, shape).map_err(|e| {
                        tracing::error!(error = %e, "cannot make an HTTP playback token");
                        HttpPlaybackRefusal::Off
                    })?;
                    tokens.insert(handle.as_str().to_owned(), (token.clone(), shape));
                    token
                }
            }
        };
        // Ended while its token was made: its end did not see the token.
        if self.services.playbacks.item(handle).is_none() {
            self.forget(handle.as_str());
            return Err(HttpPlaybackRefusal::NoSuchPlayback);
        }
        let name = match shape {
            Shape::Direct => "file",
            Shape::Hls => "master.m3u8",
        };
        Ok(format!("http://{host}:{}/{token}/{name}", self.addr.port()))
    }

    /// Serve `playback` as `shape` under a new token, made as session
    /// tokens are.
    fn register(
        &self,
        handle: &PlaybackHandle,
        playback: &Playback,
        shape: Shape,
    ) -> Result<String, crate::files::NoRandomness> {
        let source = ServerSource(Arc::new(Inner {
            services: self.services.clone(),
            handle: handle.clone(),
            session: playback.session.clone(),
            endpoint: playback.endpoint,
            revision: watch::channel((playback.revision, 0)).0,
            origin: parking_lot::Mutex::new(None),
            marked: Default::default(),
        }));
        let kind = || match shape {
            Shape::Direct => Kind::direct(playback.size, mime(&playback.planned)),
            Shape::Hls => Kind::hls(),
        };
        loop {
            let token = crate::auth::new_session_token()?.expose().to_owned();
            let stream = Stream::new(
                source.clone(),
                kind(),
                playback.selection.subtitle,
                Default::default(),
            );
            // Its time first: a request may come as soon as it is served.
            self.asked.lock().insert(token.clone(), self.clock.now());
            if self.bridge.register_as(&token, stream) {
                return Ok(token);
            }
            self.asked.lock().remove(&token);
        }
    }

    /// Whether `handle`'s playback has a token asked for within
    /// [`Settings::idle`]: something plays it over HTTP, so its device may
    /// leave without ending it.
    pub fn holds(&self, handle: &str) -> bool {
        let Some((token, _)) = self.tokens.lock().get(handle).cloned() else {
            return false;
        };
        let now = self.clock.now();
        self.asked
            .lock()
            .get(&token)
            .is_some_and(|at| now.saturating_duration_since(*at) < self.settings.idle)
    }

    /// End `handle`'s token: its playback ended.
    fn forget(&self, handle: &str) {
        let gone = self.tokens.lock().remove(handle);
        if let Some((token, _)) = gone {
            self.end(&token);
        }
    }

    /// Serve `token` no more: `404` from now, and its requests under way
    /// end.
    fn end(&self, token: &str) {
        self.asked.lock().remove(token);
        self.bridge.unregister(token);
    }

    /// End every token not asked for anything in [`Settings::idle`], by
    /// the server's clock (tests move it on).
    pub fn sweep(&self) {
        let now = self.clock.now();
        let mut tokens = self.tokens.lock();
        let idle: Vec<String> = {
            let asked = self.asked.lock();
            tokens
                .iter()
                .filter(|(_, (token, _))| {
                    asked
                        .get(token)
                        .is_none_or(|at| now.saturating_duration_since(*at) >= self.settings.idle)
                })
                .map(|(handle, _)| handle.clone())
                .collect()
        };
        for handle in idle {
            if let Some((token, _)) = tokens.remove(&handle) {
                self.end(&token);
                tracing::debug!("an idle HTTP playback token ended");
            }
        }
    }
}

/// The type of a direct playback's file, by its container.
fn mime(plan: &PlaybackPlan) -> &'static str {
    match plan {
        PlaybackPlan::Direct { container, .. } => container.mime(),
        _ => "application/octet-stream",
    }
}

/// A playback as the HTTP port reads it: as its own client does, with its
/// session and device, and no QUIC hop.
#[derive(Clone)]
pub struct ServerSource(Arc<Inner>);

struct Inner {
    services: Services,
    handle: PlaybackHandle,
    session: SessionId,
    endpoint: spoolframe_protocol::EndpointKey,
    /// The playback's configuration revision as last read (it moves on a
    /// seek or a re-plan), and how many times the paired server's
    /// playback moved to another revision under a relayed read (P8-04):
    /// a read begun before either moved is not continued after.
    revision: watch::Sender<(u64, u64)>,
    /// The paired server's playback's revision the last relayed read was
    /// answered at.
    origin: parking_lot::Mutex<Option<u64>>,
    /// The playback's activity row says it is played over HTTP.
    marked: std::sync::atomic::AtomicBool,
}

impl ServerSource {
    /// What a read uses of the playback, as its client's own read would.
    async fn using<T>(&self, read: impl FnOnce(&Playback) -> (u64, T)) -> Result<T, BridgeError> {
        let inner = &self.0;
        let (revision, read) = inner
            .services
            .vod()
            .checked(
                &inner.handle,
                &inner.session,
                &inner.endpoint,
                Using::Plays,
                read,
            )
            .await
            .map_err(bridge_error)?;
        inner.revision.send_if_modified(|seen| {
            let moved = seen.0 != revision;
            seen.0 = revision;
            moved
        });
        if !inner
            .marked
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            inner.services.playbacks.served_over_http(&inner.handle);
        }
        Ok(read)
    }

    /// A relayed read was answered at the paired server's playback's
    /// `revision`: one other than the last read's is a change of the
    /// playback for every read open ([`Source::changes`]). The paired
    /// server's playback started again (a resume behind this server's
    /// back), maybe of another file, and what follows is not what came
    /// before's continuation.
    fn answered_at(&self, revision: u64) {
        if origin_moved(&mut self.0.origin.lock(), revision) {
            self.0.revision.send_modify(|seen| seen.1 += 1);
        }
    }

    async fn range(&self) -> Result<RangeOf, BridgeError> {
        self.using(|p| (p.revision, RangeOf::of(p))).await
    }

    /// The paired server the playback plays from, when it is played
    /// through this one (P8-04): its reads are that server's.
    async fn remote(&self) -> Result<Option<Arc<dyn RemoteOrigin>>, BridgeError> {
        self.using(|p| (p.revision, p.remote.clone())).await
    }

    /// The playback's conversion; none any more is a token for the plan
    /// it had: ended, and the client asks for another.
    async fn conversion(&self) -> Result<Arc<Conversion>, BridgeError> {
        self.range().await?.conversion.ok_or(BridgeError::Expired)
    }

    fn media_read(
        &self,
        offset: u64,
        length: u64,
        segment: Option<u32>,
        variant: u32,
    ) -> MediaRead {
        MediaRead {
            session: self.0.session.clone(),
            handle: self.0.handle.clone(),
            offset,
            length,
            epoch: 0,
            segment,
            variant,
        }
    }

    /// Segment `n` of `variant` from `offset`, its file open where the
    /// bytes start.
    async fn open(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<ServerSegment, BridgeError> {
        let read = self.media_read(offset, length, Some(n), variant);
        let playbacks = &self.0.services.playbacks;
        if let Some(remote) = self.remote().await? {
            let OriginRead {
                length,
                size,
                complete,
                epoch,
                stream,
                revision,
                relayed,
            } = remote.read(&read).await.map_err(origin_bridge_error)?;
            self.answered_at(revision);
            // A segment is held whole before it goes on: counted so.
            relayed.add(length);
            playbacks.read(&self.0.handle, offset, length, Some(n));
            return Ok(ServerSegment {
                source: self.clone(),
                variant,
                n,
                file: Box::new(Stalling::new(stream, ORIGIN_STALL)),
                left: length,
                sent: length,
                size,
                complete,
                epoch,
                end: offset + length,
            });
        }
        let conversion = self.conversion().await?;
        let (file, reply) = self
            .0
            .services
            .vod()
            .converted_range(&conversion, &read)
            .await
            .map_err(bridge_error)?;
        playbacks.read(&self.0.handle, offset, reply.sent, Some(n));
        Ok(ServerSegment {
            source: self.clone(),
            variant,
            n,
            file: Box::new(file),
            left: reply.sent,
            sent: reply.sent,
            size: reply.size,
            complete: reply.complete,
            epoch: reply.epoch,
            end: offset + reply.sent,
        })
    }
}

impl Source for ServerSource {
    type Snapshot = (u64, u64);
    type Segment = ServerSegment;

    fn changes(&self) -> watch::Receiver<(u64, u64)> {
        self.0.revision.subscribe()
    }

    /// A re-plan keeps the handle, and the token serves the handle.
    fn replanned(&self) -> bool {
        false
    }

    /// [`Self::read_stream`], gathered whole.
    async fn read(&self, offset: u64, length: u64) -> Result<Vec<u8>, BridgeError> {
        let mut read = self.read_stream(offset, length).await?;
        // As `read_all`: no length sizes the buffer alone.
        let mut bytes = Vec::with_capacity(read.sent().min(spoolframe_protocol::MAX_READ) as usize);
        while let Some(piece) = read.next().await? {
            bytes.extend_from_slice(&piece);
        }
        Ok(bytes)
    }

    /// The paired server's answer as it arrives (P8-04), or the file's
    /// range as it is read, each piece handed on as it comes. What of it
    /// was handed on is the playback's read (its chart, its first media),
    /// once: all of it, or the part before it failed or was dropped (a
    /// resumed range's first answer, cut by the link); a range read ahead
    /// and never reached handed nothing on, and is not. A relayed
    /// answer's bytes are counted as they are handed on.
    async fn read_stream(&self, offset: u64, length: u64) -> Result<FileRead, BridgeError> {
        let read = self.media_read(offset, length, None, 0);
        let (file, sent, counted): (Box<dyn tokio::io::AsyncRead + Send + Unpin>, u64, _) =
            if let Some(remote) = self.remote().await? {
                let relayed = remote.read(&read).await.map_err(origin_bridge_error)?;
                self.answered_at(relayed.revision);
                (
                    Box::new(Stalling::new(relayed.stream, ORIGIN_STALL)),
                    relayed.length,
                    Some(relayed.relayed),
                )
            } else {
                let range = self.range().await?;
                if range.conversion.is_some() {
                    // Planned again into a conversion: this token's file is gone.
                    return Err(BridgeError::Expired);
                }
                let (file, reply) = direct_range(&range, &read).await.map_err(bridge_error)?;
                (Box::new(file), reply.sent, None)
            };
        let source = self.clone();
        let served = move |read: u64| {
            source
                .0
                .services
                .playbacks
                .read(&source.0.handle, offset, read, None);
        };
        Ok(FileRead::new(sent, pieces(file, sent, counted, served)))
    }

    async fn manifest(&self, kind: ManifestKind, variant: u32) -> Result<String, BridgeError> {
        let kind = match kind {
            ManifestKind::Multivariant => spoolframe_protocol::ManifestKind::Multivariant,
            ManifestKind::Media => spoolframe_protocol::ManifestKind::Media,
            ManifestKind::Subtitles => spoolframe_protocol::ManifestKind::Subtitles,
        };
        if let Some(remote) = self.remote().await? {
            return remote
                .manifest(kind, variant)
                .await
                .map_err(origin_bridge_error);
        }
        let conversion = self.conversion().await?;
        spoolframe_services::vod::local_manifest(Some(&conversion), kind, variant)
            .await
            .ok_or(BridgeError::NotFound)
    }

    async fn read_segment(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, BridgeError> {
        let segment = self.open(variant, n, offset, length).await?;
        let (size, complete, epoch) = (segment.size, segment.complete, segment.epoch);
        let bytes = read_all(segment.file, segment.left).await?;
        Ok(Chunk {
            bytes,
            size,
            complete,
            epoch,
        })
    }

    async fn segment_stream(
        &self,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<ServerSegment, BridgeError> {
        self.open(variant, n, offset, length).await
    }

    async fn read_subtitle_segment(&self, n: u32) -> Result<Subtitle, BridgeError> {
        if let Some(remote) = self.remote().await? {
            let bytes = remote
                .subtitle_segment(n)
                .await
                .map_err(origin_bridge_error)?;
            return Ok(Subtitle { bytes });
        }
        let (conversion, subtitle): (Option<Arc<Conversion>>, Option<Sidecar>) = self
            .using(|p| (p.revision, (p.conversion.clone(), p.subtitle.clone())))
            .await?;
        let bytes =
            spoolframe_services::vod::local_subtitle_segment(conversion.as_deref(), subtitle, n)
                .await
                .map_err(bridge_error)?;
        Ok(Subtitle { bytes })
    }
}

/// One answer for a segment, read from its file piece by piece.
pub struct ServerSegment {
    source: ServerSource,
    variant: u32,
    n: u32,
    /// The segment's file, or a paired server's answer as it arrives
    /// (P8-04).
    file: Box<dyn tokio::io::AsyncRead + Send + Sync + Unpin>,
    /// Of `sent`, the bytes not yet handed on.
    left: u64,
    sent: u64,
    size: u64,
    complete: bool,
    epoch: u32,
    /// Where in the segment this answer ends.
    end: u64,
}

impl Segment for ServerSegment {
    fn sent(&self) -> u64 {
        self.sent
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn complete(&self) -> bool {
        self.complete
    }

    fn epoch(&self) -> u32 {
        self.epoch
    }

    async fn next(&mut self) -> Result<Option<Vec<u8>>, BridgeError> {
        if self.left == 0 {
            return Ok(None);
        }
        let want = self.left.min(PIECE);
        let mut piece = Vec::with_capacity(want as usize);
        let got = (&mut self.file)
            .take(want)
            .read_to_end(&mut piece)
            .await
            .map_err(|e| BridgeError::Other(format!("cannot read a segment: {e}")))?;
        if got == 0 {
            return Err(BridgeError::Other("a segment ended short".into()));
        }
        self.left -= got as u64;
        Ok(Some(piece))
    }

    async fn reopen(&self, length: u64) -> Result<Self, BridgeError> {
        let next = self
            .source
            .open(self.variant, self.n, self.end, length)
            .await?;
        if next.epoch != self.epoch {
            return Err(BridgeError::Restarted { epoch: next.epoch });
        }
        Ok(next)
    }
}

/// The `sent` bytes `file` is open at, whole: a file shorter than the
/// range read said is an error, not a short answer.
async fn read_all(
    file: impl tokio::io::AsyncRead + Unpin,
    sent: u64,
) -> Result<Vec<u8>, BridgeError> {
    // Room for no more than a read may be, whatever `sent` says. A
    // paired server's length for a proxied play is held to its read
    // before it gets here (`within_read`, F8-01); this is the defence
    // behind it, so no length sizes the buffer alone.
    let mut bytes = Vec::with_capacity(sent.min(spoolframe_protocol::MAX_READ) as usize);
    file.take(sent)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| BridgeError::Other(format!("cannot read the playback: {e}")))?;
    if (bytes.len() as u64) < sent {
        return Err(BridgeError::Other("the playback's file ended short".into()));
    }
    Ok(bytes)
}

/// The `sent` bytes `file` is open at, piece by piece as they are read:
/// each what one read brought, at most [`PIECE`]. `served` is called once,
/// with how many were handed on: all `sent` once the last was read, or
/// those before the pieces failed or were dropped, if any. Each piece is
/// added to `counted` as it is handed on. A file shorter than `sent` ends
/// them with an error, as in [`read_all`].
fn pieces(
    file: impl tokio::io::AsyncRead + Send + Unpin + 'static,
    sent: u64,
    counted: Option<Arc<crate::metrics::Counter>>,
    served: impl FnOnce(u64) + Send + 'static,
) -> impl futures_util::Stream<Item = Result<bytes::Bytes, BridgeError>> + Send + 'static {
    /// `served`, called with what was handed on when it is dropped.
    struct Served<F: FnOnce(u64)> {
        served: Option<F>,
        handed: u64,
    }
    impl<F: FnOnce(u64)> Drop for Served<F> {
        fn drop(&mut self) {
            if let Some(served) = self.served.take()
                && self.handed > 0
            {
                served(self.handed);
            }
        }
    }
    let mut served = Served {
        served: Some(served),
        handed: 0,
    };
    if sent == 0
        && let Some(served) = served.served.take()
    {
        // Nothing to read: served as it is answered, as a whole read was.
        served(0);
    }
    futures_util::stream::try_unfold(
        (file, sent, served, counted),
        move |(mut file, left, mut served, counted)| async move {
            if left == 0 {
                return Ok(None);
            }
            let mut piece = bytes::BytesMut::with_capacity(left.min(PIECE) as usize);
            let got = (&mut file)
                .take(left.min(PIECE))
                .read_buf(&mut piece)
                .await
                .map_err(|e| BridgeError::Other(format!("cannot read the playback: {e}")))?;
            if got == 0 {
                return Err(BridgeError::Other("the playback's file ended short".into()));
            }
            if let Some(counted) = &counted {
                counted.add(got as u64);
            }
            served.handed += got as u64;
            let left = left - got as u64;
            if left == 0
                && let Some(served) = served.served.take()
            {
                served(sent);
            }
            Ok(Some((piece.freeze(), (file, left, served, counted))))
        },
    )
}

/// The paired server's playback, last seen at `seen`, answered a read at
/// `now`: whether it moved to another revision since a read before. The
/// first read moves nothing.
fn origin_moved(seen: &mut Option<u64>, now: u64) -> bool {
    let moved = seen.is_some_and(|seen| seen != now);
    *seen = Some(now);
    moved
}

/// What the HTTP side makes of a read's error: a player is told a
/// playback is gone (`410`), not there (`404`), not ready (`503`), or the
/// rest (`502`).
fn bridge_error(error: PlaybackError) -> BridgeError {
    match error {
        PlaybackError::Restarted { epoch } => BridgeError::Restarted { epoch },
        PlaybackError::TextNotReady { done_percent } => BridgeError::NotReady { done_percent },
        PlaybackError::Refused(Refusal::Stopped) => BridgeError::Stopped,
        // Its session ended: as gone for this token as an idled-out one.
        PlaybackError::Refused(Refusal::Expired | Refusal::SignedOut | Refusal::NotYours) => {
            BridgeError::Expired
        }
        PlaybackError::NotFound(_) => BridgeError::NotFound,
        // The media file changed: asking again would only hear it again.
        PlaybackError::Unavailable(message) => BridgeError::Unavailable(message),
        other => BridgeError::Other(other.to_string()),
    }
}

/// [`bridge_error`] of what a paired server answered (P8-04): its own
/// error, said in the client protocol, as that would be told; else as its
/// playback there ended.
fn origin_bridge_error(error: OriginError) -> BridgeError {
    if let Some(answered) = error.detail::<Error>() {
        return wire_bridge_error(answered.clone());
    }
    match error.ended {
        Some(OriginEnd::Stopped) => BridgeError::Stopped,
        Some(OriginEnd::Expired | OriginEnd::Unauthenticated | OriginEnd::Offline) => {
            BridgeError::Expired
        }
        None => BridgeError::Other(error.to_string()),
    }
}

/// [`bridge_error`] of a paired server's error in the client protocol.
fn wire_bridge_error(error: Error) -> BridgeError {
    match error {
        Error::PlaybackRestarted { epoch } => BridgeError::Restarted { epoch },
        Error::SubtitleNotReady { done_percent } => BridgeError::NotReady { done_percent },
        Error::SubtitleChanged => BridgeError::NotReady { done_percent: 0 },
        Error::PlaybackStopped => BridgeError::Stopped,
        // Its session ended: as gone for this token as an idled-out one.
        Error::PlaybackExpired | Error::Unauthenticated => BridgeError::Expired,
        Error::NotFound { .. } => BridgeError::NotFound,
        // The media file changed, the paired server refused: asking
        // again would only hear it again.
        Error::Unavailable { message } => BridgeError::Unavailable(message),
        other => BridgeError::Other(other.to_string()),
    }
}

impl PlaybackUrls for HttpPlayback {
    fn url(
        &self,
        handle: &PlaybackHandle,
        playback: &Playback,
        lan: Option<IpAddr>,
        interfaces: &[crate::announce::Interface],
    ) -> Result<String, HttpPlaybackRefusal> {
        HttpPlayback::url(self, handle, playback, lan, interfaces)
    }

    fn holds(&self, handle: &str) -> bool {
        HttpPlayback::holds(self, handle)
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;
    use crate::announce::Interface;

    fn interface(name: &str, addrs: &[&str]) -> Interface {
        Interface {
            name: name.to_owned(),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    /// A host on a dual-stack LAN, with a docker bridge and loopback.
    fn host() -> Vec<Interface> {
        vec![
            interface("lo", &["127.0.0.1", "::1"]),
            interface("eth0", &["192.168.1.10", "fe80::1", "2603:6000::10"]),
            interface("docker0", &["172.17.0.1"]),
        ]
    }

    #[test]
    fn a_v4_port_names_an_ipv6_client_a_v4_address_of_its_interface() {
        let host = host_for(Bound::AnyV4, ip("2603:6000::10"), None, &host());
        assert_eq!(host, Ok("192.168.1.10".to_owned()));
    }

    #[test]
    fn a_v4_port_names_an_ipv4_client_the_address_it_reached() {
        let host = host_for(Bound::AnyV4, ip("172.17.0.1"), None, &host());
        assert_eq!(host, Ok("172.17.0.1".to_owned()));
    }

    #[test]
    fn with_no_v4_on_the_interface_a_private_one_of_another_is_named() {
        let interfaces = vec![
            interface("lo", &["127.0.0.1"]),
            interface("docker0", &["172.17.0.1"]),
            interface("wan0", &["203.0.113.5"]),
            interface("eth1", &["fd00::10"]),
            interface("eth0", &["10.0.0.2"]),
        ];
        let host = host_for(Bound::AnyV4, ip("fd00::10"), None, &interfaces);
        assert_eq!(host, Ok("10.0.0.2".to_owned()));
    }

    #[test]
    fn with_no_v4_to_name_the_url_is_refused() {
        let interfaces = vec![
            interface("lo", &["127.0.0.1"]),
            interface("eth0", &["2603:6000::10", "fe80::1"]),
            interface("wan0", &["203.0.113.5"]),
        ];
        let host = host_for(Bound::AnyV4, ip("2603:6000::10"), None, &interfaces);
        assert_eq!(host, Err(HttpPlaybackRefusal::NoAddress));
    }

    #[test]
    fn a_port_on_one_address_names_it_whatever_the_client_reached() {
        let one = Bound::One("192.168.1.10".parse().unwrap());
        assert_eq!(
            host_for(one, ip("2603:6000::10"), None, &host()),
            Ok("192.168.1.10".to_owned())
        );
        let one = Bound::One("2603:6000::10".parse().unwrap());
        assert_eq!(
            host_for(one, ip("192.168.1.10"), None, &host()),
            Ok("[2603:6000::10]".to_owned())
        );
    }

    #[test]
    fn a_dual_stack_port_names_the_address_reached() {
        let any = Bound::AnyV6 { v6_only: false };
        assert_eq!(
            host_for(any, ip("2603:6000::10"), None, &host()),
            Ok("[2603:6000::10]".to_owned())
        );
        assert_eq!(
            host_for(any, ip("192.168.1.10"), None, &host()),
            Ok("192.168.1.10".to_owned())
        );
    }

    #[test]
    fn a_v6_only_port_names_an_ipv4_client_a_v6_address_of_its_interface() {
        let only = Bound::AnyV6 { v6_only: true };
        assert_eq!(
            host_for(only, ip("192.168.1.10"), None, &host()),
            Ok("[2603:6000::10]".to_owned())
        );
        let interfaces = vec![interface("eth0", &["192.168.1.10", "fe80::1"])];
        assert_eq!(
            host_for(only, ip("192.168.1.10"), None, &interfaces),
            Err(HttpPlaybackRefusal::NoAddress)
        );
    }

    #[test]
    fn off_the_lan_the_address_set_is_named_or_none() {
        assert_eq!(
            host_for(Bound::AnyV4, None, Some("tv.example"), &host()),
            Ok("tv.example".to_owned())
        );
        assert_eq!(
            host_for(Bound::AnyV4, None, None, &host()),
            Err(HttpPlaybackRefusal::RelayOnly)
        );
    }

    #[tokio::test]
    async fn the_bound_is_read_from_the_socket() {
        let v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(
            Bound::of(v4.local_addr().unwrap(), false),
            Bound::One("127.0.0.1".parse().unwrap())
        );
        let Ok(v6) = TcpListener::bind("[::]:0").await else {
            return; // No IPv6 here.
        };
        let only = v6_only(&v6).unwrap();
        let expected = std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
            .map(|s| s.trim() == "1")
            .unwrap_or(only);
        assert_eq!(only, expected);
        assert_eq!(
            Bound::of(v6.local_addr().unwrap(), only),
            Bound::AnyV6 { v6_only: only }
        );
    }

    /// What [`pieces`] hands on of a slow source, and what it called
    /// served (`u64::MAX`: nothing yet).
    fn slow_pieces(
        sent: u64,
    ) -> (
        tokio::io::DuplexStream,
        impl futures_util::Stream<Item = Result<bytes::Bytes, BridgeError>>,
        Arc<std::sync::atomic::AtomicU64>,
    ) {
        let (source, file) = tokio::io::duplex(1 << 20);
        let served = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let flag = served.clone();
        let pieces = pieces(file, sent, None, move |read| {
            flag.store(read, std::sync::atomic::Ordering::Release);
        });
        (source, pieces, served)
    }

    fn served_of(served: &std::sync::atomic::AtomicU64) -> Option<u64> {
        Some(served.load(std::sync::atomic::Ordering::Acquire)).filter(|n| *n != u64::MAX)
    }

    /// A paired server's playback moving to another revision between two
    /// relayed reads is a change; its first read, or the same revision
    /// again, is not.
    #[test]
    fn only_a_revision_moved_between_relayed_reads_is_a_change() {
        let mut seen = None;
        let moved: Vec<bool> = [4, 4, 5, 5]
            .into_iter()
            .map(|now| origin_moved(&mut seen, now))
            .collect();
        assert_eq!(moved, [false, false, true, false]);
    }

    /// Each piece of a relayed answer is counted as it is handed on: one
    /// given up part-way counts what went, not what it said.
    #[tokio::test]
    async fn relayed_bytes_are_counted_as_they_go_on() {
        use futures_util::StreamExt as _;
        use tokio::io::AsyncWriteExt as _;
        let (mut source, file) = tokio::io::duplex(1 << 20);
        let counted = Arc::new(crate::metrics::Counter::default());
        let pieces = pieces(file, 4096, Some(counted.clone()), |_| {});
        let mut pieces = Box::pin(pieces);
        source.write_all(&[7; 1000]).await.unwrap();
        pieces.next().await.unwrap().unwrap();
        drop(pieces);
        assert_eq!(counted.get(), 1000);
    }

    #[tokio::test]
    async fn a_range_s_first_bytes_go_on_before_the_rest_is_read() {
        use futures_util::StreamExt as _;
        use tokio::io::AsyncWriteExt as _;
        let (mut source, pieces, served) = slow_pieces(4096);
        let mut pieces = std::pin::pin!(pieces);
        source.write_all(&[7; 1000]).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), pieces.next())
            .await
            .expect("the first bytes, with the rest not yet sent")
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), &[7; 1000][..]);
        assert_eq!(served_of(&served), None);
        source.write_all(&[8; 3096]).await.unwrap();
        let mut rest = Vec::new();
        while let Some(piece) = pieces.next().await {
            rest.extend_from_slice(&piece.unwrap());
        }
        assert_eq!(rest, vec![8; 3096]);
        assert_eq!(served_of(&served), Some(4096));
    }

    /// Dropped part-way (the player sought, or the link failed and the
    /// range is read on), the pieces stop the read, and what was handed
    /// on is served: a resumed range's first answer counts for its part.
    #[tokio::test]
    async fn dropped_pieces_stop_the_read_and_serve_what_went() {
        use futures_util::StreamExt as _;
        use tokio::io::AsyncWriteExt as _;
        let (mut source, pieces, served) = slow_pieces(4096);
        let mut pieces = Box::pin(pieces);
        source.write_all(&[7; 1000]).await.unwrap();
        pieces.next().await.unwrap().unwrap();
        drop(pieces);
        let write = source.write_all(&[8; 3096]).await;
        assert_eq!(
            write.map_err(|e| e.kind()),
            Err(std::io::ErrorKind::BrokenPipe)
        );
        assert_eq!(served_of(&served), Some(1000));
    }

    #[tokio::test]
    async fn a_source_that_ends_short_fails_the_pieces_serving_what_went() {
        use futures_util::StreamExt as _;
        use tokio::io::AsyncWriteExt as _;
        let (mut source, pieces, served) = slow_pieces(4096);
        let mut pieces = std::pin::pin!(pieces);
        source.write_all(&[7; 1000]).await.unwrap();
        drop(source);
        assert_eq!(pieces.next().await.unwrap().unwrap().len(), 1000);
        assert!(matches!(
            pieces.next().await,
            Some(Err(BridgeError::Other(_)))
        ));
        // Served as it fails: the failed read's state goes with it.
        assert_eq!(served_of(&served), Some(1000));
    }

    /// F8-01's defence behind `within_read`: the length a read is said
    /// to have never sizes its buffer alone. Were a huge one to get past
    /// the check, `u64::MAX` with nothing sent ends short, rather than
    /// panicking (or aborting the process) on the allocation.
    #[tokio::test]
    async fn a_huge_length_past_the_check_sizes_no_buffer_and_ends_short() {
        let read = read_all(tokio::io::empty(), u64::MAX).await;
        assert!(matches!(read, Err(BridgeError::Other(_))));
    }
}
