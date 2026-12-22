//! The loopback bridge a URL player reads from (the `hls-bridge`
//! feature): an HTTP/1.1 server on 127.0.0.1 that answers each request
//! with SDK reads. The serving is `spoolframe-hls-bridge` (the same crate
//! the server serves AirPlay from); this keeps the app's side: one bridge
//! for the app, its listener on 127.0.0.1, and a new listener when the
//! system takes a suspended app's socket back.
//!
//! The playbacks it serves are the registry in `resources.rs`, which
//! reads them by name without HTTP too. An open playback is served under
//! its own token,
//! `http://127.0.0.1:<port>/<token>/…`: `file` for direct play, or the
//! server's HLS names (`master.m3u8`, `media.m3u8`, segments, subtitles).
//! Only this machine can connect, and only with a playback's token.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use spoolframe_client_sdk::types::MediaId;
use spoolframe_client_sdk::{ConversionDelivery, PlaybackQuality, Selection};
use spoolframe_hls_bridge::ServeLimits;
use tokio::net::TcpListener;

use crate::error::SpoolError;
use crate::playback::{RegisteredPlayback, SpoolPlayback, open, play_options, registered};
use crate::resources::bridge;
use crate::runtime::run;
use crate::session::SpoolSession;
use crate::values::{AudioOutput, ScreenCapabilities};

/// The listening socket's port, and its accept loop.
pub(crate) static LISTENER: tokio::sync::Mutex<Option<(u16, tokio::task::AbortHandle)>> =
    tokio::sync::Mutex::const_new(None);

#[uniffi::export]
impl SpoolSession {
    /// Start playing `id` for a URL player: `open_playback`, served on
    /// the loopback bridge, at `info().url`.
    #[uniffi::method(default(delivery = None, audio = None, source = None))]
    #[allow(clippy::too_many_arguments)]
    pub async fn play(
        &self,
        id: MediaId,
        start: Option<Duration>,
        tracks: Option<Selection>,
        quality: PlaybackQuality,
        display: Option<ScreenCapabilities>,
        delivery: Option<ConversionDelivery>,
        audio: Option<AudioOutput>,
        source: Option<spoolframe_client_sdk::PlaySource>,
    ) -> Result<Arc<SpoolPlayback>, SpoolError> {
        let session = self.session.clone();
        let options = play_options(start, quality, display, delivery, audio, source);
        let opened = run(async move {
            let opened = open(session, id, tracks, options).await?;
            serve_opened(opened).await
        })
        .await?;
        Ok(SpoolPlayback::new(opened))
    }
}

#[uniffi::export]
impl SpoolPlayback {
    /// The URL it plays at on the loopback bridge, serving it there first
    /// if it isn't yet: from then on, its new plans are served too.
    pub async fn url(&self) -> Result<String, SpoolError> {
        // Before serving: a move from here on serves its new plan.
        self.served.store(true, Ordering::Relaxed);
        let token = self.token();
        let url = run({
            let token = token.clone();
            async move { serve(&token).await }
        })
        .await;
        // Moved on while this served the old plan: the move served the
        // new one, its URL in `info()`.
        if self.token() != token
            && let Some(url) = self.info().url
        {
            return Ok(url);
        }
        let url = url?;
        // Ignored should the player have moved on meanwhile.
        self.set_url(&token, url.clone());
        Ok(url)
    }
}

/// `opened`, a playback just started, served on the bridge, its URL
/// set; on failure its playback is closed, and dropping it closes the
/// token.
pub(crate) async fn serve_opened(
    opened: RegisteredPlayback,
) -> Result<RegisteredPlayback, SpoolError> {
    let managed = opened.0.as_ref().map(|o| o.playback.managed.clone());
    let served = serve_token(opened).await;
    if served.is_err()
        && let Some(managed) = managed
    {
        let _ = managed.close().await;
    }
    served
}

/// `opened`'s token served on the bridge, its URL set; on failure
/// dropping it closes the token, and its playback is left open.
pub(crate) async fn serve_token(
    mut opened: RegisteredPlayback,
) -> Result<RegisteredPlayback, SpoolError> {
    let current = opened.0.as_mut().expect("owned result");
    let url = serve(&current.playback.token).await?;
    current.start.url = Some(url);
    Ok(opened)
}

/// Serve the open playback `token` on the bridge, as its plan says (the
/// file, or the server's HLS): its URL.
async fn serve(token: &str) -> Result<String, SpoolError> {
    let Some(playback) = registered(token) else {
        return Err(SpoolError::PlaybackExpired);
    };
    let Some(stream) = &playback.stream else {
        return Err(SpoolError::CannotPlay {
            reasons: vec![format!(
                "this device can't take the server's plan: {:?}",
                playback.managed.snapshot().plan
            )],
        });
    };
    let base = base().await.map_err(|e| SpoolError::Bridge {
        message: e.to_string(),
    })?;
    // Registered with the bridge when it was opened: served now.
    let entry = stream.kind().entry();
    Ok(format!("{base}/{token}/{entry}"))
}

