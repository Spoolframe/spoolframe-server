//! How [`Bridge::serve_with`](crate::Bridge::serve_with) treats the
//! connections it takes: how many at once, and from one address; how long
//! a request head and a stalled answer may take; and what a failing
//! accept does.

use std::collections::HashMap;
use std::net::IpAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

/// How [`Bridge::serve_with`](crate::Bridge::serve_with) treats its
/// connections. `Default` is the loopback behaviour
/// [`Bridge::serve`](crate::Bridge::serve) has always had: no cap, no
/// timeout, and an end after twenty failed accepts in a row.
/// [`ServeLimits::exposed`] is for a port other machines reach.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServeLimits {
    /// At most this many connections open at once. The next one waits in
    /// the listener's backlog until one closes.
    pub max_connections: Option<NonZeroUsize>,
    /// At most this many of them from one address. One more from that
    /// address is closed as it is accepted, so the others' turn does not
    /// wait on it.
    pub max_per_address: Option<NonZeroUsize>,
    /// A connection whose next request head is not read in full within
    /// this is closed, an idle kept-alive one too.
    pub header_read_timeout: Option<Duration>,
    /// A connection whose first request head is not read in full within
    /// this is closed. Shorter than `header_read_timeout`: a player asks
    /// as soon as it connects, and waits between requests only later.
    pub first_header_timeout: Option<Duration>,
    /// A connection whose answer has not moved a byte for this long, the
    /// peer taking none of it, is closed. An answer that keeps moving,
    /// however slowly and for however long, is not.
    pub send_idle_timeout: Option<Duration>,
    /// What a failing accept does.
    pub on_accept_error: OnAcceptError,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            max_connections: None,
            max_per_address: None,
            header_read_timeout: None,
            first_header_timeout: None,
            send_idle_timeout: None,
            on_accept_error: OnAcceptError::GiveUpAfter(
                NonZeroU32::new(20).expect("twenty is not zero"),
            ),
        }
    }
}

impl ServeLimits {
    /// For a port other machines reach: at most `max_connections` at once
    /// and 16 from one address; each closed when a request head takes
    /// longer than `header_read_timeout` (the first, longer than 5 s) or
    /// its answer makes no progress for 60 s; and an accept that fails is
    /// tried again for as long as the bridge serves.
    pub fn exposed(max_connections: NonZeroUsize, header_read_timeout: Duration) -> Self {
        Self {
            max_connections: Some(max_connections),
            max_per_address: Some(EXPOSED_PER_ADDRESS),
            header_read_timeout: Some(header_read_timeout),
            first_header_timeout: Some(EXPOSED_FIRST_HEADER.min(header_read_timeout)),
            send_idle_timeout: Some(EXPOSED_SEND_IDLE),
            on_accept_error: OnAcceptError::Retry {
                max_backoff: Duration::from_secs(1),
            },
        }
    }

    /// For an app's own port on 127.0.0.1, which only its player reaches:
    /// no cap and no timeout, as [`Default`]. An accept failure that passes
    /// on its own (the app short of file descriptors for a moment, a
    /// connection aborted before it was taken) is tried again for as long
    /// as it lasts, and the port the player holds keeps answering; any
    /// other ends serving at once. That is a socket the system took back:
    /// the caller notices it no longer takes connections, and replaces it.
    pub fn loopback() -> Self {
        Self {
            on_accept_error: OnAcceptError::RetryTransient {
                max_backoff: Duration::from_secs(1),
            },
            ..Self::default()
        }
    }
}

/// [`ServeLimits::exposed`]'s connections from one address: a player
/// opens a few at a time, and a household's devices each have their own.
const EXPOSED_PER_ADDRESS: NonZeroUsize = NonZeroUsize::new(16).expect("not zero");

/// [`ServeLimits::exposed`]'s wait for a connection's first request head.
const EXPOSED_FIRST_HEADER: Duration = Duration::from_secs(5);

/// [`ServeLimits::exposed`]'s wait for a stalled answer to move: longer
/// than a paused player holds its socket full before it reads again or
/// closes.
const EXPOSED_SEND_IDLE: Duration = Duration::from_secs(60);

