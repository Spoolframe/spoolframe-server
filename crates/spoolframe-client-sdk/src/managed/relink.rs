//! A playing playback asks after itself when its server's connection is
//! back: the link was lost (the network dropped, or the server restarted
//! and said so) and a new connection replaced it.
//!
//! Before, a playback noticed only at its next use, and an app whose
//! reader broke called [`ManagedPlayback::restart`]. Now, as soon as the
//! new connection is up, it reports where the viewer is, on the handle it
//! has. That report is the question:
//!
//! - answered: the server still holds the playback (a blip, a Wi-Fi
//!   roam, the server's `disconnect_grace`), and nothing changes. An
//!   AirPlay or HTTP stream bound to the handle plays on;
//! - [`SdkError::PlaybackExpired`]: the server ended it (it restarted, or
//!   the playback idled out). It is resumed, as any use of it that finds
//!   it ended resumes it ([`Restart::Resume`]): at the last known
//!   position, under the restart budget ([`ManagedPlayback::MAX_RESUMES`]),
//!   and only if it plays the same way;
//! - [`SdkError::PlaybackStopped`]: an admin stopped it, also while the
//!   device was away. It is over ([`ManagedPlayback::stopped`]), and not
//!   started again.
//!
//! So a playback is never started again while the server holds it, and
//! no second one is started beside it.
//!
//! Only a playback the player says is playing ([`ManagedPlayback::set_state`])
//! asks, and only while it is not closing: checked under the control
//! lock, so a pause, a close or a finish while it waited for the lock is
//! not undone. A paused one, or one whose player never said, is left as
//! before: its next use (a paused one's keep-alive) resumes it if the
//! server ended it.
//!
//! A paired server's item ([`super::routed`]) does not ask: its progress
//! goes to the user's own server, by its `fed:` id, so a report says
//! nothing of the handle the paired server holds. It is resumed at its
//! next use, as before.

use super::{Inner, ManagedPlayback, Restart, WeakPlayback};
use crate::{PlayerState, SdkError};
use spoolframe_protocol::PlaybackHandle;
use std::sync::Arc;
use std::time::Duration;

/// Follow the server's connection, on the playback's own runtime, until
/// the playback is gone. A link replaced by the client (its addresses or
/// relays changed, a new identity trusted) is followed in its place: the
/// first connection of the new one is a new connection too.
pub(super) fn follow(inner: &Arc<Inner>) {
    let Some(mut link) = inner.backend.connection() else {
        return;
    };
    let weak = WeakPlayback(Arc::downgrade(inner));
    let mut gone = inner.gone.subscribe();
    // Counted now, not when the task first runs: a connection lost and
    // replaced before then is one this playback was on.
    let mut seen = link.connects();
    inner.runtime.spawn(async move {
        loop {
            let connects = tokio::select! {
                connects = link.connected_after(seen) => connects,
                // Only ever an error: the playback was dropped.
                _ = gone.changed() => return,
            };
            let Some(this) = weak.upgrade() else { return };
            match connects {
                Some(connects) => {
                    seen = connects;
                    this.ask_after_itself().await;
                }
                None => {
                    let Some(next) = this.0.backend.connection() else {
                        return;
                    };
                    link = next;
                    seen = 0;
                }
            }
        }
    });
}

impl ManagedPlayback {
    /// The live handle and where the viewer is, while the player says it
    /// plays.
    fn playing(&self) -> Option<(PlaybackHandle, Duration)> {
        let state = self.0.state.lock();
        let live = !state.closed && !state.finishing && state.ended.is_none();
        match state.player {
            Some(PlayerState::Playing { pos }) if live => {
                Some((state.playback.handle.clone(), state.position.unwrap_or(pos)))
            }
            _ => None,
        }
    }

    /// On a new connection: report where the viewer is, and resume the
    /// playback only if the server says it ended it.
    async fn ask_after_itself(&self) {
        let _control = self.0.control.lock().await;
        let Some((old, at)) = self.playing() else {
            return;
        };
        {
            let mut state = self.0.state.lock();
            let pending = state.pending_at(at);
            state.pending.get_or_insert(pending);
        }
        match self.flush_locked().await {
            Ok(()) => {
                tracing::debug!(handle = %old.as_str(), "the server still holds the playback")
            }
            Err(SdkError::PlaybackExpired) => {
                // Asked again: the player may have paused, or the app
                // closed it, while the report was on the link.
                if self.playing().is_none_or(|(now, _)| now != old) {
                    return;
                }
                match self
                    .restart_locked(&old, Restart::Resume { at: None })
                    .await
                {
                    Ok(()) => {
                        tracing::info!(old = %old.as_str(), new = %self.snapshot().handle.as_str(), "resumed on the new connection");
                        if let Err(error) = self.flush_locked().await {
                            tracing::debug!(%error, "the resumed playback's first report failed");
                        }
                    }
                    // Not the app's call: its next use says what it says.
                    Err(error) => {
                        tracing::info!(handle = %old.as_str(), %error, "not resumed on the new connection");
                    }
                }
            }
            Err(error) => {
                tracing::debug!(handle = %old.as_str(), %error, "asked after the playback on the new connection");
            }
        }
    }
}
