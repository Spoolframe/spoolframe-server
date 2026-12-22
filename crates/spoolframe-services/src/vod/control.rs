//! The control transaction (RFC-016 §3.5): a playback's progress, a
//! track or its quality changed, a seek and a stop, each as one service
//! operation. Taken in the order the handler took them: the playback's
//! control lock, then its session's, endpoint's and revision's checks,
//! then a paired server's playback's control passed on to it, then the
//! change here. QUIC requests may arrive concurrently; the lock serialises
//! those on one playback, and each re-reads the playback under it.

use std::time::Duration;

use spoolframe_protocol::{
    BitmapSubtitles, PlaybackHandle, PlaybackPlan, Quality, SeenPath, Selection,
};
use spoolframe_types::{DisplayCapabilities, MediaKind};

use super::{NextUpOf, PlayCaps, Vod, VodError, scoped};
use crate::context::{Caller, Seat};
use crate::planner;
use crate::playback::{
    Changed, OriginChanged, OriginCommand, OriginReplan, PlaybackError, Restart, RestartTimes,
    Using,
};
use crate::principal::Who;
use crate::tracks::{self, TrackOverride};

/// What a re-plan is made with: the device's ask, beside the change.
#[derive(Debug, Clone)]
pub struct Replan {
    pub bitmap: BitmapSubtitles,
    /// Where the viewer is: the conversion restarts there.
    pub position_ms: u64,
    /// What the screen shows now (PGPU-06), if the device said.
    pub display: Option<DisplayCapabilities>,
    /// The share a paired server plays it on to its own device over
    /// (P8-04, PX-46), if it said.
    pub onward_share: Option<u64>,
}

/// A control of a playback.
pub enum Control<'a> {
    /// Where the viewer is (client/1: `UpdatePlaybackProgress`).
    Progress { sequence: u64, position_ms: u64 },
    /// Its subtitle (`None`: off), planned again.
    Subtitle {
        subtitle: Option<u32>,
        replan: Replan,
    },
    /// Its audio track, planned again.
    Audio { audio: u32, replan: Replan },
    /// Its quality, planned again.
    Quality { quality: Quality, replan: Replan },
    /// Its conversion restarted at `position_ms`.
    Seek { position_ms: u64 },
    /// Its end. `before_end` runs once the stop is let through, just
    /// before the playback ends: what the handler stops telling the
    /// device of its end, which it asked for itself.
    Stop {
        before_end: Box<dyn FnOnce() + Send + 'a>,
    },
}

impl Control<'_> {
    /// Its name, for its span.
    fn call(&self) -> &'static str {
        match self {
            Self::Progress { .. } => "progress",
            Self::Subtitle { .. } => "change_subtitle",
            Self::Audio { .. } => "change_audio",
            Self::Quality { .. } => "change_quality",
            Self::Seek { .. } => "seek",
            Self::Stop { .. } => "stop",
        }
    }
}

/// What a control did.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "made once per control and moved straight into its reply, as the reply's own variant is"
)]
pub enum Controlled {
    /// Taken (progress, a stop).
    Done,
    /// Planned again, as the device's link read once for it.
    Changed {
        plan: PlaybackPlan,
        size: u64,
        epoch: u32,
        wan: Option<bool>,
        seen_path: SeenPath,
    },
    /// Its conversion restarted at a seek: its epoch now.
    Seeked { epoch: u32 },
}

/// A track a playing playback is changed to.
#[derive(Debug, Clone, Copy)]
enum TrackChange {
    /// `ChangeSubtitle`'s; `None` turns subtitles off.
    Subtitle(Option<u32>),
    /// `ChangeAudio`'s.
    Audio(u32),
}

