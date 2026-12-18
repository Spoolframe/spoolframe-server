//! What a playback tells the server as it plays, from what the app's
//! player says it does ([`ManagedPlayback::set_state`]).
//!
//! The SDK reports where the player is every 10 s while it plays, at
//! once when it moves backwards, and when it pauses. The positions an app
//! gives itself ([`ManagedPlayback::report_position`]) go at that pace too. The server ends a
//! playback it has not heard from for a while; until it keeps paused
//! playbacks itself, a paused one reports again every 60 s, and a
//! converted one that reads nothing (its buffer is full) reads a byte.
//!
//! The timer runs on the playback's own runtime: nothing the app gives
//! needs to be `Send`. The app pushes the state from its own ticks.

use super::{Inner, ManagedPlayback};
use crate::SdkError;
use spoolframe_protocol::PlaybackPlan;
use spoolframe_types::Delivery;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// What the app's player does now, and where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PlayerState {
    Playing { pos: Duration },
    Paused { pos: Duration },
}

impl PlayerState {
    pub fn position(self) -> Duration {
        match self {
            PlayerState::Playing { pos } | PlayerState::Paused { pos } => pos,
        }
    }
}

/// What a tick sends.
enum Tick {
    Report(super::Pending),
    ReadByte,
    /// The paused place, saved home again ([`ManagedPlayback::keep_home`]).
    KeepHome(super::Place),
}

impl ManagedPlayback {
    /// How often a playing playback reports where it is: what play
    /// history asks for, one report crediting at most 30 s of play, and
    /// what the server's operations pool can take.
    pub const PROGRESS_EVERY: Duration = Duration::from_secs(10);
    /// How often an idle playback is used, so the server does not end it.
    pub const KEEP_ALIVE: Duration = Duration::from_secs(60);
    /// How long it plays on end before its restart budget is whole again.
    pub const REFILL_AFTER: Duration = Duration::from_secs(120);
    /// A move back of more than this is a seek back, reported at once;
    /// less is a player's jitter.
    pub(super) const BACKWARDS: Duration = Duration::from_secs(1);

    /// What the player does now: call it from the player's own ticks,
    /// and on every play, pause and seek. The SDK reports from it, at a
    /// seek's target while the seek is in flight
    /// ([`Self::seek_started`]).
    pub fn set_state(&self, player: PlayerState) -> Result<(), SdkError> {
        let mut state = self.0.state.lock();
        let (at, _) = state.gate.position(player.position());
        let player = match player {
            PlayerState::Playing { .. } => PlayerState::Playing { pos: at },
            PlayerState::Paused { .. } => PlayerState::Paused { pos: at },
        };
        if state.finishing || state.closed {
            return Err(SdkError::PlaybackClosed);
        }
        if let Some(ended) = &state.ended {
            return Err(ended.clone());
        }
        let before = state.player.replace(player);
        let pos = player.position();
        let still_paused = matches!(before, Some(PlayerState::Paused { .. })) && state.paused();
        let was = state.place;
        if still_paused {
            state.stay(super::Place::now(pos));
        } else {
            state.set_position(pos);
        }
        state.moved += 1;
        let report = match (before, player) {
            // Still paused: a move the jitter rule did not absorb (a seek
            // while paused) is a new place, sent at once, as a pause is
            // (FD-110: else what was read before the end was the old one).
            _ if still_paused => !was
                .zip(state.place)
                .is_some_and(|(was, now)| was.same_visit(&now)),
            (_, PlayerState::Paused { .. }) => true,
            (Some(before), PlayerState::Playing { pos }) => {
                pos + Self::BACKWARDS < before.position()
            }
            (None, PlayerState::Playing { .. }) => false,
        };
        match player {
            PlayerState::Playing { .. } => {
                state.playing_since.get_or_insert_with(Instant::now);
                // The viewer plays: a playback the server ended under the
                // pause is resumed at its next report or read.
                state.server_ended = false;
            }
            PlayerState::Paused { .. } => state.playing_since = None,
        }
        if report {
            state.queue_here();
            state.report_now = true;
            self.0.notify.notify_one();
        }
        Ok(())
    }

    /// Whether an idle playback must be used to stay alive: true until
    /// the server says it keeps paused playbacks.
    #[cfg(test)]
    pub(crate) fn set_keepalive_needed(&self, needed: bool) {
        self.0.state.lock().keepalive_needed = needed;
    }

    /// The tick an idle playback gets once [`Self::KEEP_ALIVE`] has
    /// passed unused, now, rather than wait a minute of real time on
    /// links a paused clock would break. This crate's own tests only.
    #[cfg(test)]
    pub(crate) async fn keep_alive_now(&self) {
        {
            let mut state = self.0.state.lock();
            if let Some(idle) = Instant::now().checked_sub(Self::KEEP_ALIVE) {
                state.contact = idle;
                state.read_at = idle;
                // The player has been where it is that long too.
                if let Some(place) = state.place.as_mut() {
                    place.since = idle;
                }
            }
        }
        self.on_tick().await;
    }

    /// Report where the player is, then stop: after every report queued
    /// before it. A [`Self::close`] at the last position known: it never
    /// starts a playback, and the playback is closed whatever the server
    /// answers ([`PlayerSession`](super::PlayerSession)'s `end` and the
    /// end of the playback before a `start`).
    pub async fn flush_and_close(&self) -> Result<(), SdkError> {
        let at = {
            let state = self.0.state.lock();
            state.position.map(|at| state.place_of(at))
        };
        self.close_at(at, super::Ending::Close).await
    }

