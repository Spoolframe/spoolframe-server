//! The HTTP side of the bridge: it answers each request for a [`Bridge`]'s
//! playbacks, reads through their [`Source`], and maps a failed read's
//! [`Error`] to a status. [`BridgeOptions`] turns on its debugging aids.
//! The caller binds the listener. Not formatted by rustfmt.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full, StreamBody};
use hyper::body::Frame;
use hyper::header::{ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use crate::bridge::{Bridge, Kind, Stream};
use crate::limits::{AcceptFailures, PerAddress, SendIdle, ServeLimits};
use crate::resource::{note, number, READ, SEGMENT_DEADLINE, SEGMENT_MAX, SEGMENT_RESTARTS};
use crate::source::{Encode, FileRead, Segment, Source};
use crate::Error;


/// What the bridge answers with: whole bodies, or a file range streamed
/// as the SDK reads it.
pub type Body = UnsyncBoxBody<Bytes, std::io::Error>;

pub(crate) async fn accept<S: Source>(bridge: Bridge<S>, listener: TcpListener, limits: ServeLimits) {
    let permits = limits.max_connections.map(|most| Arc::new(Semaphore::new(most.get())));
    let per_address = limits.max_per_address.map(PerAddress::new);
    // Failing again and again with the default limits, the socket is gone
    // (taken back while the app was suspended): end, and the next `base`
    // makes another.
    let mut failures = AcceptFailures::new(limits.on_accept_error);
    loop {
        // Past the cap, the next connection waits in the backlog, not here.
        let permit = match &permits {
            Some(permits) => Some(permits.clone().acquire_owned().await.expect("never closed")),
            None => None,
        };
        match listener.accept().await {
            Ok((socket, peer)) => {
                failures.reset();
                // One address past its share is closed now, and gives its
                // place in the cap straight back.
                let slot = match &per_address {
                    Some(per_address) => match per_address.admit(peer.ip()) {
                        Some(slot) => Some(slot),
                        None => {
                            tracing::debug!(%peer, "bridge connection closed: its address has its share open");
                            continue;
                        }
                    },
                    None => None,
                };
                let bridge = bridge.clone();
                let limits = limits.clone();
                tokio::spawn(async move {
                    serve_connection(bridge, socket, &limits).await;
                    drop((permit, slot));
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "bridge accept failed");
                match failures.next(&e) {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => return,
                }
            }
        }
    }
}

/// Answer `socket`'s requests, HTTP/1.1 kept alive as AVPlayer expects,
/// for as long as `limits` let it stay.
async fn serve_connection<S: Source>(bridge: Bridge<S>, socket: tokio::net::TcpStream, limits: &ServeLimits) {
    let mut builder = hyper::server::conn::http1::Builder::new();
    if let Some(timeout) = limits.header_read_timeout {
        builder.timer(TokioTimer::new()).header_read_timeout(timeout);
    }
    // Whether a whole request head has been read yet.
    let asked = Arc::new(AtomicBool::new(false));
    let heard = asked.clone();
    let service = hyper::service::service_fn(move |request| {
        heard.store(true, Ordering::Relaxed);
        answer(bridge.clone(), request)
    });
    let socket = SendIdle::new(socket, limits.send_idle_timeout);
    let connection = builder.serve_connection(TokioIo::new(socket), service);
    let served = match limits.first_header_timeout {
        Some(first) => {
            tokio::pin!(connection);
            tokio::select! {
                served = &mut connection => served,
                () = tokio::time::sleep(first) => {
                    if !asked.load(Ordering::Relaxed) {
                        tracing::debug!("bridge connection closed: no request in time");
                        return;
                    }
                    connection.await
                }
            }
        }
        None => connection.await,
    };
    if let Err(e) = served {
        tracing::debug!(error = %e, "bridge connection ended");
    }
}

pub(crate) async fn answer<S: Source, B>(bridge: Bridge<S>, request: Request<B>) -> Result<Response<Body>, Infallible> {
    let head = request.method() == Method::HEAD;
    if !head && request.method() != Method::GET {
        return Ok(status(StatusCode::METHOD_NOT_ALLOWED));
    }
    let range = request.headers().get(RANGE).map(|v| v.to_str().ok().and_then(parse_range));
    let mut segments = request.uri().path().trim_start_matches('/').splitn(2, '/');
    let token = segments.next().unwrap_or_default();
    let name = segments.next().unwrap_or_default();
    let stream = bridge.streams.lock().expect("never poisoned").get(token).cloned();
    let Some(stream) = stream else {
        return Ok(status(StatusCode::NOT_FOUND));
    };
    stream.asked();
    if let Some(hook) = &bridge.on_request { hook(token); }
    let log = bridge.options.log;
    // Planned again since it was served (a quality change, an Auto
    // re-plan): the app serves the new plan under a new token, and this
    // one's player is on the old plan's playlist. None of the new plan's
    // playlists or segments may go to it, with other cuts or rungs.
    // A playlist or other whole resource is refused in
    // `Bridge::read_resource`; a streamed segment here.
    if matches!(stream.kind, Kind::Hls { .. }) && media_segment(name).is_some() && stream.playback.replanned() {
        note(&stream, format!("bridge: {name} asked after a re-plan"));
        return Ok(status(StatusCode::GONE));
    }
    let answer = async { match (&stream.kind, name) {
        (Kind::Direct { size, mime }, "file") => direct(stream.clone(), *size, mime, range, head),
        // A media segment streams as the server sends it: AVPlayer
        // sees its first bytes early, and times the link, not this bridge.
        (Kind::Hls { .. }, _) if media_segment(name).is_some() => {
            let (variant, n) = media_segment(name).expect("matched");
            let asked = std::time::Instant::now();
            match open_segment(&stream, variant, n).await {
                Ok(opened) => streamed(stream.clone(), variant, n, opened, head, asked),
                Err(e) => {
                    note(&stream, format!("bridge: v{variant}/seg{n} failed after {} ms: {e}", asked.elapsed().as_millis()));
                    hls_failed(&stream, name, e, log)
                }
            }
        }
        (Kind::Hls { .. }, _) => {
            let asked = std::time::Instant::now();
            let answer = Bridge::read_resource(&stream, name, &bridge.options).await;
            // A rung's init: how long the map took, for the playback log.
            if name.ends_with("init.mp4") {
                let took = asked.elapsed().as_millis();
                match &answer {
                    Ok(Some((_, body))) => note(&stream, format!("bridge: {name} {} bytes in {took} ms", body.len())),
                    Err(e) => note(&stream, format!("bridge: {name} failed after {took} ms: {e}")),
                    Ok(None) => {}
                }
            }
            match answer {
                Ok(Some((mime, body))) => whole(mime, body, head),
                Ok(None) => status(StatusCode::NOT_FOUND),
                Err(e) => hls_failed(&stream, name, e, log),
            }
        }
        _ => status(StatusCode::NOT_FOUND),
    }};
    Ok(tokio::select! {
        response = answer => response,
        _ = stream.cancelled() => status(StatusCode::GONE),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange { From(u64, Option<u64>), Suffix(u64) }

/// Reject malformed and multipart ranges; never underflow a length.
fn parse_range(value: &str) -> Option<ByteRange> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let number = |text: &str| {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok()).flatten()
    };
    if start.is_empty() { return number(end).filter(|n| *n > 0).map(ByteRange::Suffix); }
    let start = number(start)?;
    let end = if end.is_empty() { None } else { Some(number(end)?) };
    if end.is_some_and(|end| end < start) { return None; }
    Some(ByteRange::From(start, end))
}

fn range_bounds(size: u64, range: Option<Option<ByteRange>>) -> Result<(u64, u64, bool), ()> {
    match range {
        None => Ok((0, size.saturating_sub(1), false)),
        Some(None) => Err(()),
        Some(Some(_)) if size == 0 => Err(()),
        Some(Some(ByteRange::From(start, end))) if start < size && end.is_none_or(|end| end >= start) =>
            Ok((start, end.unwrap_or(size - 1).min(size - 1), true)),
        Some(Some(ByteRange::Suffix(length))) if length > 0 => Ok((size.saturating_sub(length), size - 1, true)),
        _ => Err(()),
    }
}

fn direct<S: Source>(stream: Arc<Stream<S>>, size: u64, mime: &str, range: Option<Option<ByteRange>>, head: bool) -> Response<Body> {
    let Ok((start, end, partial)) = range_bounds(size, range) else {
        return Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{size}"))
            .body(empty()).expect("a valid response");
    };
    let length = if size == 0 { 0 } else { end - start + 1 };
    let mut response = Response::builder()
        .status(if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header(CONTENT_TYPE, mime)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, length);
    if partial {
        response = response.header(CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    if head || length == 0 {
        return response.body(empty()).expect("a valid response");
    }
    // The length is promised: a read that fails, or a file that ends
    // early, ends the body short (never padded), which tells AVPlayer.
    let identity = stream.playback.changes();
    let delivery = FileDelivery { stream, start, offset: start, end, boundary: start, identity, current: None, ahead: None, failures: 0 };
    let pieces = futures_util::stream::try_unfold(delivery, |mut delivery| async move {
        Ok(delivery.next().await?.map(|bytes| (Frame::data(bytes), delivery)))
    });
    response.body(StreamBody::new(pieces).boxed_unsync()).expect("a valid response")
}

/// How many times in a row a direct range is read on from its last byte
/// handed on, its answer having failed part-way, before it is cut short.
const FILE_RESUMES: u32 = 3;

/// An upstream answer being handed on.
struct Answer {
    read: FileRead,
    /// Its bytes, and those still to come.
    sent: u64,
    left: u64,
}

/// The next range's answer, asked for before the current one ends.
enum Ahead {
    Opening(std::pin::Pin<Box<dyn std::future::Future<Output = Result<FileRead, Error>> + Send>>),
    Opened(Result<FileRead, Error>),
}

/// Why a direct body could not go on.
enum Failure {
    /// The token was retired.
    Retired,
    /// The playback changed, or the source broke the read's terms:
    /// nothing more of this body.
    Fatal(Error),
    /// The link failed: read on from the last byte handed on.
    Retry(Error),
}

impl From<Error> for Failure {
    /// Only a failure of the link is read on from: the rest (the playback
    /// gone, a file that changed on the server: [`Error::Unavailable`])
    /// would fail the same again.
    fn from(error: Error) -> Self {
        match error {
            Error::Other(_) => Self::Retry(error),
            error => Self::Fatal(error),
        }
    }
}

/// A direct playback's range on its way to AVPlayer, each piece handed on
/// as it arrives. One answer is open for at most [`READ`] bytes; once it is
/// half handed on, the next range's answer is asked for, so it is arriving
/// as this one ends: never more than that one ahead, and nothing gathered
/// here (its bytes wait on the link). The player dropping the body (a
/// seek, a closed connection) drops both answers, which gives the
/// upstream reads up.
///
/// The bytes after the first answer's must be of the same file: a later
/// answer (the next range's, or one reading on after a failure) is taken
/// only while the playback's file is the one the first answer was asked
/// of: not planned again, and no change the source says may be of the
/// file ([`Source::file_changed`]; a resume or a new verdict on the link
/// of the same plan is not). Otherwise the body ends short and AVPlayer
/// asks again.
struct FileDelivery<S: Source> {
    stream: Arc<Stream<S>>,
    /// The range's first byte.
    start: u64,
    /// The next byte AVPlayer gets.
    offset: u64,
    /// The range's last byte.
    end: u64,
    /// Where the current (or last) answer ends: the next range's start.
    boundary: u64,
    identity: tokio::sync::watch::Receiver<S::Snapshot>,
    current: Option<Answer>,
    /// The next range's answer, and where it starts.
    ahead: Option<(u64, Ahead)>,
    /// Answers failed part-way since one was handed on whole.
    failures: u32,
}

impl<S: Source> FileDelivery<S> {
    /// The next piece for AVPlayer; `None` once the range is all handed on.
    async fn next(&mut self) -> Result<Option<Bytes>, std::io::Error> {
        loop {
            if self.offset > self.end {
                return Ok(None);
            }
            if self.current.is_none() {
                match self.answer().await {
                    Ok(answer) => self.current = Some(answer),
                    Err(failure) => {
                        self.recover(failure)?;
                        continue;
                    }
                }
            }
            self.read_ahead();
            let piece = {
                let answer = self.current.as_mut().expect("opened");
                tokio::select! {
                    _ = self.stream.cancelled() => return Err(url_retired()),
                    piece = answer.read.next() => piece,
                    () = settle(&mut self.ahead) => continue,
                }
            };
            let left = self.current.as_ref().expect("opened").left;
            let bytes = match piece {
                Ok(Some(bytes)) if bytes.is_empty() => continue,
                Ok(Some(bytes)) if bytes.len() as u64 <= left => bytes,
                Ok(Some(_)) => return Err(self.fail(Error::Other("read exceeded the requested range".into()))),
                Ok(None) => {
                    self.recover(Failure::Retry(Error::Other(format!("an answer ended {left} bytes short"))))?;
                    continue;
                }
                Err(e) => {
                    self.recover(e.into())?;
                    continue;
                }
            };
            let length = bytes.len() as u64;
            self.offset += length;
            if left == length {
                self.current = None;
                self.failures = 0;
            } else {
                self.current.as_mut().expect("opened").left = left - length;
            }
            return Ok(Some(bytes));
        }
    }

    /// An answer from `offset`: the next range's, read ahead, if it starts
    /// there; else a new one, up to where the failed answer would have
    /// ended or at most [`READ`] bytes. Past the first, only while the
    /// playback is as the first found it.
    async fn answer(&mut self) -> Result<Answer, Failure> {
        let first = self.offset == self.start;
        if first {
            // What the playback is as the first answer is asked for: a
            // change while it is on its way is one it may span, and fails
            // it (nothing went out yet: AVPlayer asks again).
            self.identity.borrow_and_update();
            if self.stream.playback.replanned() {
                return Err(Failure::Fatal(Error::Replanned));
            }
        } else {
            self.unchanged()?;
        }
        let mut length = if self.boundary > self.offset { self.boundary - self.offset } else { (self.end - self.offset + 1).min(READ) };
        let read = match self.ahead.take_if(|(at, _)| *at == self.offset) {
            Some((_, Ahead::Opened(read))) => read,
            Some((_, Ahead::Opening(open))) => tokio::select! {
                read = open => read,
                _ = self.stream.cancelled() => return Err(Failure::Retired),
            },
            None => {
                // The next range's answer, read ahead, is reached, never
                // passed: a read on after a failure that came back short of
                // it ends where it starts. One already behind is given up.
                match &self.ahead {
                    Some((at, _)) if *at < self.offset => self.ahead = None,
                    Some((at, _)) => length = length.min(at - self.offset),
                    None => {}
                }
                tokio::select! {
                    read = self.stream.playback.read_stream(self.offset, length) => read,
                    _ = self.stream.cancelled() => return Err(Failure::Retired),
                }
            }
        }?;
        if read.sent() == 0 {
            return Err(Failure::Fatal(Error::Other(format!("the file ended at {}, short of the range", self.offset))));
        }
        if read.sent() > length {
            return Err(Failure::Fatal(Error::Other("read exceeded the requested range".into())));
        }
        // It may have changed while this one was on its way.
        self.unchanged()?;
        self.boundary = self.offset + read.sent();
        Ok(Answer { sent: read.sent(), left: read.sent(), read })
    }

    /// Whether the playback's file is still the one the first answer came
    /// from: not planned again, and no change since that the source says
    /// may be of the file ([`Source::file_changed`]). A change that is not
    /// (a resume of the same plan, a new verdict on the link) is taken as
    /// seen, and the body goes on.
    fn unchanged(&mut self) -> Result<(), Failure> {
        if self.stream.playback.replanned() {
            note(&self.stream, format!("bridge: file cut at {}: planned again", self.offset));
            return Err(Failure::Fatal(Error::Replanned));
        }
        let changed = match self.identity.has_changed() {
            Ok(false) => false,
            Ok(true) => self.stream.playback.file_changed(&self.identity.borrow_and_update()),
            // The playback is gone.
            Err(_) => true,
        };
        if changed {
            note(&self.stream, format!("bridge: file cut at {}: the playback changed", self.offset));
            return Err(Failure::Fatal(Error::Other("the playback changed under the read".into())));
        }
        Ok(())
    }

    /// Ask for the next range's answer, once the current one is half
    /// handed on and if the range goes on past it.
    fn read_ahead(&mut self) {
        let Some(current) = &self.current else { return };
        if self.ahead.is_some() || self.boundary > self.end || current.left * 2 > current.sent {
            return;
        }
        let (at, length) = (self.boundary, (self.end - self.boundary + 1).min(READ));
        let stream = self.stream.clone();
        self.ahead = Some((at, Ahead::Opening(Box::pin(async move { stream.playback.read_stream(at, length).await }))));
    }

    /// Read on after `failure`, if it may be: the link failed after bytes
    /// went out, not too often, and the playback is the same.
    fn recover(&mut self, failure: Failure) -> Result<(), std::io::Error> {
        if self.stream.retired() {
            return Err(url_retired());
        }
        let error = match failure {
            Failure::Retired => return Err(url_retired()),
            Failure::Fatal(error) => return Err(self.fail(error)),
            Failure::Retry(error) => error,
        };
        // Nothing went out yet: AVPlayer asks again as it would have.
        if self.offset == self.start {
            return Err(self.fail(error));
        }
        self.failures += 1;
        if self.failures > FILE_RESUMES {
            return Err(self.fail(Error::Other(format!("keeps failing: {error}"))));
        }
        if let Err(failure) = self.unchanged() {
            return Err(match failure {
                Failure::Fatal(e) | Failure::Retry(e) => self.fail(e),
                Failure::Retired => url_retired(),
            });
        }
        note(&self.stream, format!("bridge: file read on from {} after: {error}", self.offset));
        self.current = None;
        Ok(())
    }

    fn fail(&self, error: Error) -> std::io::Error {
        file_failed(&self.stream, self.offset, error)
    }
}

/// What a direct body ends with once its playback URL is retired.
fn url_retired() -> std::io::Error {
    std::io::Error::other("playback URL retired")
}

/// Wait for the next range's answer to come, if it is being asked for.
async fn settle(slot: &mut Option<(u64, Ahead)>) {
    let Some((_, ahead)) = slot else { return std::future::pending().await };
    let Ahead::Opening(open) = ahead else { return std::future::pending().await };
    let opened = open.await;
    *ahead = Ahead::Opened(opened);
}

/// A direct read's `error` at `offset`, flagged on `stream` when it ends
/// the playback.
fn file_failed<S: Source>(stream: &Stream<S>, offset: u64, error: Error) -> std::io::Error {
    match error {
        Error::Stopped => stream.stopped.store(true, std::sync::atomic::Ordering::Relaxed),
        Error::Expired => stream.expired.store(true, std::sync::atomic::Ordering::Relaxed),
        _ => {}
    }
    tracing::warn!(error = %error, offset, "bridge file read failed");
    std::io::Error::other(error.to_string())
}

/// What a failed HLS read answers.
fn hls_failed<S: Source>(stream: &Stream<S>, name: &str, error: Error, log: bool) -> Response<Body> {
    match error {
        // Not ready, or rewritten while read: AVPlayer asks again.
        Error::NotReady { .. } => status(StatusCode::SERVICE_UNAVAILABLE),
        // The playback has no such resource.
        Error::NotFound => status(StatusCode::NOT_FOUND),
        Error::Replanned => status(StatusCode::GONE),
        Error::Stopped => {
            stream.stopped.store(true, std::sync::atomic::Ordering::Relaxed);
            status(StatusCode::GONE)
        }
        // Gone for good: AVPlayer stops asking, and the app starts a new
        // playback where this one was.
        Error::Expired => {
            stream.expired.store(true, std::sync::atomic::Ordering::Relaxed);
            status(StatusCode::GONE)
        }
        e => {
            if log {
                tracing::info!(error = %e, name, "bridge: read failed");
            }
            tracing::warn!(error = %e, name, "bridge read failed");
            status(StatusCode::BAD_GATEWAY)
        }
    }
}

/// `seg<k>.m4s` (variant 0) or `v<n>/seg<k>.m4s`: the variant and segment.
fn media_segment(name: &str) -> Option<(u32, u32)> {
    match name.split_once('/') {
        Some((rung, file)) => Some((number(rung, "v", "")?, number(file, "seg", ".m4s")?)),
        None => Some((0, number(name, "seg", ".m4s")?)),
    }
}

/// A segment's answer, open: its body arriving, and when the whole segment
/// must be in by.
struct Opened<S: Source> {
    identity: Encode<S>,
    body: S::Segment,
    deadline: tokio::time::Instant,
}

/// Open segment `n` of `variant` from its start, waiting through a restart
/// before anything is promised to AVPlayer.
async fn open_segment<S: Source>(stream: &Stream<S>, variant: u32, n: u32) -> Result<Opened<S>, Error> {
    let Kind::Hls { epoch } = &stream.kind else {
        return Err(Error::Other("not an HLS playback".into()));
    };
    let deadline = tokio::time::Instant::now() + SEGMENT_DEADLINE;
    let mut restarts = 0;
    loop {
        // Watched before the plan is checked: a new plan between the two
        // is then a change the open sees, not the baseline it starts from.
        let mut identity = Encode::of(&stream.playback);
        // A retry after a change reads the playback as it is now: past a
        // new plan that is another token's to serve, not this one's.
        if stream.playback.replanned() {
            return Err(Error::Replanned);
        }
        let open = tokio::time::timeout_at(deadline, stream.playback.segment_stream(variant, n, 0, SEGMENT_MAX));
        match open.await.map_err(|_| Error::Other(format!("segment {n} took too long")))? {
            Ok(body) => {
                if body.size() > SEGMENT_MAX {
                    return Err(Error::Other(format!("segment {n} is bigger than {} MiB", SEGMENT_MAX >> 20)));
                }
                *epoch.lock().expect("never poisoned") = body.epoch();
                if identity.changed(&stream.playback) {
                    restarts += 1;
                    if restarts > SEGMENT_RESTARTS { return Err(Error::Other("playback keeps changing".into())); }
                    continue;
                }
                return Ok(Opened { body, deadline, identity });
            }
            Err(Error::Resumed { .. }) | Err(Error::Restarted { .. }) => {
                restarts += 1;
                if restarts > SEGMENT_RESTARTS {
                    return Err(Error::Other(format!("segment {n} keeps restarting")));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// A streamed segment's progress.
struct Delivery<S: Source> {
    read_id: u64,
    identity: Encode<S>,
    stream: Arc<Stream<S>>,
    variant: u32,
    n: u32,
    body: S::Segment,
    epoch: u32,
    /// Bytes handed to AVPlayer.
    offset: u64,
    /// The segment's whole size, once an answer said it's complete.
    total: Option<u64>,
    /// The length promised in the headers, if one was.
    promised: Option<u64>,
    deadline: tokio::time::Instant,
    asked: std::time::Instant,
    first_byte: Option<Duration>,
    reopens: u32,
    waits: u32,
    /// Its playback-log line is written.
    noted: bool,
}

impl<S: Source> Delivery<S> {
    fn short(&self, why: String) -> std::io::Error {
        tracing::warn!(segment = self.n, variant = self.variant, offset = self.offset, why, "segment ended short");
        note(
            &self.stream,
            format!(
                "bridge: read {} epoch {} v{}/seg{} ended at {} after {} ms: {why}",
                self.read_id,
                self.epoch,
                self.variant,
                self.n,
                self.offset,
                self.asked.elapsed().as_millis()
            ),
        );
        std::io::Error::other(why)
    }

    fn done(&self) -> bool {
        self.total.is_some_and(|t| self.offset >= t)
    }

    /// The segment's line in the playback log, once: when its last bytes
    /// go out (a body with a promised length isn't polled after them).
    fn delivered(&mut self) {
        if self.noted {
            return;
        }
        self.noted = true;
        note(
            &self.stream,
            format!(
                "bridge: read {} epoch {} v{}/seg{} {} bytes · first byte {} ms · whole {} ms",
                self.read_id,
                self.epoch,
                self.variant,
                self.n,
                self.offset,
                self.first_byte.unwrap_or_default().as_millis(),
                self.asked.elapsed().as_millis()
            ),
        );
    }

    /// The next piece for AVPlayer, reading on through answers that end
    /// before the segment does; `None` once it's all handed on.
    async fn next(&mut self) -> Result<Option<Bytes>, std::io::Error> {
        loop {
            if self.done() {
                self.delivered();
                return Ok(None);
            }
            if self.identity.changed(&self.stream.playback) {
                return Err(self.short("playback identity changed".into()));
            }
            let piece = tokio::select! {
                piece = tokio::time::timeout_at(self.deadline, self.body.next()) => piece,
                _ = self.stream.cancelled() => return Err(self.short("playback URL retired".into())),
            };
            if self.identity.changed(&self.stream.playback) {
                return Err(self.short("playback identity changed during read".into()));
            }
            let Ok(piece) = piece else {
                return Err(self.short(format!("took over {} s", SEGMENT_DEADLINE.as_secs())));
            };
            match piece {
                Ok(Some(bytes)) if bytes.is_empty() => continue,
                Ok(Some(bytes)) => {
                    self.offset += bytes.len() as u64;
                    if self.first_byte.is_none() {
                        self.first_byte = Some(self.asked.elapsed());
                        note(&self.stream, format!("bridge: read {} v{}/seg{} epoch {} first upstream bytes {} ms; forwarding {} bytes",
                            self.read_id, self.variant, self.n, self.epoch, self.asked.elapsed().as_millis(), bytes.len()));
                    }
                    if self.promised.is_some_and(|p| self.offset > p) || self.offset > SEGMENT_MAX {
                        return Err(self.short("longer than it said".into()));
                    }
                    if self.done() {
                        // The SDK counts a segment whole (for its HLS
                        // step-down) only on the read past its last bytes;
                        // hyper won't ask for that once it has the length
                        // it was promised, so take it here (it ends at once).
                        let _ = tokio::time::timeout(Duration::from_secs(2), self.body.next()).await;
                        self.delivered();
                    }
                    return Ok(Some(Bytes::from(bytes)));
                }
                // This answer is all in: the segment may go on in another.
                Ok(None) => self.reopen().await?,
                Err(Error::Resumed { .. }) => {
                    return Err(self.short("the playback was resumed in another encode".into()));
                }
                // A seek, a track or quality change, or a step-down replaced
                // the encode mid-segment: the rest would splice in another
                // encode, so cut it short and AVPlayer asks again from 0.
                Err(Error::Restarted { epoch }) => {
                    if let Kind::Hls { epoch: current } = &self.stream.kind {
                        *current.lock().expect("never poisoned") = epoch;
                    }
                    return Err(self.short("its encode restarted".into()));
                }
                Err(e @ (Error::Stopped | Error::Expired)) => {
                    let flag = if matches!(e, Error::Stopped) { &self.stream.stopped } else { &self.stream.expired };
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(self.short(e.to_string()));
                }
                // A lost connection or a stall part-way: on from here.
                Err(e) => {
                    self.reopens += 1;
                    if self.reopens > SEGMENT_RESTARTS {
                        return Err(self.short(format!("keeps failing: {e}")));
                    }
                    self.reopen().await?;
                }
            }
        }
    }

    /// Ask for the rest of the segment from `offset`.
    async fn reopen(&mut self) -> Result<(), std::io::Error> {
        if self.identity.changed(&self.stream.playback) {
            return Err(self.short("playback identity changed before reopen".into()));
        }
        // On from this reader's own answer, under the identity it opened
        // with (another reader of the segment can't redirect it).
        let open = self.body.reopen(SEGMENT_MAX - self.offset);
        let open = tokio::select! {
            open = tokio::time::timeout_at(self.deadline, open) => open,
            _ = self.stream.cancelled() => return Err(self.short("playback URL retired".into())),
        };
        let Ok(open) = open else {
            return Err(self.short(format!("took over {} s", SEGMENT_DEADLINE.as_secs())));
        };
        let body = match open {
            Ok(body) => body,
            Err(Error::Restarted { epoch }) => {
                if let Kind::Hls { epoch: current } = &self.stream.kind {
                    *current.lock().expect("never poisoned") = epoch;
                }
                return Err(self.short("its encode restarted".into()));
            }
            Err(e) => return Err(self.short(e.to_string())),
        };
        if self.identity.changed(&self.stream.playback) {
            return Err(self.short("playback identity changed during reopen".into()));
        }
        if body.epoch() != self.epoch {
            if let Kind::Hls { epoch: current } = &self.stream.kind {
                *current.lock().expect("never poisoned") = body.epoch();
            }
            return Err(self.short("its encode restarted".into()));
        }
        if body.complete() {
            if self.promised.is_some_and(|p| p != body.size()) {
                return Err(self.short(format!("its size changed to {}", body.size())));
            }
            self.total = Some(body.size());
        } else if body.sent() == 0 {
            // Not more written yet: the server waited (up to 10 s) for it.
            self.waits += 1;
            if self.waits > 12 {
                return Err(self.short("the rest isn't coming".into()));
            }
        } else {
            self.waits = 0;
        }
        self.body = body;
        Ok(())
    }
}

/// Segment `n` of `variant` as the SDK hands it on: the headers once the
/// answer comes, then the body piece by piece. A whole segment promises its
/// length; one still being encoded is sent chunked, answer after answer,
/// until it's whole. A restart part-way can't go on from the new encode:
/// the body ends short, and AVPlayer asks again.
fn streamed<S: Source>(
    stream: Arc<Stream<S>>,
    variant: u32,
    n: u32,
    opened: Opened<S>,
    head: bool,
    asked: std::time::Instant,
) -> Response<Body> {
    let Opened { body, deadline, identity } = opened;
    static NEXT_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let read_id = NEXT_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    note(&stream, format!("bridge: read {read_id} v{variant}/seg{n} epoch {} headers {} ms", body.epoch(), asked.elapsed().as_millis()));
    let promised = body.complete().then(|| body.size());
    let mut response = Response::builder()
        .header(CONTENT_TYPE, "video/iso.segment")
        .header(CACHE_CONTROL, "no-store");
    if let Some(length) = promised {
        response = response.header(CONTENT_LENGTH, length);
    }
    if head || promised == Some(0) {
        return response.body(empty()).expect("a valid response");
    }
    let delivery = Delivery {
        read_id,
        identity,
        stream,
        variant,
        n,
        epoch: body.epoch(),
        total: promised,
        body,
        offset: 0,
        promised,
        deadline,
        asked,
        first_byte: None,
        reopens: 0,
        waits: 0,
        noted: false,
    };
    let pieces = futures_util::stream::try_unfold(delivery, |mut delivery| async move {
        Ok(delivery.next().await?.map(|bytes| (Frame::data(bytes), delivery)))
    });
    response.body(StreamBody::new(pieces).boxed_unsync()).expect("a valid response")
}

/// A whole body: a playlist, a segment, a subtitle file.
fn whole(mime: &'static str, body: Vec<u8>, head: bool) -> Response<Body> {
    let length = body.len();
    let body = if head { empty() } else { Full::new(Bytes::from(body)).map_err(|never| match never {}).boxed_unsync() };
    Response::builder()
        .header(CONTENT_TYPE, mime)
        .header(CONTENT_LENGTH, length)
        .header(CACHE_CONTROL, "no-store")
        .body(body)
        .expect("a valid response")
}

fn status(code: StatusCode) -> Response<Body> {
    let reason = code.canonical_reason().unwrap_or_default();
    let mut response = whole("text/plain", reason.as_bytes().to_vec(), false);
    *response.status_mut() = code;
    response
}

fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed_unsync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::MenuEntry;
    use crate::resource::{attribute, confine, language_tag, placeholder, shown, with_menu};

    /// A refused reference is logged by where it points, never by what
    /// it carries.
    #[test]
    fn a_refused_reference_is_shown_without_credentials_query_or_payload() {
        for (reference, logged) in [
            ("https://u:pa55@cdn.example:8443/a/seg0.m4s?token=t#f", "https://cdn.example:8443/a/seg0.m4s"),
            ("//u:pa55@cdn.example/seg0.m4s", "//cdn.example/seg0.m4s"),
            ("data:text/plain,t0ken", "data:"),
            ("../other/seg0.m4s?sig=t0ken", "../other/seg0.m4s"),
            ("file:///etc/passwd", "file:///etc/passwd"),
        ] {
            assert_eq!(shown(reference), logged, "{reference}");
        }
    }

    #[test]
    fn playlists_name_only_their_own_resources() {
        let good = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.0,\nseg0.m4s\nseg12.m4s\n#EXT-X-ENDLIST\n";
        assert!(confine(good, false).is_ok());
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"en\",URI=\"subtitles.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nmedia.m3u8\n";
        assert!(confine(master, false).is_ok());
        assert!(confine("#EXTM3U\nseg3.m4s?epoch=2\n#EXT-X-MAP:URI=\"init.mp4?v=1\"\n", false).is_ok());
        // A ladder's rungs (PX-21).
        assert!(confine("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv0/media.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nv3/media.m3u8\n", false).is_ok());
        assert!(confine("#EXTM3U\n#EXT-X-MAP:URI=\"v1/init.mp4\"\nv1/seg4.m4s\n", false).is_ok());
        for bad in [
            "#EXTM3U\nhttps://evil.example/seg0.m4s\n",
            "#EXTM3U\n//evil.example/seg0.m4s\n",
            "#EXTM3U\n../other/seg0.m4s\n",
            "#EXTM3U\n/token/seg0.m4s\n",
            "#EXTM3U\n#EXT-X-MAP:URI=\"http://127.0.0.1:22/\"\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://evil.example/k\"\n",
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\n",
            "#EXTM3U\nfile:///etc/passwd\n",
            "#EXTM3U\nhttps://evil.example/seg0.m4s?x\n",
            "#EXTM3U\nv1/../../x\n",
            "#EXTM3U\nvx/media.m3u8\n",
            "#EXTM3U\nv1/master.m3u8\n",
            "#EXTM3U\nv1/v2/seg0.m4s\n",
        ] {
            assert!(confine(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn subtitle_fields_cant_break_the_playlist() {
        assert_eq!(attribute("Eng\"lish\n#EXT-X-KEY:URI=\"x\""), "Eng'lish#EXT-X-KEY:URI='x'");
        assert_eq!(language_tag("pt-BR"), Some("pt-BR"));
        assert_eq!(language_tag("en\",URI=\"http://x"), None);
        assert_eq!(language_tag(""), None);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-1"), Some(ByteRange::From(0, Some(1))));
        assert_eq!(parse_range("bytes=100-"), Some(ByteRange::From(100, None)));
        assert_eq!(parse_range("items=0-1"), None);
    }

    #[test]
    fn segment_names() {
        assert_eq!(number("seg12.m4s", "seg", ".m4s"), Some(12));
        assert_eq!(number("subs3.vtt", "subs", ".vtt"), Some(3));
        assert_eq!(number("seg.m4s", "seg", ".m4s"), None);
    }

    fn entry(index: u32, name: &str) -> MenuEntry {
        MenuEntry { index, name: name.into(), language: Some("en".into()), forced: false }
    }

    #[test]
    fn the_menu_names_every_track_the_playing_one_on_the_servers_playlist() {
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"subtitles.m3u8\"\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"subs\"\nmedia.m3u8\n";
        let out = with_menu(master, &[entry(0, "English"), entry(1, "French")], Some(1));
        assert_eq!(out.matches("TYPE=SUBTITLES").count(), 2);
        assert!(out.contains("NAME=\"English\",DEFAULT=NO,AUTOSELECT=NO,FORCED=NO,URI=\"subtitles-0.m3u8\""));
        assert!(out.contains("NAME=\"French\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,URI=\"subtitles.m3u8\""));
        assert_eq!(out.matches("SUBTITLES=\"subs\"").count(), 1);
    }

    #[test]
    fn with_subtitles_off_the_stream_still_joins_the_group() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nmedia.m3u8\n";
        let out = with_menu(master, &[entry(0, "English")], None);
        assert!(out.contains("URI=\"subtitles-0.m3u8\""));
        // Burned in: picked, but nothing to read.
        let out = with_menu(master, &[entry(0, "English")], Some(0));
        assert!(out.contains("DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,URI=\"subtitles-0.m3u8\""));
        assert!(out.contains("#EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"subs\""));
    }

    #[test]
    fn a_placeholder_lasts_as_long_as_the_media() {
        let media = "#EXTM3U\n#EXTINF:0.5,\nseg1.m4s\n#EXTINF:1.25,\nseg2.m4s\n";
        let out = placeholder(media);
        assert!(out.contains("#EXTINF:1.750,\nempty.vtt"));
        assert!(out.contains("#EXT-X-TARGETDURATION:2"));
    }

    #[test]
    fn menu_once_for_a_ladder() {
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"subtitles.m3u8\"\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=9000000,SUBTITLES=\"subs\"\nv0/media.m3u8\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=4000000,SUBTITLES=\"subs\"\nv1/media.m3u8\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=1000000\nv2/media.m3u8\n";
        let entries = [
            MenuEntry { index: 0, name: "English".into(), language: Some("en".into()), forced: false },
            MenuEntry { index: 1, name: "Spanish".into(), language: Some("es".into()), forced: false },
        ];
        let out = with_menu(master, &entries, Some(0));
        assert_eq!(out.matches("NAME=\"English\"").count(), 1);
        assert_eq!(out.matches("NAME=\"Spanish\"").count(), 1);
        assert_eq!(out.matches("#EXT-X-STREAM-INF:").count(), 3);
        assert_eq!(out.matches("SUBTITLES=\"subs\"").count(), 3);
        assert!(out.find("NAME=\"Spanish\"").unwrap() < out.find("#EXT-X-STREAM-INF:").unwrap());
    }

}

// The range test from `bridge_tests.rs`, which needs no SDK.
#[cfg(test)]
#[path = "range_tests.rs"]
mod range_tests;

#[cfg(all(test, feature = "sdk"))]
#[path = "bridge_tests.rs"]
mod reader_tests;
