//! Independent SDK test transport. No server or platform-client dependencies.
use crate::{
    Chunk, ManagedPlayback, Playback, PlaybackBackend, PlaybackChange, PlaybackOptions, SdkError,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use spoolframe_protocol::{PlaybackHandle, PlaybackPlan, Selection};
use spoolframe_types::{Container, Delivery, MediaId, MediaKind, Namespace};
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    })
}
pub fn ready<T>(future: impl Future<Output = T>) -> T {
    runtime().block_on(future)
}
pub fn thread_spawn() -> crate::reader::Spawn {
    Arc::new(|future| {
        runtime().spawn(future);
    })
}
pub fn media_file(name: &str, len: usize) -> (spoolframe_test_dir::TestDir, PathBuf, Vec<u8>) {
    let dir = spoolframe_test_dir::TestDir::new_blocking(name);
    let path = dir.join("media");
    let bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
    std::fs::write(&path, &bytes).unwrap();
    (dir, path, bytes)
}
pub fn direct_plan() -> PlaybackPlan {
    PlaybackPlan::Direct {
        container: Container::Matroska,
        video: None,
        audio: None,
        subtitle: None,
        source_codec: None,
    }
}
/// What [`media_file`] writes, `len` bytes of it from `from`: the bytes
/// of a [`FakeClient::pattern`] file too.
pub fn pattern(from: u64, len: u64) -> Vec<u8> {
    (from..from + len).map(|i| (i % 251) as u8).collect()
}

/// How much of a body a [`SimLink`] or a [`Gate`] lets through at once:
/// as much as `BodyStream::next` hands on.
pub const PIECE: u64 = 64 << 10;

/// A link of `rate` bytes a second with a round trip of `rtt`, shared by
/// every read on it as a QUIC connection's streams share one path: each
/// piece of a body takes the link to itself for its time, so bodies on
/// the link at once take turns, piece by piece.
pub struct SimLink {
    rate: f64,
    rtt: Duration,
    free_at: Mutex<tokio::time::Instant>,
}

impl SimLink {
    pub fn new(bits_per_second: f64, rtt: Duration) -> Arc<Self> {
        Arc::new(Self {
            rate: bits_per_second / 8.0,
            rtt,
            free_at: Mutex::new(tokio::time::Instant::now()),
        })
    }

    /// Waits while `len` bytes cross, after what is on the link already.
    async fn carry(&self, len: u64) {
        let done = {
            let mut free_at = self.free_at.lock();
            let start = (*free_at).max(tokio::time::Instant::now());
            *free_at = start + Duration::from_secs_f64(len as f64 / self.rate);
            *free_at
        };
        tokio::time::sleep_until(done).await;
    }
}

/// Holds every body back after its first `allowed` bytes until a test
/// lets more through: what a read does with a block part here shows.
#[derive(Clone)]
pub struct Gate(Arc<tokio::sync::watch::Sender<u64>>);

impl Gate {
    pub fn new(allowed: u64) -> Self {
        Self(Arc::new(tokio::sync::watch::channel(allowed).0))
    }

    /// Lets each body through to its first `allowed` bytes.
    pub fn allow(&self, allowed: u64) {
        self.0.send_replace(allowed);
    }

    /// Waits until a body may have `bytes` of it through.
    async fn reach(&self, bytes: u64) {
        let mut allowed = self.0.subscribe();
        let _ = allowed.wait_for(|allowed| *allowed >= bytes).await;
    }
}

/// The test file's bytes: a file's, or the pattern's for a size no test
/// should write out.
enum Content {
    File(Vec<u8>),
    Pattern(u64),
}

impl Content {
    fn len(&self) -> u64 {
        match self {
            Self::File(bytes) => bytes.len() as u64,
            Self::Pattern(len) => *len,
        }
    }

    fn range(&self, from: u64, to: u64) -> Vec<u8> {
        match self {
            Self::File(bytes) => bytes[from as usize..to as usize].to_vec(),
            Self::Pattern(_) => pattern(from, to - from),
        }
    }
}