impl TrackChange {
    /// The playback's `current` selection with this track in it, and the
    /// restart it times as; an audio track the item lacks is refused.
    fn applied(
        self,
        current: Selection,
        descriptor: &spoolframe_media::MediaDescriptor,
    ) -> Result<(Selection, Restart), VodError> {
        match self {
            Self::Subtitle(subtitle) => Ok((
                Selection {
                    subtitle,
                    ..current
                },
                Restart::Subtitle,
            )),
            Self::Audio(audio) => {
                if descriptor.audio.get(audio as usize).is_none() {
                    return Err(VodError::Invalid(format!(
                        "the item has no audio track {audio}"
                    )));
                }
                Ok((
                    Selection {
                        audio: Some(audio),
                        ..current
                    },
                    Restart::Audio,
                ))
            }
        }
    }
}

impl Vod<'_> {
    /// `command` on `caller`'s playback `handle`, held by `seat`, which
    /// the device expects at `expected_revision` (none for a progress
    /// report, which is not checked against it): the whole transaction,
    /// with what it did and the playback's link as read for it.
    pub async fn control(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        handle: &PlaybackHandle,
        expected_revision: Option<u64>,
        command: Control<'_>,
    ) -> Result<Controlled, VodError> {
        let call = command.call();
        scoped(
            caller,
            call,
            self.transaction(caller, seat, handle, expected_revision, command),
        )
        .await
    }

    async fn transaction(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        handle: &PlaybackHandle,
        expected_revision: Option<u64>,
        command: Control<'_>,
    ) -> Result<Controlled, VodError> {
        let playbacks = &self.services.playbacks;
        // Held across preparation and publication; the handle is read again
        // under it. QUIC requests may arrive concurrently. Not for a
        // progress report: it changes no revision and no conversion, and
        // its watch-state save may wait on the catalog or the store, while
        // every media read of the playback takes this lock. Reports are
        // ordered by their own lock and sequence, and a stop takes that
        // lock too ([`Self::stop`]).
        let control = if matches!(command, Control::Progress { .. }) {
            None
        } else {
            Some(
                playbacks
                    .control(
                        handle,
                        &caller.session,
                        &spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes()),
                    )
                    .await
                    .map_err(PlaybackError::from)?,
            )
        };
        if control.is_some() {
            // Only the session and endpoint that started it may control or
            // end it; and only at the revision the client expects.
            let revision = self
                .use_playback_with(caller, handle, Using::Plays, |p| p.revision)
                .await?;
            if expected_revision != Some(revision) {
                return Err(VodError::RevisionConflict(revision));
            }
        }
        // A playback played from a paired server through this one (P8-04):
        // its re-plans are that server's, passed through. Its progress is
        // kept here too, and its stop ends it here, which stops it there.
        match command {
            Control::Progress {
                sequence,
                position_ms,
            } => {
                if let Ok(Some(remote)) = self
                    .use_playback_with(caller, handle, Using::Reports, |p| p.remote.clone())
                    .await
                {
                    // What keeps SA's session and playback while the device
                    // is paused: once checked here, as below.
                    tokio::spawn(async move {
                        let _ = remote
                            .control(OriginCommand::Progress {
                                sequence,
                                position_ms,
                            })
                            .await;
                    });
                }
                self.progress(caller, handle, sequence, position_ms).await
            }
            Control::Stop { before_end } => self.stop(caller, handle, before_end).await,
            command => {
                if let Some(remote) = self
                    .use_playback_with(caller, handle, Using::Plays, |p| p.remote.clone())
                    .await?
                {
                    return self.relay(seat, handle, remote.as_ref(), command).await;
                }
                match command {
                    Control::Subtitle { subtitle, replan } => {
                        self.change_track(
                            caller,
                            seat,
                            handle,
                            TrackChange::Subtitle(subtitle),
                            replan,
                        )
                        .await
                    }
                    Control::Audio { audio, replan } => {
                        self.change_track(caller, seat, handle, TrackChange::Audio(audio), replan)
                            .await
                    }
                    Control::Quality { quality, replan } => {
                        self.change_quality(caller, seat, handle, quality, replan)
                            .await
                    }
                    Control::Seek { position_ms } => self.seek(caller, handle, position_ms).await,
                    Control::Progress { .. } | Control::Stop { .. } => {
                        unreachable!("served above")
                    }
                }
            }
        }
    }

    /// `command`, a change or a seek of `handle`, which plays from
    /// `remote`: passed on to it, its re-plan kept here as it made it,
    /// and the revision here moved as the device is told it moves.
    async fn relay(
        &self,
        seat: &Seat<'_>,
        handle: &PlaybackHandle,
        remote: &dyn crate::playback::RemoteOrigin,
        command: Control<'_>,
    ) -> Result<Controlled, VodError> {
        let playbacks = &self.services.playbacks;
        // SA plans within this server's share of its uplink as well as its
        // own, as it is now (PX-46).
        let replan = |replan: Replan| OriginReplan {
            bitmap: replan.bitmap,
            position_ms: replan.position_ms,
            display: replan.display,
            onward_share: self.services.uplink.share_of(handle.as_str()),
        };
        // What the playback here keeps of a re-plan SA made: the quality
        // or the track asked, and the screen if the change named one.
        let changed = |kept: Kept, r: Replan| {
            let display = r.display.clone();
            (kept.command(replan(r)), Some((kept, display)))
        };
        let (command, kept): (OriginCommand, Option<(Kept, Option<DisplayCapabilities>)>) =
            match command {
                Control::Subtitle { subtitle, replan } => changed(Kept::Subtitle(subtitle), replan),
                Control::Audio { audio, replan } => changed(Kept::Audio(audio), replan),
                Control::Quality { quality, replan } => changed(Kept::Quality(quality), replan),
                Control::Seek { position_ms } => (OriginCommand::Seek { position_ms }, None),
                Control::Progress { .. } | Control::Stop { .. } => {
                    unreachable!("not relayed")
                }
            };
        // Its revision here moves as the rpc layer tells the device: always
        // for a subtitle or a seek, for a quality as SA's did.
        let moves = matches!(
            command,
            OriginCommand::Subtitle { .. }
                | OriginCommand::Audio { .. }
                | OriginCommand::Seek { .. }
        );
        let before = remote.revision();
        let answered = self.remote_answered(handle, remote.control(command).await)?;
        let controlled = match answered {
            OriginChanged::Changed { plan, size, epoch } => {
                // A re-plan is kept here as SA made it: the Playback page
                // and the HTTP port read this server's playback.
                playbacks.relayed(handle, |p| {
                    p.planned = plan.clone();
                    p.size = size;
                    if let Some((kept, display)) = kept {
                        match kept {
                            Kept::Quality(quality) => p.quality = quality,
                            Kept::Subtitle(subtitle) => p.selection.subtitle = subtitle,
                            Kept::Audio(audio) => p.selection.audio = Some(audio),
                        }
                        if display.is_some() {
                            p.display = display;
                        }
                    }
                });
                // SA's is of this server's link to it, as at the start.
                let link = seat.link.reading();
                Controlled::Changed {
                    plan,
                    size,
                    epoch,
                    wan: link.wan(),
                    seen_path: link.seen,
                }
            }
            OriginChanged::Seeked { epoch } => Controlled::Seeked { epoch },
            OriginChanged::Done => Controlled::Done,
        };
        if moves || remote.revision() != before {
            playbacks.revised(handle);
        }
        Ok(controlled)
    }

    /// Where the viewer of `handle` is: told its observers, kept as its
    /// watch state, and as its last report.
    async fn progress(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        sequence: u64,
        position_ms: u64,
    ) -> Result<Controlled, VodError> {
        let playbacks = &self.services.playbacks;
        // Alive, not played: a paused client reports on (once a minute,
        // PROTOCOL.md) and must not hold its slot against its own device's
        // next start.
        let item = self
            .use_playback_with(caller, handle, Using::Reports, |p| p.item.clone())
            .await?;
        let _progress = playbacks.progress_control(&caller.session, &item).await;
        playbacks.check_progress(handle, sequence)?;
        let position = Duration::from_millis(position_ms);
        // Its observers first: they need no catalog, so a Plex that is down
        // does not stop them.
        playbacks.progressed(handle, position);
        // A track has no watch state, only its plays (PX-52). A paired
        // server's user keeps theirs at home (P8-03): the report only keeps
        // the playback alive here.
        if crate::watch::tracked(&item) && !matches!(caller.who, Who::Remote(_)) {
            self.services
                .watch
                .progress(caller.principal(), &item, position, Some(caller.origin))
                .await?;
        }
        playbacks.record_progress(handle, sequence, position_ms);
        Ok(Controlled::Done)
    }

    /// `handle` ended by its device: its last position kept.
    async fn stop(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        before_end: Box<dyn FnOnce() + Send + '_>,
    ) -> Result<Controlled, VodError> {
        // Its session and endpoint were checked above, with its revision.
        let item = self
            .use_playback_with(caller, handle, Using::Plays, |p| p.item.clone())
            .await?;
        // A report under way is saved before the stop's own: reports do
        // not take the control lock, so this is what keeps them in order.
        // One after it finds the playback ended.
        let _progress = self
            .services
            .playbacks
            .progress_control(&caller.session, &item)
            .await;
        before_end();
        self.services
            .playbacks
            .end(handle, crate::playback::EndReason::Finished);
        // A paired server's user keeps their state at home (P8-03). The
        // playback is over whatever the write does: a failed one is logged,
        // and the stop still answered.
        if !matches!(caller.who, Who::Remote(_))
            && let Err(error) = self
                .services
                .watch
                .stopped(caller.principal(), &item, Some(caller.origin))
                .await
        {
            tracing::warn!(%error, %item, "the stop's last position was not saved");
        }
        Ok(Controlled::Done)
    }

    /// Converted playback only; served from P2-04 and P2-05.
    async fn seek(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        position_ms: u64,
    ) -> Result<Controlled, VodError> {
        // Its breakdown is timed from here, as a start's is (GH #5).
        let requested = std::time::Instant::now();
        let playback = self.use_playback(caller, handle).await?;
        let Some(conversion) = playback.conversion else {
            // A direct-play client seeks by reading elsewhere.
            return Err(PlaybackError::NotFound("a conversion in this playback".into()).into());
        };
        let epoch = conversion
            .seek(Duration::from_millis(position_ms))
            .await
            .map_err(crate::reads::conversion_error)?;
        tracing::debug!(epoch, position_ms, "conversion restarted at a seek");
        crate::playback::time_restart(
            RestartTimes::new(Restart::Seek, position_ms, None, None),
            requested,
            Some(&conversion),
            playback.item.clone(),
        );
        self.services.playbacks.revised(handle);
        Ok(Controlled::Seeked { epoch })
    }

    /// `handle` planned again at `quality`, restarted where the viewer is.
    async fn change_quality(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        handle: &PlaybackHandle,
        quality: Quality,
        replan: Replan,
    ) -> Result<Controlled, VodError> {
        let Replan {
            bitmap,
            position_ms,
            display,
            onward_share,
        } = replan;
        // Its breakdown is timed from here, as a start's is (GH #5).
        let requested = std::time::Instant::now();
        let playback = self.use_playback(caller, handle).await?;
        let display = playback.display_for(display);
        // Its share now (PX-46): a re-plan after `PlaybackShare` takes the
        // one the event told. The path read once, for the plan and the
        // reply both.
        let link = seat.link.reading();
        let caps = PlayCaps::resolve(
            caller,
            &link,
            playback.capabilities.as_ref(),
            display.as_ref(),
            self.stream_cap(link.on_lan, &caller.who),
            self.services.uplink.share_of(handle.as_str()),
            onward_share,
        );
        let (path, descriptor) = self.describe(&playback.item).await?;
        let selection = playback.selection;
        let bitmap = self.bitmap(&caller.who, bitmap).await?;
        let planned = self
            .planned((&path, &descriptor), &caps, quality, selection, bitmap)
            .await;
        let plan = planned.plan.clone();
        let epoch_now = playback.conversion.as_ref().map_or(0, |c| c.job().epoch);
        // The same plan of the same file: a copy's plan may read as the
        // film's would (PX-37).
        let same_copy = planned.source.copy_id() == playback.source.copy_id();
        if plan == playback.planned && same_copy {
            // The same plan: nothing to restart. The quality and the screen
            // are kept for the next re-plan all the same.
            self.services
                .playbacks
                .set_quality(handle, quality, display);
            return Ok(Controlled::Changed {
                plan,
                size: playback.size,
                epoch: epoch_now,
                wan: link.wan(),
                seen_path: link.seen,
            });
        }
        let planned_in = requested.elapsed();
        // A plan nothing plays under is `CannotPlay` from here, and the
        // playback goes on as it was, as slow as the link is.
        let (subtitle, (size, file), conversion, keyframes) = self
            .prepare(
                handle,
                &playback.item,
                &planned,
                &plan,
                quality,
                Some(Duration::from_millis(position_ms)),
                Some(&playback),
                &playback.traced,
            )
            .await?;
        let epoch = conversion.as_ref().map_or(0, |c| c.job().epoch);
        crate::playback::time_restart(
            RestartTimes::new(Restart::Quality, position_ms, Some(planned_in), keyframes),
            requested,
            conversion.as_deref(),
            playback.item.clone(),
        );
        let replaced = self.services.playbacks.change(
            handle,
            Changed {
                planned: plan.clone(),
                selection,
                size,
                file,
                subtitle,
                conversion,
                source: planned.source,
                quality,
                display,
            },
        );
        drop(replaced);
        let decided = planner::summary(&plan);
        tracing::info!(
            id = %playback.item,
            epoch,
            ?quality,
            plan = %decided.kind,
            delivery = %decided.delivery,
            video = %decided.video,
            source_codec = plan.source_codec().unwrap_or("unknown"),
            "playback planned again for its quality"
        );
        Ok(Controlled::Changed {
            plan,
            size,
            epoch,
            wan: link.wan(),
            seen_path: link.seen,
        })
    }

    /// `ChangeSubtitle` and `ChangeAudio`: the playback planned again
    /// with the track asked for, restarted where the viewer is, and the
    /// pick kept for the series or movie.
    async fn change_track(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        handle: &PlaybackHandle,
        change: TrackChange,
        replan: Replan,
    ) -> Result<Controlled, VodError> {
        let Replan {
            bitmap,
            position_ms,
            display,
            onward_share,
        } = replan;
        let who = &caller.who;
        // Its breakdown is timed from here, as a start's is (GH #5).
        let requested = std::time::Instant::now();
        let playback = self.use_playback(caller, handle).await?;
        let display = playback.display_for(display);
        // Read once, for the plan and the reply both.
        let link = seat.link.reading();
        let caps = PlayCaps::resolve(
            caller,
            &link,
            playback.capabilities.as_ref(),
            display.as_ref(),
            self.stream_cap(link.on_lan, who),
            self.services.uplink.share_of(handle.as_str()),
            onward_share,
        );
        let quality = playback.quality;
        let (path, descriptor) = self.describe(&playback.item).await?;
        let (selection, restart) = change.applied(playback.selection, &descriptor)?;
        // The SDK asks again for the track already playing when its timing
        // changes; that re-plan is no pick of the viewer's.
        let picked = selection != playback.selection;
        let bitmap = self.bitmap(who, bitmap).await?;
        let planned = self
            .planned((&path, &descriptor), &caps, quality, selection, bitmap)
            .await;
        let plan = planned.plan.clone();
        let planned_in = requested.elapsed();
        let (subtitle, (size, file), conversion, keyframes) = self
            .prepare(
                handle,
                &playback.item,
                &planned,
                &plan,
                quality,
                Some(Duration::from_millis(position_ms)),
                Some(&playback),
                &playback.traced,
            )
            .await?;
        let epoch = conversion.as_ref().map_or(0, |c| c.job().epoch);
        crate::playback::time_restart(
            RestartTimes::new(restart, position_ms, Some(planned_in), keyframes),
            requested,
            conversion.as_deref(),
            playback.item.clone(),
        );
        let replaced = self.services.playbacks.change(
            handle,
            Changed {
                planned: plan.clone(),
                selection,
                size,
                file,
                subtitle,
                conversion,
                source: planned.source,
                quality: playback.quality,
                display,
            },
        );
        drop(replaced);
        tracing::info!(
            id = %playback.item,
            epoch,
            subtitle_track = %tracks::subtitle_logged(&descriptor.subtitles, selection.subtitle),
            audio_track = %tracks::audio_logged(&descriptor.audio, selection.audio),
            "playback's {} changed",
            restart.as_str()
        );
        // The next episode was looked at with the pick before: again, with
        // this one.
        if picked
            && self
                .remember_pick(who, &playback.item, &descriptor, change, selection)
                .await
            && playback.item.kind() == MediaKind::Episode
        {
            self.next_up(
                caller,
                NextUpOf::NextAfterPicked(playback.item.clone()),
                &caps,
                quality,
            );
        }
        Ok(Controlled::Changed {
            plan,
            size,
            epoch,
            wan: link.wan(),
            seen_path: link.seen,
        })
    }

    /// A track picked mid-play (`ChangeSubtitle`, `ChangeAudio`) is the
    /// person's pick for the item's series or movie, as
    /// `SetTrackOverride` saves it, so a resume or the next episode keeps
    /// it: a subtitle ("off" when turned off) or an audio track, the
    /// other part of their pick staying as it was. A paired server's
    /// user, who may not set a pick here, has none saved. Failing to save
    /// is logged: the change itself is done. Whether a new pick was saved.
    async fn remember_pick(
        &self,
        who: &Who,
        id: &spoolframe_types::MediaId,
        descriptor: &spoolframe_media::MediaDescriptor,
        change: TrackChange,
        selection: Selection,
    ) -> bool {
        if matches!(who, Who::Remote(_)) {
            return false;
        }
        let principal = who.principal();
        let remembered = async {
            let scope = self.override_scope(id).await?;
            let picked = TrackOverride::from_selection(&descriptor.tracks(), selection);
            // Read and written as one: a subtitle and an audio pick at once
            // each keep the other's.
            Ok::<_, VodError>(
                self.store()
                    .change_track_override(principal, &scope, |kept| match change {
                        TrackChange::Subtitle(_) => TrackOverride {
                            subtitle: picked.subtitle,
                            ..kept.clone()
                        },
                        TrackChange::Audio(_) => TrackOverride {
                            audio: picked.audio,
                            ..kept.clone()
                        },
                    })
                    .await?,
            )
        };
        remembered.await.unwrap_or_else(|e| {
            tracing::warn!(%id, error = %e, "cannot remember a track picked mid-play");
            false
        })
    }
}

/// What a playback played from a paired server keeps of a re-plan it
/// asked there.
#[derive(Debug, Clone, Copy)]
enum Kept {
    Quality(Quality),
    Subtitle(Option<u32>),
    Audio(u32),
}

impl Kept {
    /// The control that asks the origin for this change, planned again
    /// with `replan`.
    fn command(self, replan: OriginReplan) -> OriginCommand {
        match self {
            Self::Quality(quality) => OriginCommand::Quality { quality, replan },
            Self::Subtitle(subtitle) => OriginCommand::Subtitle { subtitle, replan },
            Self::Audio(audio) => OriginCommand::Audio { audio, replan },
        }
    }
}
