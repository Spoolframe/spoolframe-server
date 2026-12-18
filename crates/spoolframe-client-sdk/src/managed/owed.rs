//! What a playback given up still owes its server: its stop, and the
//! last position the link could not carry ([`ManagedPlayback::close`]).
//!
//! A close is the playback's end whatever the server answers: the app gave
//! it up, so it is closed at once. When its stop could not be sent, a task
//! of its own sends it later, holding no part of the playback, so it
//! outlives the app's drop of it. Everything it sends names the handle the
//! playback had, never the item: the last position as that playback's own
//! report, which the server takes only while it holds the playback and in
//! the order of the playback's reports, then the stop. So a late send never
//! writes over what the person watched since, on this device or another,
//! and never starts a playback. A position the server no longer takes on
//! that handle (it ended the playback, or a newer report came) is dropped:
//! a rare offline close loses its last few seconds rather than risk them
//! landing over newer progress.
//!
//! - one the link failed under is tried again on a connected link, a
//!   little later each time;
//! - one refused for now (rate-limited, a server error, a locked profile)
//!   is tried again a while later, [`TRIES`] times in all;
//! - one refused for good, or answered, ends it.
//!
//! It gives up after [`ManagedPlayback::STOP_OWED_FOR`], when the server
//! has let the playback go by itself, and as soon as the client is gone:
//! it reaches the backend through [`PlaybackBackend::reacquire`] only to
//! send, and follows the server's link as the client replaces it.

use super::{ManagedPlayback, ends_for_good};
use crate::{ConnectionState, PlaybackBackend, SdkError, StateWatch};
use spoolframe_protocol::PlaybackHandle;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How many times a stop refused for now is sent in all, after the one
/// that was refused.
pub(super) const TRIES: u32 = 3;

/// How long a refusal for now waits when it does not say.
const LATER: Duration = Duration::from_secs(30);

/// The first wait after the link failed under a request; each one after is
/// twice as long, up to [`BACKOFF_MOST`].
const BACKOFF: Duration = Duration::from_millis(250);
const BACKOFF_MOST: Duration = Duration::from_secs(60);

/// The backend again, while its client is held; `None` once it is gone.
pub type Reacquire = Box<dyn Fn() -> Option<Arc<dyn PlaybackBackend>> + Send + Sync>;

/// What a playback given up still owes.
pub(super) struct Owed {
    pub(super) handle: PlaybackHandle,
    /// The last position, not sent: that playback's report.
    pub(super) position: Option<Duration>,
}

/// What the stop's `error` asks for: `None` for an answer that ends it.
enum Next {
    /// The link failed: again, on a connected link.
    Link,
    /// Refused for now: again after this.
    Later(Duration),
}

fn next(error: &SdkError) -> Option<Next> {
    if error.is_transport() {
        Some(Next::Link)
    } else if ends_for_good(error)
        || matches!(
            error,
            SdkError::PlaybackClosed | SdkError::PlaybackExpired | SdkError::FeatureOff { .. }
        )
    {
        None
    } else if let SdkError::RateLimited { retry_after } = error {
        Some(Next::Later(*retry_after))
    } else {
        Some(Next::Later(LATER))
    }
}

/// Whether the stop that failed with `error` is worth sending again.
pub(super) fn owed_after(error: &SdkError) -> bool {
    next(error).is_some()
}

/// Send what `owed` holds, its stop having failed with `failed`.
pub(super) fn send_later(
    runtime: &tokio::runtime::Handle,
    backend: &Arc<dyn PlaybackBackend>,
    failed: &SdkError,
    mut owed: Owed,
) {
    let Some(first) = next(failed) else { return };
    // The backend itself only when it has no client to keep open.
    let reacquire: Reacquire = backend.reacquire().unwrap_or_else(|| {
        let backend = backend.clone();
        Box::new(move || Some(backend.clone()))
    });
    runtime.spawn(async move {
        let give_up = Instant::now() + ManagedPlayback::STOP_OWED_FOR;
        let mut backoff = BACKOFF;
        let mut tries_left = TRIES;
        let mut next = first;
        loop {
            let wait = match next {
                Next::Link => {
                    let wait = backoff;
                    backoff = (backoff * 2).min(BACKOFF_MOST);
                    wait
                }
                Next::Later(wait) => {
                    // Counted as it is planned: TRIES sends in all.
                    if tries_left == 0 {
                        tracing::debug!(handle = %owed.handle.as_str(), "the playback's stop was refused again; given up");
                        return;
                    }
                    tries_left -= 1;
                    wait
                }
            };
            let until = Instant::now() + wait;
            if until >= give_up {
                tracing::debug!(handle = %owed.handle.as_str(), "the playback's stop was not sent again");
                return;
            }
            tokio::time::sleep_until(until).await;
            if !connected(&reacquire, give_up).await {
                return;
            }
            let Some(backend) = reacquire() else { return };
            if let Some(at) = owed.position {
                match backend.progress(&owed.handle, at).await {
                    Err(error) if error.is_transport() => {
                        next = Next::Link;
                        continue;
                    }
                    // Taken, or not on this handle any more: either way,
                    // never by item.
                    _ => owed.position = None,
                }
            }
            match backend.stop(&owed.handle).await {
                Ok(()) => {
                    tracing::debug!(handle = %owed.handle.as_str(), "the playback's stop was sent again");
                    return;
                }
                Err(error) => match self::next(&error) {
                    Some(again) => next = again,
                    None => return,
                },
            }
        }
    });
}

/// Wait until the server's link is connected: the link the client has
/// now, followed as the client replaces it. `false` past `give_up`, or once
/// the client is gone.
async fn connected(reacquire: &Reacquire, give_up: Instant) -> bool {
    loop {
        // Held only to find the link: the wait holds the watch alone.
        let Some(mut link) = reacquire().and_then(|backend| backend.connection()) else {
            // No link to follow (a backend with none): just try.
            return reacquire().is_some();
        };
        match tokio::time::timeout_at(give_up, until_connected(&mut link)).await {
            Ok(true) => return true,
            // The link was replaced, or the client is gone: look again.
            Ok(false) => continue,
            Err(_) => return false,
        }
    }
}

/// `true` once `link` is connected; `false` once its watch ends.
async fn until_connected(link: &mut StateWatch) -> bool {
    if link.current() == ConnectionState::Connected {
        return true;
    }
    while let Some(state) = link.changed().await {
        if state == ConnectionState::Connected {
            return true;
        }
    }
    false
}