/// The bridge's base URL, starting it on first use. Runs on the core's
/// runtime. iOS takes a suspended app's listening sockets back (the
/// screen locked while paused, another app in front): one that refuses
/// connections is replaced by a new one, on a new port, serving the same
/// playbacks.
pub(crate) async fn base() -> std::io::Result<String> {
    let mut listening = LISTENER.lock().await;
    if let Some((port, task)) = listening.as_ref()
        && !task.is_finished()
        && !refused(*port).await
    {
        return Ok(format!("http://127.0.0.1:{port}"));
    }
    // Bound before the old one is let go: should this fail (the app out of
    // descriptors), the old listener, and the player's URL with it, stays.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    if let Some((old, task)) = listening.take() {
        tracing::info!(port = old, "bridge stopped listening: starting it again");
        task.abort();
    }
    // Accept failures are retried, not given up on: a transient one
    // (EMFILE, ECONNABORTED) mid-playback would otherwise end the loop, and
    // the player's URL with it, until the next base(). A socket really
    // gone refuses connections, and the check above replaces it.
    let limits = ServeLimits::loopback();
    let task =
        tokio::spawn(async move { bridge().serve_with(listener, limits).await }).abort_handle();
    *listening = Some((port, task));
    Ok(format!("http://127.0.0.1:{port}"))
}

/// Whether the bridge's socket on `port` refuses connections: nothing
/// listens there any more. Any other failure (the app out of descriptors,
/// a full backlog timing out) can't tell, and the listener is kept: taking
/// a healthy one down would end the player's URL.
async fn refused(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(all(test, unix))]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// The soft limit on open files, set to `limit`: what it was.
    fn files_limit(limit: Option<libc::rlim_t>) -> libc::rlim_t {
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `now` is a valid rlimit for both calls.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut now), 0);
            let was = now.rlim_cur;
            if let Some(limit) = limit {
                now.rlim_cur = limit;
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &now), 0);
            }
            was
        }
    }

    /// Whether the test is in a process of its own, as nextest runs each:
    /// one that lowers the process's open-files limit runs only then.
    fn alone() -> bool {
        let alone = std::env::var_os("NEXTEST_RUN_ID").is_some();
        if !alone {
            eprintln!(
                "skipped: lowers the process's open-files limit, so it runs only under nextest (a process per test)"
            );
        }
        alone
    }

    /// The process out of file descriptors from now on: the next one it
    /// would get is past the limit. The limit it had.
    async fn out_of_files() -> libc::rlim_t {
        use std::os::fd::AsRawFd;
        let next = tokio::fs::File::open("/dev/null")
            .await
            .expect("opens")
            .as_raw_fd();
        files_limit(Some(next as libc::rlim_t))
    }

    /// A player connected to the bridge on `port`.
    async fn connected(port: u16) -> tokio::net::TcpStream {
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connects")
    }

    /// The process out of file descriptors for a while (EMFILE on every
    /// accept, longer than the default's twenty tries) while a player holds
    /// a connection in the backlog: once it passes, the player is answered
    /// on the port it has. Lowers the process's own limit, so it runs only
    /// in a process of its own, as nextest runs each test: under `cargo
    /// test` the other tests in the process would run out of files too.
    /// (A test binary of its own would need `base()` public.)
    #[tokio::test(start_paused = true)]
    async fn the_loopback_bridge_answers_after_a_moment_out_of_files() {
        if !alone() {
            return;
        }
        let port = port_of(&base().await.expect("listens"));
        // The player's socket made first, connected only once the process
        // is out of descriptors: the bridge can't have taken it before.
        let player = tokio::net::TcpSocket::new_v4().expect("a socket");
        let was = out_of_files().await;
        // Connected in the backlog (the kernel's), not accepted.
        let player = player
            .connect(([127, 0, 0, 1], port).into())
            .await
            .expect("connects");
        tokio::time::sleep(Duration::from_secs(10)).await;
        files_limit(Some(was));
        answered(player).await;
    }

    /// The port in a `base()` URL.
    fn port_of(base: &str) -> u16 {
        base.rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .expect("a port")
    }

    /// The request of `player`, connected to the bridge, answered over HTTP.
    async fn answered(mut player: tokio::net::TcpStream) {
        player
            .write_all(b"GET /nothing/file HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("sends");
        let mut head = [0; 9];
        player.read_exact(&mut head).await.expect("an answer");
        assert_eq!(&head, b"HTTP/1.1 ");
    }

    /// `base()` called while the app is out of descriptors (its check
    /// can't connect, and a new listener couldn't bind): the listener the
    /// player has is kept, on its port, and still answers. Same process
    /// limit as above, so nextest only. Real time: the check's timeout
    /// must not fire before loopback answers.
    #[tokio::test]
    async fn base_keeps_a_healthy_listener_while_out_of_files() {
        if !alone() {
            return;
        }
        let port = port_of(&base().await.expect("listens"));
        let was = out_of_files().await;
        let again = base().await;
        files_limit(Some(was));
        assert_eq!(port_of(&again.expect("the same bridge")), port);
        answered(connected(port).await).await;
    }

    /// A listener that really is gone (its port refuses connections) is
    /// replaced by one on a new port that answers.
    #[tokio::test]
    async fn base_replaces_a_listener_that_refuses() {
        // Bound and never listening: the port refuses connections, and
        // stays this socket's, so the OS can't give it to anything else
        // (the replacement listener included) while the test runs.
        let held = tokio::net::TcpSocket::new_v4().expect("a socket");
        held.bind(([127, 0, 0, 1], 0).into()).expect("binds");
        let closed = held.local_addr().expect("an address").port();
        // An accept loop still running, on a port nothing listens on: what
        // a socket the system took back looks like.
        let task = tokio::spawn(std::future::pending::<()>()).abort_handle();
        *LISTENER.lock().await = Some((closed, task));
        let port = port_of(&base().await.expect("listens again"));
        assert_ne!(port, closed);
        answered(connected(port).await).await;
    }
}