/// What [`Bridge::serve_with`](crate::Bridge::serve_with) does when
/// accepting a connection fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnAcceptError {
    /// End after this many failures in a row: the socket is gone (taken
    /// back while an iOS app was suspended), and the caller serves again
    /// on a new listener.
    GiveUpAfter(NonZeroU32),
    /// Try again for ever, waiting longer after each failure in a row, up
    /// to `max_backoff`: what fails now may pass later.
    Retry {
        /// The longest wait between two tries.
        max_backoff: Duration,
    },
    /// As [`Self::Retry`] for a failure that passes on its own: too many
    /// files open, a connection aborted before it was taken, an
    /// interrupted call, no memory or buffers for the moment. Any other
    /// failure ends serving at once: the socket is gone, and retrying it
    /// would only fail again (and log it) until the caller replaces it.
    RetryTransient {
        /// The longest wait between two tries.
        max_backoff: Duration,
    },
}

/// Whether a failed accept may pass if tried again: the listener is
/// fine, the moment is not.
fn transient(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::OutOfMemory
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        return matches!(
            code,
            libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM
        );
    }
    false
}

/// The first wait after a failed accept.
const FIRST_WAIT: Duration = Duration::from_millis(100);

/// The accept failures in a row, and what the next one means.
#[derive(Debug)]
pub(crate) struct AcceptFailures {
    policy: OnAcceptError,
    in_a_row: u32,
}

impl AcceptFailures {
    pub(crate) fn new(policy: OnAcceptError) -> Self {
        Self {
            policy,
            in_a_row: 0,
        }
    }

    /// An accept passed: the count starts again.
    pub(crate) fn reset(&mut self) {
        self.in_a_row = 0;
    }

    /// An accept failed with `error`: how long to wait before the next,
    /// or `None` to stop serving.
    pub(crate) fn next(&mut self, error: &std::io::Error) -> Option<Duration> {
        self.in_a_row = self.in_a_row.saturating_add(1);
        let backoff = |max_backoff: Duration| {
            let doublings = (self.in_a_row - 1).min(16);
            FIRST_WAIT.saturating_mul(1 << doublings).min(max_backoff)
        };
        match self.policy {
            OnAcceptError::GiveUpAfter(most) => (self.in_a_row < most.get()).then_some(FIRST_WAIT),
            OnAcceptError::Retry { max_backoff } => Some(backoff(max_backoff)),
            OnAcceptError::RetryTransient { max_backoff } => {
                transient(error).then(|| backoff(max_backoff))
            }
        }
    }
}

/// The open connections from each address, held to a most.
#[derive(Debug, Clone)]
pub(crate) struct PerAddress {
    most: NonZeroUsize,
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl PerAddress {
    pub(crate) fn new(most: NonZeroUsize) -> Self {
        Self {
            most,
            open: Arc::default(),
        }
    }

    /// A place for one more connection from `address`, held until it
    /// drops; `None` when that address has its most open already.
    pub(crate) fn admit(&self, address: IpAddr) -> Option<AddressSlot> {
        let mut open = self.open.lock().expect("never poisoned");
        let count = open.entry(address).or_default();
        if *count >= self.most.get() {
            return None;
        }
        *count += 1;
        Some(AddressSlot {
            open: self.open.clone(),
            address,
        })
    }
}

/// One open connection's place in its address's count.
#[derive(Debug)]
pub(crate) struct AddressSlot {
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
    address: IpAddr,
}

impl Drop for AddressSlot {
    fn drop(&mut self) {
        let mut open = self.open.lock().expect("never poisoned");
        if let Some(count) = open.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.address);
            }
        }
    }
}

/// A connection's socket whose writes fail once one has made no progress
/// for `idle`: the answer it was sending ends, and so does the
/// connection. Reads pass through, and so does everything with no `idle`.
pub(crate) struct SendIdle<T> {
    inner: T,
    idle: Option<Duration>,
    /// Since the write now waiting began to wait.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<T> SendIdle<T> {
    pub(crate) fn new(inner: T, idle: Option<Duration>) -> Self {
        Self {
            inner,
            idle,
            stalled: None,
        }
    }