pub struct TestProfile;
pub struct FakeClient {
    path: Option<PathBuf>,
    pattern: u64,
    limit: u64,
    grow: Option<u64>,
    meter: Option<Arc<crate::LinkMeter>>,
    link: Option<Arc<SimLink>>,
    gate: Option<Gate>,
    start_gate: Option<Gate>,
    open_gate: Option<Gate>,
    end_at: Option<u64>,
    breaks: Vec<Option<u64>>,
}
impl FakeClient {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: Some(path.unwrap()),
            pattern: 0,
            limit: u64::MAX,
            grow: None,
            meter: None,
            link: None,
            gate: None,
            start_gate: None,
            open_gate: None,
            end_at: None,
            breaks: Vec::new(),
        }
    }
    /// A file of `len` bytes of [`pattern`], made as it is read.
    pub fn pattern(len: u64) -> Self {
        Self {
            path: None,
            pattern: len,
            ..Self::new(Some(PathBuf::new()))
        }
    }
    /// Reads cross `link`, which they share.
    pub fn with_link(mut self, link: Arc<SimLink>) -> Self {
        self.link = Some(link);
        self
    }
    /// Reads' bodies wait at `gate`.
    pub fn with_gate(mut self, gate: Gate) -> Self {
        self.gate = Some(gate);
        self
    }
    /// The `n`th start of a playback waits until `gate` allows `n`.
    pub fn with_start_gate(mut self, gate: Gate) -> Self {
        self.start_gate = Some(gate);
        self
    }
    /// Opening a read waits until `gate` allows 1: a slow open.
    pub fn with_open_gate(mut self, gate: Gate) -> Self {
        self.open_gate = Some(gate);
        self
    }
    /// The server sends nothing past `end`, though the file is longer:
    /// a read from there answers with no bytes.
    pub fn ending_at(mut self, end: u64) -> Self {
        self.end_at = Some(end);
        self
    }
    /// The streamed bodies, in turn, break with a lost connection after
    /// so many bytes (`None`: that body is whole); the last entry holds
    /// for every body after it.
    pub fn with_breaks(mut self, breaks: Vec<Option<u64>>) -> Self {
        self.breaks = breaks;
        self
    }
    /// A link measured by `meter`, which `LimitPlayback` plans for: it
    /// becomes a progressive conversion, epoch 1.
    pub fn with_meter(mut self, meter: Arc<crate::LinkMeter>) -> Self {
        self.meter = Some(meter);
        self
    }
    pub fn with_read_limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }
    pub fn converting(mut self, grow: u64) -> Self {
        self.grow = Some(grow);
        self
    }
    pub fn profile(_name: &str) -> TestProfile {
        TestProfile
    }
    pub fn session(&self, _: &TestProfile) -> Result<Arc<TestBackend>, SdkError> {
        Ok(Arc::new(TestBackend {
            wire: Arc::new(Wire {
                bytes: match &self.path {
                    Some(path) => Content::File(std::fs::read(path).unwrap()),
                    None => Content::Pattern(self.pattern),
                },
                limit: self.limit,
                link: self.link.clone(),
                gate: self.gate.clone(),
                end_at: self.end_at,
            }),
            bodies: Arc::default(),
            start_gate: self.start_gate.clone(),
            open_gate: self.open_gate.clone(),
            sent: Mutex::default(),
            breaks: Mutex::new(self.breaks.clone()),
            opens: Mutex::default(),
            asked: Mutex::default(),
            grow: self.grow,
            meter: self.meter.clone(),
            limits: Mutex::default(),
            fail_next_limit: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(TestState::default()),
        }))
    }
}
#[derive(Default)]
struct TestState {
    next: u64,
    handles: HashMap<String, (u32, u64)>,
}
/// What a read crosses: the file, the read limit, the link and the gate.
struct Wire {
    bytes: Content,
    limit: u64,
    link: Option<Arc<SimLink>>,
    gate: Option<Gate>,
    /// Nothing is sent past it.
    end_at: Option<u64>,
}

pub struct TestBackend {
    wire: Arc<Wire>,
    /// Read bodies still on their way: one given up on is dropped.
    pub bodies: Arc<std::sync::atomic::AtomicUsize>,
    start_gate: Option<Gate>,
    open_gate: Option<Gate>,
    /// The progress (`progress:<ms>`) and stops (`stop:<handle>`) sent.
    pub sent: Mutex<Vec<String>>,
    /// Where each streamed body, in turn, breaks ([`FakeClient::with_breaks`]).
    breaks: Mutex<Vec<Option<u64>>>,
    /// The offsets streamed reads were opened at, in order.
    pub opens: Mutex<Vec<u64>>,
    /// The same reads' offsets and lengths.
    pub asked: Mutex<Vec<(u64, u64)>>,
    grow: Option<u64>,
    meter: Option<Arc<crate::LinkMeter>>,
    /// The link rates `limit` was asked for.
    pub limits: Mutex<Vec<u64>>,
    /// The next `limit` fails with [`SdkError::Busy`].
    pub fail_next_limit: std::sync::atomic::AtomicBool,
    state: Mutex<TestState>,
}
/// A read's body as the link and the gate let it through, piece by piece.
struct Body {
    wire: Arc<Wire>,
    at: u64,
    from: u64,
    to: u64,
    /// The body breaks with a lost connection after this many bytes.
    breaks_after: Option<u64>,
    _counted: Counted,
}

