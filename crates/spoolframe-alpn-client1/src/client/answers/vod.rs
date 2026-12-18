//! A playback's answers: its plan, its start, the controls, its manifest
//! and subtitles, and the progress it reports.

use super::*;

impl ClientProtocol {
    /// Answer `request`, a [`classify::Service::Vod`] one, in `cx`.
    pub(in crate::client) async fn answer_vod(
        &self,
        cx: Cx<'_>,
        request: Request,
    ) -> Result<Reply, Error> {
        let Cx {
            connection,
            state,
            hello,
            caller,
            expected_revision,
            ..
        } = cx;
        match request {
            Request::PlaybackProgressSequence { handle } => self
                .services
                .vod()
                .progress_sequence(&caller, &handle)
                .await
                .map(|sequence| Reply::PlaybackProgressSequence { sequence })
                .map_err(vod_error),
            Request::PlaybackRevision { handle } => self
                .services
                .vod()
                .revision(&caller, &handle)
                .await
                .map(|revision| Reply::PlaybackRevision { revision })
                .map_err(vod_error),
            Request::UpdatePlaybackProgress {
                handle,
                sequence,
                position_ms,
            } => {
                let control = Control::Progress {
                    sequence,
                    position_ms,
                };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            Request::PlaybackPlan {
                id,
                selection,
                bitmap,
                display,
            } => self
                .services
                .vod()
                .plan_only(&caller, &id, selection, bitmap, display.as_ref())
                .await
                .map(|(plan, chosen)| Reply::PlaybackPlan { plan, chosen })
                .map_err(vod_error),
            Request::StartPlayback {
                id,
                selection,
                start_ms,
                bitmap,
                quality,
                display,
                capabilities,
                onward_share,
                source,
            } => {
                let start = spoolframe_services::vod::Start {
                    id,
                    selection,
                    start_ms,
                    bitmap,
                    quality,
                    display,
                    capabilities,
                    onward_share,
                    source,
                };
                self.start(state, &caller, start).await
            }
            Request::ChangeSubtitle {
                handle,
                subtitle,
                bitmap,
                position_ms,
                display,
                onward_share,
            } => {
                let replan = Replan {
                    bitmap,
                    position_ms,
                    display,
                    onward_share,
                };
                let control = Control::Subtitle { subtitle, replan };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            Request::ChangeAudio {
                handle,
                audio,
                bitmap,
                position_ms,
                display,
                onward_share,
            } => {
                let replan = Replan {
                    bitmap,
                    position_ms,
                    display,
                    onward_share,
                };
                let control = Control::Audio { audio, replan };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            Request::ChangeQuality {
                handle,
                quality,
                bitmap,
                position_ms,
                display,
                onward_share,
            } => {
                let replan = Replan {
                    bitmap,
                    position_ms,
                    display,
                    onward_share,
                };
                let control = Control::Quality { quality, replan };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            Request::StopPlayback { handle } => {
                // Its own stop is not told back (P8-04): forgotten once the
                // stop is let through, before the playback ends.
                let remote_plays = &self.remote_plays;
                let stopped = handle.as_str();
                let control = Control::Stop {
                    before_end: Box::new(move || {
                        remote_plays.lock().remove(stopped);
                    }),
                };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            // Converted playback only; served from P2-04 and P2-05.
            Request::SeekPlayback {
                handle,
                position_ms,
            } => {
                let control = Control::Seek { position_ms };
                self.control(&caller, state, &handle, expected_revision, control)
                    .await
            }
            Request::GetManifest {
                handle,
                kind,
                variant,
            } => self
                .services
                .vod()
                .manifest(&caller, &handle, kind, variant)
                .await
                .map(|text| Reply::Manifest { text })
                .map_err(vod_error),
            Request::ReadSubtitle {
                handle,
                offset,
                version,
            } => self
                .services
                .vod()
                .subtitle(&caller, &handle, offset, version)
                .await
                .map(|chunk| Reply::SubtitleChunk {
                    format: chunk.format,
                    bytes: chunk.bytes,
                    total: chunk.total,
                    version: chunk.version,
                })
                .map_err(vod_error),
            Request::ReadSubtitleSegment { handle, n } => self
                .services
                .vod()
                .subtitle_segment(&caller, &handle, n)
                .await
                .map(|bytes| Reply::Subtitle {
                    format: SubtitleFormat::WebVtt,
                    bytes,
                })
                .map_err(vod_error),
            // Experimental (PX-49): only when this connection's Hello
            // named it and the port is on.
            Request::HttpPlaybackUrl { handle } => {
                use spoolframe_protocol::experimental::{HTTP_PLAYBACK, HttpPlaybackRefusal};
                let asked = hello.experimental.iter().any(|n| n == HTTP_PLAYBACK);
                let Some(http) = self.http_playback.as_ref().filter(|_| asked) else {
                    return Ok(Reply::HttpPlaybackRefused {
                        reason: HttpPlaybackRefusal::Off,
                    });
                };
                // Looked for only once the playback is found the caller's,
                // as before the service.
                let lan = lan_address(connection, state);
                match self
                    .services
                    .vod()
                    .http_url(&caller, &handle, http.as_ref(), lan)
                    .await
                    .map_err(vod_error)?
                {
                    Ok(url) => Ok(Reply::HttpPlaybackUrl { url }),
                    Err(reason) => Ok(Reply::HttpPlaybackRefused { reason }),
                }
            }
            _ => not_answered_after_sign_in(),
        }
    }

    /// `StartPlayback` on this connection (RFC-016 §3.5): the service's
    /// start, held by the connection; then whom its end is told to. The
    /// `playback` span's outcome is the error the device is told.
    pub(in crate::client) async fn start(
        &self,
        state: &ConnectionState,
        caller: &context::Caller,
        start: spoolframe_services::vod::Start,
    ) -> Result<Reply, Error> {
        let seat = state.seat();
        // A paired server's user's: its end but by its own stop told, so
        // kept as soon as it is open, before anything can end it.
        let remote = matches!(caller.who, Who::Remote(_));
        let device = state.id;
        let published = |handle: &PlaybackHandle| {
            if remote {
                self.remote_plays
                    .lock()
                    .insert(handle.as_str().to_owned(), device);
            }
        };
        let (started, span) = self
            .services
            .vod()
            .start(caller, &seat, start, published)
            .await;
        let started = started.map_err(vod_error);
        if let Some(span) = span {
            span.record("outcome", crate::telemetry::outcome(&started));
        }
        let started = started?;
        // Played from a paired server: its share and its end told.
        if let Some(origin) = &started.follow {
            tokio::spawn(follow_remote(
                origin.clone(),
                started.handle.clone(),
                self.services.playbacks.clone(),
                self.addresses.streams.clone(),
                device,
            ));
        }
        Ok(Reply::PlaybackStarted {
            handle: started.handle,
            plan: started.plan,
            size: started.size,
            chosen: started.chosen,
            epoch: started.epoch,
            markers: started.markers.into(),
            duration: started.duration,
            wan: started.wan,
            seen_path: Some(started.seen_path),
        })
    }

    /// `control` of `handle` on this connection, which the device expects
    /// at `expected_revision` (RFC-016 §3.5): the service's transaction,
    /// held by the connection.
    pub(in crate::client) async fn control(
        &self,
        caller: &context::Caller,
        state: &ConnectionState,
        handle: &PlaybackHandle,
        expected_revision: Option<u64>,
        control: Control<'_>,
    ) -> Result<Reply, Error> {
        let seat = state.seat();
        let controlled = self
            .services
            .vod()
            .control(caller, &seat, handle, expected_revision, control)
            .await
            .map_err(vod_error)?;
        Ok(match controlled {
            Controlled::Done => Reply::Done,
            Controlled::Changed {
                plan,
                size,
                epoch,
                wan,
                seen_path,
            } => Reply::PlaybackChanged {
                plan,
                size,
                epoch,
                wan,
                seen_path: Some(seen_path),
            },
            Controlled::Seeked { epoch } => Reply::PlaybackSeeked { epoch },
        })
    }
}