    /// `polled`, a write's poll: on progress the wait starts again; still
    /// waiting past `idle`, it fails.
    fn progress<R>(
        &mut self,
        cx: &mut Context<'_>,
        polled: Poll<std::io::Result<R>>,
    ) -> Poll<std::io::Result<R>> {
        if polled.is_ready() {
            self.stalled = None;
            return polled;
        }
        let Some(idle) = self.idle else {
            return polled;
        };
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
        ready!(stalled.as_mut().poll(cx));
        Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the answer made no progress",
        )))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for SendIdle<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for SendIdle<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.progress(cx, polled)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.progress(cx, polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let polled = Pin::new(&mut self.inner).poll_flush(cx);
        self.progress(cx, polled)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let polled = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.progress(cx, polled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_without_limits_still_gives_up_after_twenty_failures() {
        let mut failures = AcceptFailures::new(ServeLimits::default().on_accept_error);
        let waits: Vec<_> = std::iter::from_fn(|| failures.next(&busy()))
            .take(100)
            .collect();
        assert_eq!(waits.len(), 19);
    }

    #[test]
    fn a_passed_accept_starts_the_count_again() {
        let mut failures = AcceptFailures::new(ServeLimits::default().on_accept_error);
        for _ in 0..19 {
            failures.next(&busy());
        }
        failures.reset();
        assert_eq!(failures.next(&busy()), Some(FIRST_WAIT));
    }

    #[test]
    fn an_exposed_port_never_stops_accepting() {
        let limits =
            ServeLimits::exposed(NonZeroUsize::new(1).expect("one"), Duration::from_secs(1));
        let mut failures = AcceptFailures::new(limits.on_accept_error);
        let waits: Vec<_> = std::iter::from_fn(|| failures.next(&busy()))
            .take(10_000)
            .collect();
        assert_eq!(waits.len(), 10_000);
        assert_eq!(waits[0], FIRST_WAIT);
        assert_eq!(waits.iter().max(), Some(&Duration::from_secs(1)));
    }

    /// A failure that passes: a connection aborted before it was taken.
    /// By its kind, so on every platform.
    fn busy() -> std::io::Error {
        std::io::ErrorKind::ConnectionAborted.into()
    }

    // The errno tests: libc is a dependency on unix only.
    #[cfg(unix)]
    #[test]
    fn a_loopback_port_stops_at_once_when_its_socket_is_gone() {
        let mut failures = AcceptFailures::new(ServeLimits::loopback().on_accept_error);
        assert_eq!(failures.next(&busy()), Some(FIRST_WAIT));
        let gone = std::io::Error::from_raw_os_error(libc::EBADF);
        assert_eq!(failures.next(&gone), None);
        let invalid = std::io::Error::from_raw_os_error(libc::EINVAL);
        assert_eq!(failures.next(&invalid), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_loopback_port_waits_out_every_failure_that_passes() {
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EINTR,
            libc::EAGAIN,
        ] {
            let mut failures = AcceptFailures::new(ServeLimits::loopback().on_accept_error);
            let error = std::io::Error::from_raw_os_error(code);
            assert!(
                std::iter::from_fn(|| failures.next(&error))
                    .take(100)
                    .count()
                    == 100,
                "errno {code} is waited out"
            );
        }
    }

    #[test]
    fn a_loopback_port_never_stops_accepting() {
        let mut failures = AcceptFailures::new(ServeLimits::loopback().on_accept_error);
        let waits: Vec<_> = std::iter::from_fn(|| failures.next(&busy()))
            .take(10_000)
            .collect();
        assert_eq!(waits.len(), 10_000);
        assert_eq!(waits.iter().max(), Some(&Duration::from_secs(1)));
    }

    #[test]
    fn an_address_s_place_is_given_back_when_its_connection_closes() {
        let per = PerAddress::new(NonZeroUsize::new(1).expect("one"));
        let here = IpAddr::from([192, 0, 2, 1]);
        let there = IpAddr::from([192, 0, 2, 2]);
        let first = per.admit(here).expect("the first");
        assert!(per.admit(here).is_none());
        assert!(per.admit(there).is_some(), "another address has its own");
        drop(first);
        assert!(per.admit(here).is_some());
    }
}
