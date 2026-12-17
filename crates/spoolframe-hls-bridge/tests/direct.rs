//! Direct play over a real connection: a file's range streams from a
//! source whose answers arrive piece by piece, as the SDK's do.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::header::{CONTENT_LENGTH, CONTENT_RANGE, HOST, RANGE};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use spoolframe_hls_bridge::{
    Bridge, Chunk, Error, FileRead, Kind, ManifestKind, Segment, Source, Stream, Subtitle,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// What the bridge asks one read for at most (`resource::READ`).
const READ: u64 = 4 << 20;

/// What goes wrong with one answer.
#[derive(Clone, Copy, Default)]
struct Trouble {
    /// It fails after this many bytes.
    fail_after: Option<u64>,
    /// Before failing, the playback becomes another (a resume, a seek).
    change: bool,
    /// Before failing, the playback is planned again.
    replan: bool,
    /// It hands on this many bytes more than it said it would.
    extra: usize,
    /// It carries at most this many bytes, fewer than asked for.
    short: Option<u64>,
    /// Its failure is one reading again does not mend (the file changed
    /// on the server).
    permanent: bool,
    /// The playback changes while it is on its way, before it answers.
    change_on_open: bool,
}

#[derive(Default)]
struct Fake {
    file: Vec<u8>,
    piece: usize,
    /// The pause before each piece.
    delay: Duration,
    /// What each open gets, in order; none once they are used.
    troubles: Mutex<VecDeque<Trouble>>,
    /// Each open, as (offset, length).
    opens: Mutex<Vec<(u64, u64)>>,
    /// Answers open now, and the most ever open at once.
    live: AtomicUsize,
    most_live: AtomicUsize,
    /// Answers dropped before all their bytes were taken.
    given_up: AtomicUsize,
    changes: Option<watch::Sender<u32>>,
    replanned: AtomicBool,
    /// Its changes say which are of the file, as the SDK's do; else
    /// every one may be.
    files_only: AtomicBool,
    /// The file changed (another plan's, another size).
    file_changed: AtomicBool,
}

#[derive(Clone)]
struct Slow(Arc<Fake>);

impl Slow {
    fn new(file: Vec<u8>, piece: usize, delay: Duration) -> Self {
        Self(Arc::new(Fake {
            file,
            piece,
            delay,
            changes: Some(watch::channel(0).0),
            ..Fake::default()
        }))
    }

    fn troubles(self, troubles: Vec<Trouble>) -> Self {
        *self.0.troubles.lock() = troubles.into();
        self
    }

    fn opens(&self) -> Vec<(u64, u64)> {
        self.0.opens.lock().clone()
    }

    /// The playback becomes another, as a resume makes it.
    fn change(&self) {
        self.0.changes.as_ref().unwrap().send_modify(|n| *n += 1);
    }

    /// Its changes say which are of the file ([`Source::file_changed`]).
    fn files_only(self) -> Self {
        self.0.files_only.store(true, Ordering::SeqCst);
        self
    }

    /// The playback's file becomes another.
    fn change_file(&self) {
        self.0.file_changed.store(true, Ordering::SeqCst);
        self.change();
    }

    fn most_live(&self) -> usize {
        self.0.most_live.load(Ordering::SeqCst)
    }

    fn given_up(&self) -> usize {
        self.0.given_up.load(Ordering::SeqCst)
    }
}

