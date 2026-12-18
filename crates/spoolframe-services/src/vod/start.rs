//! What plays and how: a plan asked for, a playback started, and a
//! paired server's item started through this server (P8-04).

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use spoolframe_protocol::recently_played::PlaySource;
use spoolframe_protocol::{
    BitmapSubtitles, ChosenTracks, PlaybackHandle, PlaybackPlan, Quality, SeenPath, Selection,
};
use spoolframe_types::{ClientCapabilities, Delivery, DisplayCapabilities, Marker, MediaId};

use super::{PlayCaps, Vod, VodError, capabilities_over, scoped, viewer};
use crate::context::{Caller, Seat};
use crate::planner;
use crate::playback::{FirstSegment, Holder, Opened, Playbacks, RemoteOrigin, StartTimes};
use crate::principal::Who;
use crate::tracks;

/// A playback asked to start (client/1: `StartPlayback`).
#[derive(Debug, Clone)]
pub struct Start {
    pub id: MediaId,
    /// The tracks, if the device chose them.
    pub selection: Option<Selection>,
    pub start_ms: Option<u64>,
    pub bitmap: BitmapSubtitles,
    pub quality: Quality,
    /// What the screen shows (PGPU-06), if the device said.
    pub display: Option<DisplayCapabilities>,
    /// What the device plays, in place of its handshake's (P8-04), if it
    /// said: a paired server starting for its own device.
    pub capabilities: Option<ClientCapabilities>,
    /// The share a paired server plays it on to its own device over
    /// (P8-04, PX-46), if it said.
    pub onward_share: Option<u64>,
    /// Where its play was started, kept with it (PX-52).
    pub source: Option<PlaySource>,
}

/// A playback started.
#[derive(Debug)]
pub struct Started {
    pub handle: PlaybackHandle,
    pub plan: PlaybackPlan,
    pub size: u64,
    pub chosen: Option<ChosenTracks>,
    pub epoch: u32,
    /// The item's markers (P2-10), so a player needs no second request.
    pub markers: Vec<Marker>,
    pub duration: Option<Duration>,
    /// Of the device's link to this server, as the start read it once.
    pub wan: Option<bool>,
    pub seen_path: SeenPath,
    /// A paired server's item played through this server (P8-04): its
    /// origin, which the handler follows to tell the device of its share
    /// and its end. Held weakly: the playback holds it.
    pub follow: Option<Weak<dyn RemoteOrigin>>,
}

