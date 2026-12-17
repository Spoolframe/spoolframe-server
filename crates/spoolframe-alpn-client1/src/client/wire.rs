//! client/1's streams as bytes: the request frame decoded, what a Hello and
//! a request said for the log, and replies and resources written to a peer
//! that may stop reading.

use super::*;

/// Reset a stream `BUSY`: past the requests of paired servers' sessions
/// answered at once.
pub(super) fn reset_busy(mut send: SendStream, mut recv: RecvStream, endpoint: &iroh::EndpointId) {
    let busy = VarInt::from_u32(reset::BUSY);
    let _ = send.reset(busy);
    let _ = recv.stop(busy);
    tracing::debug!(
        endpoint = %endpoint.fmt_short(),
        "a remote session's stream is reset: past the requests answered at once"
    );
}

/// Whether a connection ended as an app ends one that is done: closed by
/// the app, with no error code. Anything else (an error code, a timeout,
/// a reset, the server closing it for a sign-out or a shutdown) is worth
/// INFO, signed in or not.
pub(super) fn hung_up(reason: &iroh::endpoint::ConnectionError) -> bool {
    matches!(
        reason,
        iroh::endpoint::ConnectionError::ApplicationClosed(close)
            if close.error_code == VarInt::from_u32(0)
    )
}

/// Deliver every client's `ShuttingDown` notice, all at once, within
/// [`SHUTDOWN_NOTICE`] together: one at a time, each client that did not
/// take its notice held the shutdown up for another 500 ms (C-13).
pub(super) async fn deliver<F>(notices: impl IntoIterator<Item = F>)
where
    F: Future<Output = Result<(), codec::CodecError>> + Send + 'static,
{
    let mut pending: tokio::task::JoinSet<_> = notices.into_iter().collect();
    let all = async {
        while let Some(delivered) = pending.join_next().await {
            if let Ok(Err(e)) = delivered {
                tracing::debug!(error = %e, "cannot send ShuttingDown");
            }
        }
    };
    if tokio::time::timeout(SHUTDOWN_NOTICE, all).await.is_err() {
        // Dropping the set gives up on the rest.
        tracing::debug!(
            clients = pending.len(),
            "clients did not take ShuttingDown in time"
        );
    }
}

/// The size of each part of a resource sent: what one write waits on.
pub(super) const RESOURCE_PART: usize = 64 << 10;

/// The size of each read of a file a resource is copied from.
pub(super) const READ_PART: usize = 1 << 20;

/// The size of each part of a paired server's answer passed on
/// ([`relay_unless_stalled`]).
pub(super) const RELAY_PART: usize = 256 << 10;

/// `bytes` written to `send`, unless the reader takes none of a part for
/// `stall` (PX-09 finding 14): then an error, and the stream is reset.
/// The longest one part waited.
pub(super) async fn send_unless_stalled(
    send: &mut SendStream,
    bytes: &[u8],
    stall: Duration,
) -> std::io::Result<Duration> {
    let mut longest = Duration::ZERO;
    for part in bytes.chunks(RESOURCE_PART) {
        let began = std::time::Instant::now();
        tokio::time::timeout(stall, send.write_all(part))
            .await
            .map_err(|_| stalled(stall))?
            .map_err(std::io::Error::other)?;
        longest = longest.max(began.elapsed());
    }
    Ok(longest)
}

/// `from` copied to `send`, as [`send_unless_stalled`]: a read whose
/// reader takes nothing held its file open, and what waited to be sent,
/// for as long as the connection lived. The bytes copied.
pub(super) async fn copy_unless_stalled(
    mut from: impl tokio::io::AsyncRead + Unpin,
    send: &mut SendStream,
    stall: Duration,
) -> std::io::Result<u64> {
    // Read in parts of READ_PART: a tokio::fs::File read is a hop to the
    // blocking pool and a copy, so 64 KiB at a time cost 256 of them per
    // 16 MiB. The writes still go RESOURCE_PART at a time, each with its
    // own stall timeout.
    let mut part = vec![0u8; READ_PART];
    let mut copied = 0u64;
    loop {
        let n = from.read(&mut part).await?;
        if n == 0 {
            return Ok(copied);
        }
        send_unless_stalled(send, &part[..n], stall).await?;
        copied += n as u64;
    }
}