/// One answer, open: it counts itself live until dropped.
struct Answer {
    source: Slow,
    bytes: Bytes,
    given: usize,
    trouble: Trouble,
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.source.0.live.fetch_sub(1, Ordering::SeqCst);
        if self.given < self.bytes.len() {
            self.source.0.given_up.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Answer {
    async fn next(&mut self) -> Result<Option<Bytes>, Error> {
        if self.given >= self.bytes.len() {
            return Ok(None);
        }
        if let Some(after) = self.trouble.fail_after
            && self.given as u64 >= after
        {
            if self.trouble.change {
                self.source
                    .0
                    .changes
                    .as_ref()
                    .unwrap()
                    .send_modify(|n| *n += 1);
            }
            if self.trouble.replan {
                self.source.0.replanned.store(true, Ordering::SeqCst);
            }
            if self.trouble.permanent {
                return Err(Error::Unavailable("the media file changed".into()));
            }
            return Err(Error::Other("the link dropped".into()));
        }
        tokio::time::sleep(self.source.0.delay).await;
        let mut end = (self.given + self.source.0.piece).min(self.bytes.len());
        if let Some(after) = self.trouble.fail_after {
            end = end.min(after as usize).max(self.given + 1);
        }
        let mut piece = self.bytes.slice(self.given..end).to_vec();
        self.given = end;
        if self.given == self.bytes.len() && self.trouble.extra > 0 {
            piece.extend(std::iter::repeat_n(b'!', self.trouble.extra));
        }
        Ok(Some(Bytes::from(piece)))
    }
}

impl Source for Slow {
    type Snapshot = u32;
    type Segment = NoSegment;

    fn changes(&self) -> watch::Receiver<u32> {
        self.0.changes.as_ref().expect("made with one").subscribe()
    }

    fn replanned(&self) -> bool {
        self.0.replanned.load(Ordering::SeqCst)
    }

    fn file_changed(&self, _: &u32) -> bool {
        !self.0.files_only.load(Ordering::SeqCst) || self.0.file_changed.load(Ordering::SeqCst)
    }

    /// Read whole, as the SDK's `read` gathers its streamed answer.
    async fn read(&self, offset: u64, length: u64) -> Result<Vec<u8>, Error> {
        let mut answer = self.read_stream(offset, length).await?;
        let mut bytes = Vec::new();
        while let Some(piece) = answer.next().await? {
            bytes.extend_from_slice(&piece);
        }
        Ok(bytes)
    }

    async fn read_stream(&self, offset: u64, length: u64) -> Result<FileRead, Error> {
        self.0.opens.lock().push((offset, length));
        let trouble = self.0.troubles.lock().pop_front().unwrap_or_default();
        if trouble.change_on_open {
            self.change();
        }
        let length = trouble.short.map_or(length, |short| length.min(short));
        let start = (offset as usize).min(self.0.file.len());
        let end = (start + length as usize).min(self.0.file.len());
        let live = self.0.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.most_live.fetch_max(live, Ordering::SeqCst);
        let answer = Answer {
            source: self.clone(),
            bytes: Bytes::copy_from_slice(&self.0.file[start..end]),
            given: 0,
            trouble,
        };
        let sent = (end - start) as u64;
        let pieces = futures_util::stream::try_unfold(answer, |mut answer| async move {
            Ok(answer.next().await?.map(|piece| (piece, answer)))
        });
        Ok(FileRead::new(sent, pieces))
    }

    async fn manifest(&self, _: ManifestKind, _: u32) -> Result<String, Error> {
        Err(Error::NotFound)
    }

    async fn read_segment(&self, _: u32, _: u32, _: u64, _: u64) -> Result<Chunk, Error> {
        Err(Error::NotFound)
    }

    async fn segment_stream(&self, _: u32, _: u32, _: u64, _: u64) -> Result<NoSegment, Error> {
        Err(Error::NotFound)
    }

    async fn read_subtitle_segment(&self, _: u32) -> Result<Subtitle, Error> {
        Err(Error::NotFound)
    }
}

/// A direct playback has no segments.
struct NoSegment;

impl Segment for NoSegment {
    fn sent(&self) -> u64 {
        0
    }
    fn size(&self) -> u64 {
        0
    }
    fn complete(&self) -> bool {
        true
    }
    fn epoch(&self) -> u32 {
        0
    }
    async fn next(&mut self) -> Result<Option<Vec<u8>>, Error> {
        Ok(None)
    }
    async fn reopen(&self, _: u64) -> Result<Self, Error> {
        Err(Error::NotFound)
    }
}

fn file(length: usize) -> Vec<u8> {
    (0..length).map(|i| (i % 251) as u8).collect()
}

/// `source` served as a file of `size` bytes on a bridge on 127.0.0.1: its
/// address and the file's path.
async fn serve(source: &Slow, size: u64) -> (SocketAddr, String) {
    let bridge = Bridge::new();
    let token = bridge
        .register(Stream::new(
            source.clone(),
            Kind::direct(size, "video/mp4"),
            None,
            Default::default(),
        ))
        .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("binds");
    let addr = listener.local_addr().expect("bound");
    tokio::spawn(async move { bridge.serve(listener).await });
    (addr, format!("/{token}/file"))
}

/// A GET of `path` over a new connection: the answer, and the task driving
/// the connection (abort it to close the connection).
async fn open(
    addr: SocketAddr,
    path: &str,
    range: Option<&str>,
) -> (
    hyper::Response<hyper::body::Incoming>,
    tokio::task::JoinHandle<()>,
) {
    let socket = TcpStream::connect(addr).await.expect("connects");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .expect("handshake");
    let driving = tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut request = Request::get(path).header(HOST, addr.to_string());
    if let Some(range) = range {
        request = request.header(RANGE, range);
    }
    let response = sender
        .send_request(request.body(Empty::<Bytes>::new()).expect("a request"))
        .await
        .expect("an answer");
    (response, driving)
}

/// The body's bytes, and whether it ended whole.
async fn body(response: hyper::Response<hyper::body::Incoming>) -> (Vec<u8>, bool) {
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    loop {
        match body.frame().await {
            None => return (bytes, true),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
            Some(Err(_)) => return (bytes, false),
        }
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_first_bytes_go_out_before_the_whole_range_is_in() {
    // 1 MiB in 16 pieces, 50 ms apart: 800 ms for the whole range.
    let source = Slow::new(file(1 << 20), 64 << 10, Duration::from_millis(50));
    let (addr, path) = serve(&source, 1 << 20).await;
    let asked = Instant::now();
    let (response, _driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    let first = incoming.frame().await.expect("a frame").expect("data");
    let first_byte = asked.elapsed();
    assert!(!first.into_data().expect("data").is_empty());
    while incoming.frame().await.is_some() {}
    let whole = asked.elapsed();
    eprintln!("first byte {first_byte:?}, whole {whole:?}");
    assert!(
        first_byte < Duration::from_millis(400),
        "first byte after {first_byte:?} (whole range {whole:?})"
    );
}

#[tokio::test]
async fn a_request_the_player_drops_gives_the_upstream_read_up() {
    let source = Slow::new(file(1 << 20), 16 << 10, Duration::from_millis(20));
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    incoming.frame().await.expect("a frame").expect("data");
    drop(incoming);
    driving.abort();
    until("the upstream read is given up", || source.given_up() >= 1).await;
    assert_eq!(source.0.live.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_seek_starts_a_fresh_read_where_it_lands() {
    let bytes = file(1 << 20);
    let source = Slow::new(bytes.clone(), 16 << 10, Duration::from_millis(10));
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    incoming.frame().await.expect("a frame").expect("data");
    drop(incoming);
    driving.abort();

    let (response, _driving) = open(addr, &path, Some("bytes=600000-")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let (got, whole) = body(response).await;
    assert!(whole);
    assert!(got == bytes[600000..]);
    assert_eq!(source.opens().last(), Some(&(600000, (1 << 20) - 600000)));
    until("the first read is given up", || source.given_up() >= 1).await;
}

#[tokio::test]
async fn a_range_over_many_reads_says_and_sends_exactly_its_bytes() {
    let size = 2 * READ as usize + 123;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::ZERO);
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, Some("bytes=100-")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let length = (size - 100).to_string();
    let range = format!("bytes 100-{}/{size}", size - 1);
    assert_eq!(response.headers()[CONTENT_LENGTH], length.as_str());
    assert_eq!(response.headers()[CONTENT_RANGE], range.as_str());
    let (got, whole) = body(response).await;
    assert!(whole);
    assert_eq!(got.len(), size - 100);
    assert!(got == bytes[100..]);
}

#[tokio::test]
async fn an_answer_longer_than_asked_is_never_passed_on() {
    let bytes = file(1000);
    let source = Slow::new(bytes.clone(), 300, Duration::ZERO).troubles(vec![Trouble {
        extra: 50,
        ..Trouble::default()
    }]);
    let (addr, path) = serve(&source, 1000).await;
    let (response, _driving) = open(addr, &path, None).await;
    assert_eq!(response.headers()[CONTENT_LENGTH], "1000");
    let (got, whole) = body(response).await;
    assert!(!whole);
    assert!(got.len() < 1000);
    assert!(got == bytes[..got.len()]);
}

#[tokio::test]
async fn a_file_shorter_than_it_said_ends_the_body_short_never_padded() {
    let bytes = file(1000);
    let source = Slow::new(bytes.clone(), 300, Duration::ZERO);
    let (addr, path) = serve(&source, 1500).await;
    let (response, _driving) = open(addr, &path, None).await;
    assert_eq!(response.headers()[CONTENT_LENGTH], "1500");
    let (got, whole) = body(response).await;
    assert!(!whole);
    // Cut where the file ended, or sooner: never past it.
    assert!(got.len() <= 1000);
    assert!(got == bytes[..got.len()]);
}

#[tokio::test]
async fn the_next_range_is_asked_for_before_this_one_ends_and_no_further() {
    let size = 3 * READ as usize + 5;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::from_millis(2));
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (got, whole) = body(response).await;
    assert!(whole);
    assert!(got == bytes);
    assert_eq!(
        source.opens(),
        [(0, READ), (READ, READ), (2 * READ, READ), (3 * READ, 5)]
    );
    // Each next range was open while the one before it went out, and
    // never one more.
    assert_eq!(source.most_live(), 2);
    assert_eq!(source.given_up(), 0);
}

#[tokio::test]
async fn a_range_within_one_read_asks_for_nothing_ahead() {
    let size = 2 * READ as usize;
    let source = Slow::new(file(size), 256 << 10, Duration::ZERO);
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, Some("bytes=1000-200000")).await;
    let (got, whole) = body(response).await;
    assert!(whole);
    assert_eq!(got.len(), 199001);
    assert_eq!(source.opens(), [(1000, 199001)]);
    assert_eq!(source.most_live(), 1);
}

fn failing(trouble: Trouble) -> Slow {
    Slow::new(file(1 << 20), 64 << 10, Duration::ZERO).troubles(vec![Trouble {
        fail_after: Some(300_000),
        ..trouble
    }])
}

#[tokio::test]
async fn a_failed_answer_is_read_on_from_the_last_byte_handed_on() {
    let source = failing(Trouble::default());
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (got, whole) = body(response).await;
    assert!(whole);
    assert!(got == file(1 << 20));
    assert_eq!(
        source.opens(),
        [(0, 1 << 20), (300_000, (1 << 20) - 300_000)]
    );
}

#[tokio::test]
async fn a_failed_answer_is_not_read_on_once_the_playback_changed() {
    let source = failing(Trouble {
        change: true,
        ..Trouble::default()
    });
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (got, whole) = body(response).await;
    assert!(!whole);
    assert!(got.len() <= 300_000);
    assert!(got == file(1 << 20)[..got.len()]);
    assert_eq!(source.opens(), [(0, 1 << 20)]);
}

#[tokio::test]
async fn a_failed_answer_is_not_read_on_once_planned_again() {
    let source = failing(Trouble {
        replan: true,
        ..Trouble::default()
    });
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (_, whole) = body(response).await;
    assert!(!whole);
    assert_eq!(source.opens(), [(0, 1 << 20)]);
}

#[tokio::test]
async fn the_next_range_of_a_playback_that_changed_is_never_spliced_in() {
    let size = 2 * READ as usize;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::from_millis(5));
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    let mut got = Vec::new();
    let first = incoming.frame().await.expect("a frame").expect("data");
    got.extend_from_slice(&first.into_data().expect("data"));
    source.change();
    let whole = loop {
        match incoming.frame().await {
            None => break true,
            Some(Ok(frame)) => got.extend_from_slice(&frame.into_data().expect("data")),
            Some(Err(_)) => break false,
        }
    };
    assert!(!whole);
    assert!(got.len() as u64 <= READ);
    assert!(got == bytes[..got.len()]);
}

#[tokio::test]
async fn a_link_that_keeps_failing_is_given_up() {
    let trouble = Trouble {
        fail_after: Some(1),
        ..Trouble::default()
    };
    let source = Slow::new(file(1 << 20), 64 << 10, Duration::ZERO).troubles(vec![
        Trouble {
            fail_after: Some(100_000),
            ..trouble
        },
        trouble,
        trouble,
        trouble,
        trouble,
    ]);
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (_, whole) = body(response).await;
    assert!(!whole);
    // The first answer and three reads on from where each stopped.
    assert_eq!(source.opens().len(), 4);
}

/// A change the source says is not of the file (a new verdict on the
/// link, a resume of the same plan) does not cut a direct body: it goes on
/// whole.
#[tokio::test]
async fn a_change_not_of_the_file_leaves_the_body_whole() {
    let size = 2 * READ as usize;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::from_millis(5)).files_only();
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    let first = incoming.frame().await.expect("a frame").expect("data");
    let mut got = first.into_data().expect("data").to_vec();
    source.change();
    let (rest, whole) = body_of(incoming).await;
    got.extend(rest);
    assert!(whole);
    assert!(got == bytes);
}

/// A change of the file (another plan, another size) cuts it, as any
/// change does for a source that does not say.
#[tokio::test]
async fn a_change_of_the_file_cuts_the_body() {
    let size = 2 * READ as usize;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::from_millis(5)).files_only();
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, None).await;
    let mut incoming = response.into_body();
    let first = incoming.frame().await.expect("a frame").expect("data");
    let mut got = first.into_data().expect("data").to_vec();
    source.change_file();
    let (rest, whole) = body_of(incoming).await;
    got.extend(rest);
    assert!(!whole);
    assert!(got.len() as u64 <= READ);
    assert!(got == bytes[..got.len()]);
}

/// A change while the first answer is on its way may be one it spans: the
/// body ends with none of its bytes, and AVPlayer asks again.
#[tokio::test]
async fn a_change_during_the_first_answer_fails_it_before_any_byte() {
    let source = Slow::new(file(1 << 20), 64 << 10, Duration::ZERO).troubles(vec![Trouble {
        change_on_open: true,
        ..Trouble::default()
    }]);
    let (addr, path) = serve(&source, 1 << 20).await;
    let socket = TcpStream::connect(addr).await.expect("connects");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .expect("handshake");
    tokio::spawn(connection);
    let request = Request::get(path.as_str())
        .header(HOST, addr.to_string())
        .body(Empty::<Bytes>::new())
        .expect("a request");
    // Cut before its first byte: the connection may end before the
    // answer's head is read.
    let got = match sender.send_request(request).await {
        Ok(response) => body(response).await,
        Err(_) => (Vec::new(), false),
    };
    assert_eq!((got.0.len(), got.1, source.opens().len()), (0, false, 1));
}

/// A read on after a failure that comes back short of the range read
/// ahead stops where that range starts, and takes it: it is not passed
/// and left open for the rest of the body.
#[tokio::test]
async fn a_short_read_on_reaches_the_range_read_ahead() {
    const MIB: u64 = 1 << 20;
    let size = 2 * READ as usize;
    let bytes = file(size);
    let source = Slow::new(bytes.clone(), 256 << 10, Duration::from_millis(2)).troubles(vec![
        Trouble {
            fail_after: Some(3 * MIB),
            ..Trouble::default()
        },
        Trouble::default(),
        Trouble {
            short: Some(MIB / 2),
            ..Trouble::default()
        },
    ]);
    let (addr, path) = serve(&source, size as u64).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (got, whole) = body(response).await;
    assert!(whole);
    assert!(got == bytes);
    assert_eq!(
        source.opens(),
        [
            (0, READ),
            (READ, READ),
            (3 * MIB, MIB),
            (3 * MIB + MIB / 2, MIB / 2)
        ]
    );
    // The answer that failed, and no other: the one read ahead was used.
    assert_eq!(source.given_up(), 1);
}

/// A failure reading again does not mend (the file changed on the
/// server) is not read on from: the body ends short at once.
#[tokio::test]
async fn a_permanent_failure_is_not_read_on() {
    let source = failing(Trouble {
        permanent: true,
        ..Trouble::default()
    });
    let (addr, path) = serve(&source, 1 << 20).await;
    let (response, _driving) = open(addr, &path, None).await;
    let (got, whole) = body(response).await;
    assert!(!whole);
    assert!(got.len() <= 300_000);
    assert_eq!(source.opens(), [(0, 1 << 20)]);
}

/// The rest of a body being read, and whether it ended whole.
async fn body_of(mut incoming: hyper::body::Incoming) -> (Vec<u8>, bool) {
    let mut got = Vec::new();
    loop {
        match incoming.frame().await {
            None => return (got, true),
            Some(Ok(frame)) => got.extend_from_slice(&frame.into_data().expect("data")),
            Some(Err(_)) => return (got, false),
        }
    }
}