/// One body on its way, in [`TestBackend::bodies`] until dropped.
struct Counted(Arc<std::sync::atomic::AtomicUsize>);

impl Counted {
    fn new(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Body {
    async fn next(&mut self) -> Result<Option<Vec<u8>>, SdkError> {
        if self.at >= self.to {
            return Ok(None);
        }
        let mut end = (self.at + PIECE).min(self.to);
        if let Some(after) = self.breaks_after {
            if self.at >= self.from + after {
                return Err(SdkError::Unreachable("connection lost".into()));
            }
            end = end.min(self.from + after);
        }
        if let Some(gate) = &self.wire.gate {
            gate.reach(end - self.from).await;
        }
        if let Some(link) = &self.wire.link {
            if self.at == self.from {
                tokio::time::sleep(link.rtt).await;
            }
            link.carry(end - self.at).await;
        }
        let piece = self.wire.bytes.range(self.at, end);
        self.at = end;
        Ok(Some(piece))
    }
}

impl TestBackend {
    /// What a read of `n` bytes from `o` answers with: within the file,
    /// and no more than the read limit.
    fn span(&self, o: u64, n: u64) -> (u64, u64) {
        let len = self
            .wire
            .bytes
            .len()
            .min(self.wire.end_at.unwrap_or(u64::MAX));
        let from = o.min(len);
        (
            from,
            o.saturating_add(n.min(self.wire.limit)).min(len).max(from),
        )
    }

    /// How many playbacks were started.
    pub fn starts(&self) -> u64 {
        self.state.lock().next
    }

    fn body(&self, from: u64, to: u64) -> Body {
        self.body_breaking(from, to, None)
    }

    fn body_breaking(&self, from: u64, to: u64, breaks_after: Option<u64>) -> Body {
        Body {
            wire: self.wire.clone(),
            at: from,
            from,
            to,
            breaks_after,
            _counted: Counted::new(&self.bodies),
        }
    }

    fn playback(&self, handle: PlaybackHandle, epoch: u32) -> Playback {
        Playback {
            handle,
            epoch,
            size: if self.grow.is_some() {
                0
            } else {
                self.wire.bytes.len()
            },
            chosen: None,
            markers: vec![],
            duration: None,
            plan: if self.grow.is_some() {
                PlaybackPlan::Converted {
                    delivery: Delivery::Progressive,
                    container: Container::Matroska,
                    video: None,
                    audio: None,
                    subtitle: None,
                    ladder: Vec::new(),
                    reasons: vec![],
                    source_codec: None,
                }
            } else {
                direct_plan()
            },
            wan: None,
            seen_path: None,
        }
    }
    pub async fn start_playback(
        &self,
        item: &MediaId,
        selection: Option<Selection>,
        start: Option<Duration>,
    ) -> Result<Playback, SdkError> {
        self.start(
            item,
            selection,
            PlaybackOptions {
                start,
                ..Default::default()
            },
        )
        .await
    }
    pub async fn seek_playback(
        &self,
        handle: &PlaybackHandle,
        position: Duration,
    ) -> Result<u32, SdkError> {
        self.seek(handle, position).await
    }
    pub fn adopt(self: Arc<Self>, handle: PlaybackHandle, epoch: u32) -> ManagedPlayback {
        let _enter = runtime().enter();
        let p = self.playback(handle, epoch);
        ManagedPlayback::adopt(
            self,
            MediaId::new(Namespace::Plex, MediaKind::Movie, "1").unwrap(),
            None,
            PlaybackOptions::default(),
            p,
        )
    }
}
#[async_trait]
impl PlaybackBackend for TestBackend {
    async fn start(
        &self,
        _: &MediaId,
        _: Option<Selection>,
        _: PlaybackOptions,
    ) -> Result<Playback, SdkError> {
        let n = {
            let mut s = self.state.lock();
            s.next += 1;
            s.next
        };
        if let Some(gate) = &self.start_gate {
            gate.reach(n).await;
        }
        let handle = n.to_string();
        self.state.lock().handles.insert(handle.clone(), (0, 0));
        Ok(self.playback(PlaybackHandle::from(handle), 0))
    }
    async fn read(&self, h: &PlaybackHandle, o: u64, n: u64) -> Result<Vec<u8>, SdkError> {
        if !self.state.lock().handles.contains_key(h.as_str()) {
            return Err(SdkError::PlaybackExpired);
        }
        let (from, to) = self.span(o, n);
        let mut bytes = Vec::new();
        let mut body = self.body(from, to);
        while let Some(piece) = body.next().await? {
            bytes.extend_from_slice(&piece);
        }
        Ok(bytes)
    }
    /// The body as the link and the gate let it through, piece by piece.
    async fn open_read(
        &self,
        h: &PlaybackHandle,
        o: u64,
        n: u64,
    ) -> Result<crate::ChunkStream, SdkError> {
        if !self.state.lock().handles.contains_key(h.as_str()) {
            return Err(SdkError::PlaybackExpired);
        }
        if let Some(gate) = &self.open_gate {
            gate.reach(1).await;
        }
        self.opens.lock().push(o);
        self.asked.lock().push((o, n));
        let (from, to) = self.span(o, n);
        let breaks_after = {
            let mut breaks = self.breaks.lock();
            match breaks.len() {
                0 => None,
                1 => breaks[0],
                _ => breaks.remove(0),
            }
        };
        let body = self.body_breaking(from, to, breaks_after);
        let pieces = futures_util::stream::unfold(Some(body), |body| async move {
            let mut body = body?;
            match body.next().await {
                Ok(Some(piece)) => Some((Ok(piece), Some(body))),
                Ok(None) => None,
                // The stream ends with its error.
                Err(error) => Some((Err(error), None)),
            }
        });
        Ok(crate::ChunkStream::pieces(
            to - from,
            self.wire.bytes.len(),
            crate::session::Pieces(Box::pin(pieces)),
        ))
    }
    async fn read_chunk(
        &self,
        h: &PlaybackHandle,
        e: u32,
        o: u64,
        n: u64,
    ) -> Result<Chunk, SdkError> {
        let mut s = self.state.lock();
        let (epoch, written) = s
            .handles
            .get_mut(h.as_str())
            .ok_or(SdkError::PlaybackExpired)?;
        if *epoch != e {
            return Err(SdkError::PlaybackRestarted { epoch: *epoch });
        }
        *written = written
            .saturating_add(self.grow.unwrap_or(u64::MAX))
            .min(self.wire.bytes.len());
        let end = o.saturating_add(n).min(*written);
        let from = o.min(end);
        Ok(Chunk {
            bytes: self.wire.bytes.range(from, end),
            size: *written,
            complete: *written == self.wire.bytes.len(),
            epoch: *epoch,
        })
    }
    async fn seek(&self, h: &PlaybackHandle, _: Duration) -> Result<u32, SdkError> {
        let mut s = self.state.lock();
        let (epoch, written) = s
            .handles
            .get_mut(h.as_str())
            .ok_or(SdkError::PlaybackExpired)?;
        *epoch += 1;
        *written = 0;
        Ok(*epoch)
    }
    async fn subtitle(
        &self,
        _: &PlaybackHandle,
        _: Option<u32>,
        _: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        Err(SdkError::InvalidInput(
            "test transport has no subtitles".into(),
        ))
    }
    async fn progress(&self, _: &PlaybackHandle, at: Duration) -> Result<(), SdkError> {
        self.sent
            .lock()
            .push(format!("progress:{}", at.as_millis()));
        Ok(())
    }
    async fn stop(&self, h: &PlaybackHandle) -> Result<(), SdkError> {
        self.sent.lock().push(format!("stop:{}", h.as_str()));
        self.state.lock().handles.remove(h.as_str());
        Ok(())
    }
    fn link_meter(&self) -> Option<Arc<crate::LinkMeter>> {
        self.meter.clone()
    }
    async fn limit(
        &self,
        _: &PlaybackHandle,
        link_bitrate: u64,
        _: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        self.limits.lock().push(link_bitrate);
        if self
            .fail_next_limit
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(SdkError::Busy);
        }
        Ok(PlaybackChange {
            plan: PlaybackPlan::Converted {
                delivery: Delivery::Progressive,
                container: Container::Matroska,
                video: None,
                audio: None,
                subtitle: None,
                ladder: Vec::new(),
                reasons: vec![],
                source_codec: None,
            },
            size: 0,
            epoch: 1,
            wan: None,
            seen_path: None,
        })
    }
    fn shares(&self) -> Option<tokio::sync::broadcast::Receiver<crate::managed::PlaybackShare>> {
        None
    }
    async fn set_track_override(
        &self,
        _: &spoolframe_types::MediaId,
        _: spoolframe_protocol::Selection,
    ) -> Result<(), crate::SdkError> {
        Err(crate::SdkError::InvalidInput(
            "no track choices here".into(),
        ))
    }
    async fn read_subtitle(
        &self,
        _: &spoolframe_protocol::PlaybackHandle,
    ) -> Result<crate::Subtitle, crate::SdkError> {
        Err(crate::SdkError::InvalidInput(
            "no subtitle files here".into(),
        ))
    }
    fn subtitle_timings(
        &self,
    ) -> Option<(
        spoolframe_protocol::EndpointKey,
        tokio::sync::broadcast::Receiver<crate::SubtitleTimingEvent>,
    )> {
        None
    }
    fn route(&self) -> Option<crate::RemoteMode> {
        None
    }
}