    /// What this tick sends, if anything.
    fn tick(&self) -> Option<Tick> {
        let mut state = self.0.state.lock();
        if state.finishing || state.closed || state.ended.is_some() {
            return None;
        }
        let now = Instant::now();
        if let Some(since) = state.playing_since
            && now.duration_since(since) >= Self::REFILL_AFTER
        {
            state.resumes.clear();
            state.playing_since = Some(now);
        }
        let keep_alive = state.keepalive_needed;
        match state.player? {
            PlayerState::Playing { pos } => {
                let progressive = matches!(
                    state.playback.plan,
                    PlaybackPlan::Converted {
                        delivery: Delivery::Progressive,
                        ..
                    }
                );
                // A full buffer reads nothing; the encode must not idle out.
                if keep_alive
                    && progressive
                    && now.duration_since(state.read_at) >= Self::KEEP_ALIVE
                {
                    state.pending = Some(state.pending_at(pos));
                    return Some(Tick::ReadByte);
                }
                Some(Tick::Report(state.pending_at(pos)))
            }
            PlayerState::Paused { pos } => {
                // A paired server's film played from there: its play at
                // the user's own server is kept open by a save a minute,
                // whatever became of the playback (FD-110).
                if now.duration_since(state.home_heard) >= Self::KEEP_ALIVE
                    && let Some(place) = state.place
                    && self.0.backend.end_saves(&state.playback.handle)
                {
                    state.home_heard = now;
                    return Some(Tick::KeepHome(place));
                }
                // Ended under the pause: nothing keeps it alive, and
                // nothing starts it, until the player plays. A position
                // not saved yet (refused for now) is tried again each
                // KEEP_ALIVE, until it is saved or refused for good.
                if state.server_ended {
                    let unsaved = state.pending?;
                    if now.duration_since(state.contact) < Self::KEEP_ALIVE {
                        return None;
                    }
                    state.contact = now;
                    return Some(Tick::Report(unsaved));
                }
                if !keep_alive || now.duration_since(state.contact) < Self::KEEP_ALIVE {
                    return None;
                }
                // A paired server's item reports home, not to the
                // server that plays it: that one is kept by a read.
                if self.0.backend.route().is_some() {
                    // The latest place, not the pause's: a report since
                    // (`report_position`) may have moved it, and the read
                    // may find the playback ended, saving this.
                    let at = state.position.unwrap_or(pos);
                    state.pending = Some(state.pending_at(at));
                    return Some(Tick::ReadByte);
                }
                Some(Tick::Report(state.pending_at(pos)))
            }
        }
    }

    async fn on_tick(&self) {
        let Some(tick) = self.tick() else { return };
        if let Tick::KeepHome(place) = tick {
            return self.keep_home(place).await;
        }
        let paused = self.0.state.lock().paused();
        if let Tick::ReadByte = tick
            && paused
        {
            self.keep_paused_alive().await;
        } else if let Tick::ReadByte = tick {
            let playback = self.snapshot();
            let read = match playback.plan {
                PlaybackPlan::Converted {
                    delivery: Delivery::Progressive,
                    ..
                } => self.read_chunk(&playback, 0, 1).await.map(drop),
                PlaybackPlan::Converted { .. } => self
                    .manifest(spoolframe_protocol::ManifestKind::Media, 0)
                    .await
                    .map(drop),
                _ => self.read(0, 1).await.map(drop),
            };
            if let Err(error) = read {
                tracing::debug!(%error, "keeping the playback alive");
            }
        }
        if let Tick::Report(pos) = tick {
            self.0.state.lock().pending = Some(pos);
        }
        if let Err(error) = self.flush_inner().await {
            let _ = self.0.errors.send(error);
        }
    }
}

impl ManagedPlayback {
    /// A paused paired server's item's keep-alive read, on its handle as
    /// it is: one the server ended is not started again for it
    /// ([`super::State::server_ended`]), only when the player plays.
    async fn keep_paused_alive(&self) {
        let playback = self.snapshot();
        let backend = &self.0.backend;
        let read = match playback.plan {
            PlaybackPlan::Converted {
                delivery: Delivery::Progressive,
                ..
            } => backend
                .read_chunk(&playback.handle, playback.epoch, 0, 1)
                .await
                .map(drop),
            PlaybackPlan::Converted { .. } => backend
                .manifest(
                    &playback.handle,
                    spoolframe_protocol::ManifestKind::Media,
                    0,
                )
                .await
                .map(drop),
            _ => backend.read(&playback.handle, 0, 1).await.map(drop),
        };
        match read {
            Ok(()) => self.0.state.lock().contact = Instant::now(),
            Err(SdkError::PlaybackExpired) => {
                let mut state = self.0.state.lock();
                if state.playback.handle == playback.handle {
                    state.server_ended = true;
                }
            }
            Err(error) => {
                // An admin's stop ends it for good, as any use's does.
                self.latch(&playback.handle, &error);
                tracing::debug!(%error, "keeping the paused playback alive");
            }
        }
    }
}

/// Tick for the playback, on its own runtime, until it is dropped.
pub(super) fn follow(inner: &Arc<Inner>) {
    let weak = Arc::downgrade(inner);
    inner.runtime.spawn(async move {
        let mut ticks = tokio::time::interval(ManagedPlayback::PROGRESS_EVERY);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            let Some(inner) = weak.upgrade() else { return };
            ManagedPlayback(inner).on_tick().await;
        }
    });
}