impl Vod<'_> {
    /// The plan `id` would play with on `caller`'s device (client/1:
    /// `PlaybackPlan`): its tracks as `selection` says or as the caller's
    /// preferences choose, the screen's `display` over the device's
    /// capabilities. With no capabilities, no file is read to say so.
    pub async fn plan_only(
        &self,
        caller: &Caller,
        id: &MediaId,
        selection: Option<Selection>,
        bitmap: BitmapSubtitles,
        display: Option<&DisplayCapabilities>,
    ) -> Result<(PlaybackPlan, Option<ChosenTracks>), VodError> {
        scoped(caller, "plan", async move {
            // Capabilities belong to the connection: they came with its
            // handshake, the screen's over them when the request says
            // (PGPU-06).
            let caps = capabilities_over(caller, None, display);
            if caps.is_none() {
                // No file needs reading to know the answer.
                return Ok((planner::plan_without_capabilities(), None));
            }
            let (_, descriptor) = self.describe(id).await?;
            let (selection, chosen) = self.selection(caller, id, &descriptor, selection).await?;
            let bitmap = self.bitmap(&caller.who, bitmap).await?;
            Ok((
                planner::plan(
                    &descriptor,
                    caps.as_ref(),
                    selection,
                    bitmap,
                    &crate::encode::planning_encoders(
                        &self.services.jobs,
                        &self.services.transcoding.detected(),
                    ),
                    self.services.subtitles.ocr(),
                ),
                chosen,
            ))
        })
        .await
    }

    /// Start `start` for `caller`, held by `seat` (client/1:
    /// `StartPlayback`). Its `playback` span, a root that ends as the start
    /// does, comes back with it for the handler to record the outcome on
    /// in its own words; a paired server's item has none.
    ///
    /// `published` runs as soon as a playback of this server's own item
    /// is open, before the rest of the start: whatever the handler keeps
    /// of it then exists before anything can end it. A paired server's
    /// item never runs it.
    pub async fn start(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        start: Start,
        published: impl FnOnce(&PlaybackHandle) + Send,
    ) -> (Result<Started, VodError>, Option<tracing::Span>) {
        // A paired server's item the device could not reach it for:
        // played from there through this server (P8-04).
        if start.id.remote().is_some() {
            let started = scoped(
                caller,
                "start_proxied",
                self.start_proxied(caller, seat, start),
            );
            return (started.await, None);
        }
        // Its spans link to its `playback` span, a root that ends as this
        // start does, and this request's does too.
        let (trace, span) = crate::playback::PlaybackTrace::begin();
        trace.mark(&tracing::Span::current());
        let started = scoped(
            caller,
            "start",
            self.start_here(caller, seat, start, trace, &span, published),
        )
        .await;
        (started, Some(span))
    }

    /// [`Self::start`] of this server's own item.
    async fn start_here(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        start: Start,
        trace: crate::playback::PlaybackTrace,
        span: &tracing::Span,
        published: impl FnOnce(&PlaybackHandle) + Send,
    ) -> Result<Started, VodError> {
        let Start {
            id,
            selection,
            start_ms,
            bitmap,
            quality,
            display,
            capabilities: device,
            onward_share,
            source,
        } = start;
        let who = &caller.who;
        let principal = who.principal();
        let catalog = &self.services.catalog;
        // The start's breakdown is timed from here (PX-24).
        let requested = std::time::Instant::now();
        // Read once: its admission, its cap, its plan and its reply's
        // `wan` and `seen_path` are all of it.
        let link = seat.link.reading();
        let admission = self.reserve_uplink(link.on_lan, who)?;
        let caps = PlayCaps::resolve(
            caller,
            &link,
            device.as_ref(),
            display.as_ref(),
            self.stream_cap(link.on_lan, who),
            admission.as_ref().and_then(|a| a.share()),
            onward_share,
        );
        let (path, descriptor) = self.describe(&id).await?;
        let (selection, chosen) = self.selection(caller, &id, &descriptor, selection).await?;
        let bitmap = self.bitmap(who, bitmap).await?;
        let planned = self
            .planned((&path, &descriptor), &caps, quality, selection, bitmap)
            .await;
        let plan = planned.plan.clone();
        let planned_in = requested.elapsed();
        // The item's markers go with the playback (P2-10), so a player
        // needs no second request for them.
        let found = catalog.item(&id).await?;
        let credits = spoolframe_policy::watch::credits_to_end(&found.markers);
        let title_key = self.services.watch.title_key(&found).await;
        let markers = found.markers;
        // One length for the Playback page, the play and its watch state.
        let duration = crate::watch::length(descriptor.duration, &found.item);
        let shown = crate::playback::Shown::of(&found.item, descriptor.duration);
        let viewer = viewer(who, &caller.client);
        let handle = Playbacks::new_handle().map_err(crate::store::StoreError::from)?;
        // A device keeps "now + next": the one playing and this one, which
        // may be the next track it prepares while that plays (iOS gapless
        // audio). Its other encodes, not read lately, are abandoned: free
        // their slots before this one takes one. One still read is never
        // ended for it.
        let endpoint = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
        // A paired server's proxied plays share its one endpoint: each of
        // its users' sessions counts as a device of its own (P8-04).
        let holder = match who {
            Who::Remote(remote) if remote.proxied => Holder::session_holder(&caller.session),
            _ => Holder::Endpoint(endpoint.clone().to_string()),
        };
        match self
            .services
            .playbacks
            .make_room_for_next(&holder, seat.connection)
        {
            Ok(_) => {}
            Err(crate::playback::DeviceFull) => {
                tracing::info!(
                    %endpoint,
                    "a device reading all its conversions is refused another"
                );
                return Err(VodError::DeviceFull);
            }
        }
        let start = start_ms.map(Duration::from_millis);
        let prepared = match self
            .prepare(&handle, &id, &planned, &plan, quality, start, None, &trace)
            .await
        {
            // No slot free, and the device holds one it does not read:
            // what it starts now comes before that, as it did before "now +
            // next" (one slot, a film started again). One it reads plays
            // on, and this start is busy. Another device's slot is never
            // taken.
            Err(VodError::Playback(crate::playback::PlaybackError::Busy))
                if self
                    .services
                    .playbacks
                    .end_conversions_on(&holder, seat.connection)
                    > 0 =>
            {
                self.prepare(&handle, &id, &planned, &plan, quality, start, None, &trace)
                    .await
            }
            prepared => prepared,
        };
        let (subtitle, (size, file), conversion, keyframes) = prepared?;
        let start_times = Arc::new(parking_lot::Mutex::new(StartTimes {
            plan: planned_in,
            keyframes,
            first_segment: if conversion.is_some() {
                FirstSegment::Waiting
            } else {
                FirstSegment::Direct
            },
        }));
        // The first encode's progress, to time its first segment.
        let first_run = conversion
            .as_ref()
            .map(|c| (c.job().progress(), c.delivery == Delivery::Hls));
        // Its previews next, if it has none yet: the player asks for them
        // as soon as it shows a seek bar.
        self.services.previews.played(&id);
        let _progress = self
            .services
            .playbacks
            .progress_control(&caller.session, &id)
            .await;
        // An episode's next one may be made ahead (PX-37).
        let binge = match &found.item {
            spoolframe_types::Item::Episode(episode) => {
                Some(crate::optimized::ahead::Played::from(episode))
            }
            _ => None,
        };
        // The next episode's subtitles, read ahead on this device's plan
        // while this one plays.
        if let Some(episode) = &binge {
            self.next_up(
                caller,
                super::NextUpOf::NextAfter(episode.clone()),
                &caps,
                quality,
            );
        }
        let handle = self.services.playbacks.start(
            handle,
            Opened {
                trace: trace.clone(),
                viewer,
                shown,
                planned: plan.clone(),
                session: caller.session.clone(),
                endpoint,
                item: id.clone(),
                selection,
                path,
                size,
                file,
                subtitle,
                conversion,
                quality,
                display,
                capabilities: device,
                holder,
                remote: None,
                video_size: planned
                    .descriptor
                    .video
                    .as_ref()
                    .map(|v| (v.width, v.height)),
                source: planned.source,
                start: start_times.clone(),
                requested,
                connection: seat.connection,
                played: crate::playback::Played {
                    principal,
                    item: found.item,
                    title_key,
                    duration,
                    credits,
                    from: start.unwrap_or_default(),
                    source,
                },
            },
        );
        // Counted off the LAN from now (PX-46): the others' shares follow
        // once starts settle.
        if let Some(admission) = admission {
            admission.started(handle.as_str(), caller.origin, seat.link.lan_held());
        }
        published(&handle);
        if let (Some(pool), Some(episode), true) =
            (&self.services.optimized, binge, self.services.binge_ahead)
        {
            crate::optimized::ahead::spawn(
                pool,
                &self.services.playbacks,
                self.services.catalog.clone(),
                handle.clone(),
                principal.to_string(),
                episode,
            );
        }
        // What was decided, so a playback that then goes quiet can be read
        // from the log; the endpoint as the connection lines print it.
        let decided = planner::summary(&plan);
        span.record("playback.plan", decided.kind);
        span.record(
            "playback.delivery",
            tracing::field::display(decided.delivery),
        );
        span.record("playback.start_ms", start_ms.unwrap_or(0) as i64);
        tracing::info!(
            %id,
            user = %who.log_name(),
            endpoint = %caller.device.fmt_short(),
            plan = %decided.kind,
            delivery = %decided.delivery,
            video = %decided.video,
            source_codec = plan.source_codec().unwrap_or("unknown"),
            audio = %decided.audio,
            subtitle = %decided.subtitle,
            subtitle_track = %tracks::subtitle_logged(&planned.descriptor.subtitles, selection.subtitle),
            audio_track = %tracks::audio_logged(&planned.descriptor.audio, selection.audio),
            start_ms = start_ms.unwrap_or(0),
            ?quality,
            path = %link.shown,
            wan = !link.on_lan,
            share = caps.share,
            "playback started"
        );
        // Then how long it took: for direct play now, for a conversion once
        // its first segment is ready.
        match first_run {
            Some((progress, hls)) => {
                tokio::spawn(crate::playback::time_first_segment(
                    start_times,
                    requested,
                    progress,
                    hls,
                    id.clone(),
                ));
            }
            None => start_times.lock().log(&id),
        }
        Ok(Started {
            handle,
            plan,
            size,
            chosen,
            epoch: 0,
            markers,
            duration,
            wan: link.wan(),
            seen_path: link.seen,
            follow: None,
        })
    }

    /// [`Self::start`] of a paired server's item, played from there
    /// through this server (proxy mode, P8-04): SA plans and serves it for
    /// the device, and this server keeps a playback of its own for the
    /// device with no file and no conversion, whose controls and reads
    /// pass through. Nothing of it is written here.
    async fn start_proxied(
        &self,
        caller: &Caller,
        seat: &Seat<'_>,
        start: Start,
    ) -> Result<Started, VodError> {
        let federation = self
            .services
            .federation
            .as_ref()
            .filter(|_| caller.negotiated.federated)
            .ok_or_else(|| VodError::NotFound(start.id.to_string()))?;
        let who = &caller.who;
        // Where its play was started, kept here with it: the paired server
        // knows nothing of this server's playlists.
        let source = start.source;
        let mut start = crate::federation::ProxyStart {
            item: start.id,
            selection: start.selection,
            start_ms: start.start_ms,
            bitmap: start.bitmap,
            quality: start.quality,
            display: start.display,
            capabilities: capabilities_over(caller, start.capabilities.as_ref(), None),
            onward_share: None,
            device: caller.device,
        };
        let requested = std::time::Instant::now();
        let id = start.item.clone();
        // Only an item this server serves the user now.
        let found = self.services.catalog.item(&id).await?;
        // The leg to the device is this server's uplink, as any play's
        // (PX-46); SA plans within this server's share as well as its own.
        // Read once, as a local start's is.
        let link = seat.link.reading();
        let admission = self.reserve_uplink(link.on_lan, who)?;
        // The per-stream cap goes to SA as part of the share: SA holds Auto
        // to it, and a quality the viewer chose there is SA's to cap.
        let share = admission.as_ref().and_then(|a| a.share());
        start.onward_share = share
            .into_iter()
            .chain(self.stream_cap(link.on_lan, who))
            .min();
        let from = Duration::from_millis(start.start_ms.unwrap_or(0));
        let (quality, display, capabilities) = (
            start.quality,
            start.display.clone(),
            start.capabilities.clone(),
        );
        let crate::federation::ProxyStarted {
            remote,
            plan,
            size,
            chosen,
            epoch,
            markers,
            duration,
        } = federation.start_proxy(who, start).await?;
        // Held as the playbacks hold it: what follows it holds a `Weak`.
        let remote: Arc<dyn RemoteOrigin> = remote;
        let (trace, _span) = crate::playback::PlaybackTrace::begin();
        let principal = who.principal();
        let title_key = self.services.watch.title_key(&found).await;
        // SA probed the file; this server's catalog has only its listing.
        let duration = duration.or_else(|| crate::watch::length(None, &found.item));
        let endpoint = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
        let new_handle = Playbacks::new_handle().map_err(crate::store::StoreError::from)?;
        let handle = self.services.playbacks.start(
            new_handle,
            Opened {
                trace,
                viewer: viewer(who, &caller.client),
                shown: crate::playback::Shown::of(&found.item, None),
                planned: plan.clone(),
                session: caller.session.clone(),
                endpoint,
                item: id.clone(),
                selection: chosen.as_ref().map(|c| c.selection).unwrap_or_default(),
                path: PathBuf::new(),
                size,
                file: None,
                subtitle: None,
                conversion: None,
                source: crate::playback::Source::Film,
                quality,
                display,
                capabilities,
                holder: Holder::Endpoint(endpoint.to_string()),
                remote: Some(remote.clone()),
                video_size: None,
                start: Arc::new(parking_lot::Mutex::new(StartTimes {
                    plan: requested.elapsed(),
                    keyframes: None,
                    first_segment: FirstSegment::Direct,
                })),
                requested,
                connection: seat.connection,
                played: crate::playback::Played {
                    principal,
                    item: found.item,
                    title_key,
                    duration,
                    credits: spoolframe_policy::watch::credits_to_end(&found.markers),
                    from,
                    source,
                },
            },
        );
        if let Some(admission) = admission {
            admission.started(handle.as_str(), caller.origin, seat.link.lan_held());
        }
        tracing::info!(
            %id,
            user = %who.log_name(),
            endpoint = %caller.device.fmt_short(),
            plan = %planner::summary(&plan).kind,
            "playback started through this server"
        );
        Ok(Started {
            handle,
            plan,
            size,
            chosen,
            epoch,
            markers,
            duration,
            // Of the device's link to this server, the one it can see. SA's
            // answer is of this server's link to SA.
            wan: link.wan(),
            seen_path: link.seen,
            follow: Some(Arc::downgrade(&remote)),
        })
    }
}