/// At most `length` of a paired server's answer passed on to `send` as
/// it arrives (P8-04), as [`send_unless_stalled`], in parts of
/// [`RELAY_PART`]. The bytes passed on.
///
/// Not each piece as it comes off the paired server's stream: written
/// one by one, as they came, a 16 MiB read went on to the device in
/// bursts that, past one lost packet, left it holding more packets than
/// QUIC keeps for a stream ("too many gaps in stream buffer"); the
/// end-to-end test lost about half its 16 MiB proxied reads so. In whole
/// parts it lost none of six, though the device's connection still
/// dropped once and the SDK read again.
pub(super) async fn relay_unless_stalled(
    mut from: Box<dyn crate::playback::OriginStream>,
    length: u64,
    send: &mut SendStream,
    stall: Duration,
    counted: Option<&crate::metrics::Counter>,
) -> std::io::Result<u64> {
    let mut relayed = 0u64;
    let mut part = bytes::BytesMut::with_capacity(RELAY_PART);
    let mut done = false;
    while !done {
        let left = length - relayed - part.len() as u64;
        let room = RELAY_PART - part.len();
        let most = usize::try_from(left).map_or(room, |n| n.min(room));
        if most > 0 {
            // A paired server that stops sending fails the read, as a
            // reader that stops taking does.
            let read = tokio::time::timeout(stall, from.read_chunk(most))
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("the paired server sent nothing for {stall:?}"),
                    )
                })?;
            match read? {
                Some(piece) => part.extend_from_slice(&piece),
                None => done = true,
            }
        } else {
            done = true;
        }
        if part.len() == RELAY_PART || (done && !part.is_empty()) {
            let sent = part.len() as u64;
            relayed += sent;
            tokio::time::timeout(stall, send.write_chunk(part.split().freeze()))
                .await
                .map_err(|_| stalled(stall))?
                .map_err(std::io::Error::other)?;
            if let Some(counted) = counted {
                counted.add(sent);
            }
        }
    }
    Ok(relayed)
}

pub(super) fn stalled(stall: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("the reader took nothing for {stall:?}"),
    )
}

/// Wait, for at most [`SIGN_OUT_DRAIN`], for the peer to acknowledge all
/// of a finished stream: until then the stream counts as being answered,
/// so a signed-out device's connection is not closed under its reply.
pub(super) async fn delivered(send: &SendStream) {
    let _ = tokio::time::timeout(SIGN_OUT_DRAIN, send.stopped()).await;
}

/// An RPC request's frame, read as the request it is: once for each
/// request answered (review 2026-10-12).
pub(super) fn decode_request(bytes: &[u8]) -> Result<RpcRequest, codec::CodecError> {
    #[cfg(any(test, feature = "test-support"))]
    crate::test_support::RPC_REQUEST_DECODES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    codec::decode(bytes)
}

/// A refused request's frame, as it came in on its stream.
#[derive(Clone, Copy)]
pub(super) enum Frame<'a> {
    /// An RPC request's frame, and the type it was named by, bounded.
    Rpc(&'a [u8], &'a str),
    Resource(&'a [u8]),
}

/// The last client protocol revision before the reset to 1 (0.16.0): what
/// an app built with SDK 0.15 says.
pub(super) const LAST_BEFORE_RESET: u32 = 15;

/// The refusal of a `Hello` of revision `said`, which is not this
/// server's. `Unsupported`, as servers have always refused one: an SDK of
/// any release reads it as its `UpdateRequired`, where a new error would
/// read as an unknown one. The text says which side is older: a revision
/// up to [`LAST_BEFORE_RESET`] is an app from before the reset, older than
/// this server whatever its number; a higher one is newer than it.
pub(super) fn wrong_revision(said: u32) -> Error {
    let ours = spoolframe_protocol::PROTOCOL_VERSION;
    let which = if said > LAST_BEFORE_RESET {
        "update the server"
    } else {
        "this server needs a newer app"
    };
    Error::Unsupported {
        request: format!("client protocol {said}; this server speaks {ours}: {which}"),
    }
}

/// What a refused `Hello` said of the device, as far as it could be read:
/// a `Hello` from another protocol revision, or one missing a field, may
/// not decode as this build's `Hello`, and still say these.
#[derive(Debug, Default, serde::Deserialize)]
pub(super) struct SaidHello {
    #[serde(default)]
    pub(super) protocol_version: Option<u32>,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    client_version: Option<String>,
}

impl SaidHello {
    /// The `Hello` in an RPC frame, read leniently.
    pub(super) fn of(bytes: &[u8]) -> Self {
        #[derive(serde::Deserialize)]
        struct Wire {
            envelope: Envelope,
        }
        #[derive(serde::Deserialize)]
        struct Envelope {
            request: SaidHello,
        }
        codec::decode::<Wire>(bytes)
            .map(|wire| wire.envelope.request)
            .unwrap_or_default()
    }

    /// `client_name client_version`, bounded, if it said both.
    pub(super) fn client(&self) -> Option<String> {
        let (Some(name), Some(version)) = (&self.client_name, &self.client_version) else {
            return None;
        };
        Some(refusals::bounded(&format!("{name} {version}")))
    }
}

/// What a refused request asked, as far as the refused-request log needs
/// it (finding 46): never a password, PIN or token.
#[derive(Default)]
pub(super) struct Asked {
    /// Its type, as the wire names it.
    pub(super) request: String,
    pub(super) session: Option<SessionId>,
    /// The username a password sign-in gave.
    pub(super) username: Option<String>,
    /// What a wrong credential in it was.
    pub(super) credential: Option<&'static str>,
    /// A trusted device's resume (P4-01), which has no session yet.
    pub(super) resume: bool,
    /// An invite's redemption (P6-01): the username in it is one asked
    /// for, not one tried.
    pub(super) invite: bool,
}

impl Asked {
    pub(super) fn of(frame: Frame<'_>) -> Self {
        match frame {
            Frame::Rpc(bytes, name) => Self::rpc(bytes, name),
            Frame::Resource(bytes) => Self::resource(bytes),
        }
    }

    fn rpc(bytes: &[u8], name: &str) -> Self {
        let request = name.to_owned();
        let Ok(wire) = codec::decode::<RpcRequest>(bytes) else {
            return Self {
                request,
                ..Self::default()
            };
        };
        let mut asked = Self {
            request,
            session: wire.envelope.session,
            ..Self::default()
        };
        match &wire.envelope.request {
            Request::LoginPassword(login) => {
                asked.username = Some(refusals::bounded(&login.username));
            }
            Request::UnlockProfile { .. }
            | Request::SetPin {
                proof: Some(PinProof::Pin { .. }),
                ..
            }
            | Request::ClearPin {
                proof: PinProof::Pin { .. },
            } => asked.credential = Some("wrong PIN"),
            Request::ConfirmPassword(_)
            | Request::ChangePassword(_)
            | Request::SetPin {
                proof: Some(PinProof::Password { .. }),
                ..
            }
            | Request::ClearPin {
                proof: PinProof::Password { .. },
            } => asked.credential = Some("wrong password"),
            Request::FinishPasskeySignIn { .. }
            | Request::FinishConfirmPasskey(_)
            | Request::FinishPasskeyRegistration(_)
            | Request::RedeemInviteWithPasskey(_) => asked.credential = Some("passkey refused"),
            Request::TieFinish { .. } => asked.credential = Some("tie proof refused"),
            Request::FinishPortableSignIn(_) => {
                asked.credential = Some("portable credential refused");
            }
            Request::ResumeProfile { .. } => asked.resume = true,
            Request::RedeemInvite(_)
            | Request::BeginInvitePasskey(_)
            | Request::RedeemPortableInvite(_) => asked.invite = true,
            _ => {}
        }
        asked
    }

    fn resource(bytes: &[u8]) -> Self {
        // `kind` and `session` match every kind in the protocol crate, so a
        // new one is named there before it builds.
        let (request, session) = match codec::decode::<ResourceRequest>(bytes) {
            Ok(request) => (request.kind(), Some(request.session().clone())),
            Err(_) => ("resource", None),
        };
        Self {
            request: request.to_owned(),
            session,
            ..Self::default()
        }
    }
}

/// A resource request's kind, as its span names it: never what it reads.
pub(super) fn resource_kind(request: &Result<ResourceRequest, String>) -> &'static str {
    // `ResourceRequest::kind` matches every kind in the protocol crate.
    request.as_ref().map_or("malformed", ResourceRequest::kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_app_closing_with_no_error_code_is_a_quiet_end() {
        use iroh::endpoint::{ApplicationClose, ConnectionError};
        let closed = |code: u32| {
            ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt::from_u32(code),
                reason: Default::default(),
            })
        };
        assert!(hung_up(&closed(0)));
        for reason in [
            closed(1),
            ConnectionError::LocallyClosed,
            ConnectionError::TimedOut,
            ConnectionError::Reset,
        ] {
            assert!(!hung_up(&reason), "{reason}");
        }
    }
}
