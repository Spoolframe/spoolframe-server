//! What is read of a playback (RFC-016 §3.8): its revision and progress
//! sequence, its manifests and subtitles, a URL for a player over HTTP,
//! and ranges of its media. Services open; the handler frames: part
//! sizes, stall rules and copy loops are the handler's.
//!
//! A media read is opened in two parts, as client/1 checks it: the
//! playback's session, endpoint and revision first ([`Vod::check_read`]),
//! then, once the handler has checked the session's profile lock, the
//! bytes ([`Vod::open_read`]). Neither is a span of its own: each read is
//! its `segment read` span already, about one per segment.

use std::net::IpAddr;
use std::sync::Arc;

use iroh::EndpointId;
use spoolframe_protocol::experimental::HttpPlaybackRefusal;
use spoolframe_protocol::{ManifestKind, MediaRead, MediaReadReply, PlaybackHandle, SessionId};

use super::{Vod, VodError, scoped};
use crate::body::{Body, Holds};
use crate::context::Caller;
use crate::encode::Conversion;
use crate::playback::{OriginSubtitle, PlaybackError, Sidecar, Using};
use crate::reads::RangeOf;
use crate::services::PlaybackUrls;

/// A media read's playback, checked: its session's and endpoint's, at the
/// revision the read names. It carries the read, the device and the
/// revision it was checked for, so [`Vod::open_read`] checks again for
/// the same ones and no others.
pub struct ReadCheck {
    range: RangeOf,
    read: MediaRead,
    device: EndpointId,
    revision: u64,
}

impl ReadCheck {
    /// The revision the read was checked at, which its answer names.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// A media read opened: what its answer says, and its bytes.
pub struct OpenedRead {
    pub size: u64,
    pub complete: bool,
    pub epoch: u32,
    /// The bytes to send.
    pub length: u64,
    pub body: Body,
}

impl Vod<'_> {
    /// `handle`'s progress sequence: the last report kept.
    pub async fn progress_sequence(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
    ) -> Result<u64, VodError> {
        scoped(caller, "progress_sequence", async move {
            self.use_playback_with(caller, handle, Using::Plays, |p| p.progress_sequence)
                .await
        })
        .await
    }

    /// `handle`'s revision now.
    pub async fn revision(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
    ) -> Result<u64, VodError> {
        scoped(caller, "revision", async move {
            self.use_playback_with(caller, handle, Using::Plays, |p| p.revision)
                .await
        })
        .await
    }

    /// `handle`'s HLS manifest of `kind` for `variant`: its conversion's,
    /// or, played from a paired server, that server's.
    pub async fn manifest(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        kind: ManifestKind,
        variant: u32,
    ) -> Result<String, VodError> {
        scoped(caller, "manifest", async move {
            if let Some(remote) = self.remote_of(caller, handle).await? {
                let before = remote.revision();
                let text = self.remote_answered(handle, remote.manifest(kind, variant).await)?;
                self.origin_moved(handle, remote.revision() != before);
                return Ok(text);
            }
            let playback = self.use_playback(caller, handle).await?;
            Ok(
                local_manifest(playback.conversion.as_deref(), kind, variant)
                    .await
                    .ok_or_else(|| {
                        PlaybackError::NotFound("an HLS conversion in this playback".into())
                    })?,
            )
        })
        .await
    }

    /// `handle`'s external subtitle from `offset`, of `version` if the
    /// reader has one: its text, its whole length and its version.
    pub async fn subtitle(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        offset: u64,
        version: Option<u64>,
    ) -> Result<OriginSubtitle, VodError> {
        scoped(caller, "subtitle", async move {
            if let Some(remote) = self.remote_of(caller, handle).await? {
                let before = remote.revision();
                let chunk = self.remote_answered(handle, remote.subtitle(offset, version).await)?;
                self.origin_moved(handle, remote.revision() != before);
                return Ok(chunk);
            }
            let playback = self.use_playback(caller, handle).await?;
            let (path, format) = match playback.subtitle {
                None => {
                    return Err(PlaybackError::NotFound(
                        "an external subtitle in this playback".into(),
                    )
                    .into());
                }
                // A playback that began before the track was synced or
                // offset (PX-03) reads what it is served as now.
                Some(Sidecar::File { path, format }) => {
                    (self.services.subtitle_timings.resolve(&path).await, format)
                }
                Some(Sidecar::Made { state, format }) => {
                    (crate::reads::read_text(state).await?, format)
                }
            };
            let (bytes, total, version) =
                crate::media::read_subtitle(&path, offset, version).await?;
            self.services.metrics.subtitle_reads.inc();
            Ok(OriginSubtitle {
                format,
                bytes,
                total,
                version,
            })
        })
        .await
    }

    /// WebVTT segment `n` of `handle`'s subtitle rendition (P2-07). A read
    /// of this server's own that failed, its playback refused or its
    /// segment unread, but for not being ready yet (the client asks
    /// again), is logged.
    pub async fn subtitle_segment(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        n: u32,
    ) -> Result<Vec<u8>, VodError> {
        scoped(caller, "subtitle_segment", async move {
            if let Some(remote) = self.remote_of(caller, handle).await? {
                let before = remote.revision();
                let bytes = self.remote_answered(handle, remote.subtitle_segment(n).await)?;
                self.origin_moved(handle, remote.revision() != before);
                return Ok(bytes);
            }
            // The lookup and the read are logged together, as before.
            let read = match self.use_playback(caller, handle).await {
                Ok(playback) => {
                    local_subtitle_segment(playback.conversion.as_deref(), playback.subtitle, n)
                        .await
                        .map_err(VodError::from)
                }
                Err(error) => Err(error),
            };
            // As for a segment read. Not ready yet is not a failure: the
            // client asks again.
            match &read {
                Err(VodError::Playback(PlaybackError::TextNotReady { .. })) => {}
                Err(error) => tracing::warn!(
                    id = %self.played(handle),
                    endpoint = %caller.device.fmt_short(),
                    subtitle_segment = n,
                    %error,
                    "an HLS subtitle segment read failed"
                ),
                Ok(_) => self.services.metrics.subtitle_reads.inc(),
            }
            read
        })
        .await
    }

    /// A URL `handle`'s playback is fetched at by a player over HTTP
    /// (PX-49), from `urls`, the port: one that names an address `lan`
    /// finds, the address the device reached this server at on the LAN,
    /// can reach; or why there is none. A playback gone or not the
    /// caller's is no such playback, refused before `lan` is looked for.
    pub async fn http_url(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        urls: &dyn PlaybackUrls,
        lan: impl Future<Output = Option<IpAddr>> + Send,
    ) -> Result<Result<String, HttpPlaybackRefusal>, VodError> {
        scoped(caller, "http_url", async move {
            let playback = match self.use_playback(caller, handle).await {
                Ok(playback) => playback,
                Err(VodError::Playback(PlaybackError::Refused(_))) => {
                    return Ok(Err(HttpPlaybackRefusal::NoSuchPlayback));
                }
                Err(e) => return Err(e),
            };
            let lan = lan.await;
            // Read on the blocking pool, and only for a LAN client, the
            // only one whose URL names an interface's address.
            let interfaces = match lan {
                Some(_) => tokio::task::spawn_blocking(crate::announce::interfaces)
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let url = urls.url(handle, &playback, lan, &interfaces);
            if url.is_ok() {
                tracing::info!(
                    id = %playback.item,
                    endpoint = %caller.device.fmt_short(),
                    lan = lan.is_some(),
                    "a playback is served over HTTP"
                );
            }
            Ok(url)
        })
        .await
    }

    /// `read`'s playback, checked as every read is: its session's and
    /// `device`'s, at `revision`. The session's lock is the handler's to
    /// check next.
    pub async fn check_read(
        &self,
        device: &EndpointId,
        read: &MediaRead,
        revision: u64,
    ) -> Result<ReadCheck, VodError> {
        let range = self
            .checked(
                &read.handle,
                &read.session,
                &spoolframe_protocol::EndpointKey::from_bytes(*device.as_bytes()),
                Using::Plays,
                RangeOf::of,
            )
            .await?;
        if range.revision != revision {
            return Err(VodError::RevisionConflict(range.revision));
        }
        Ok(ReadCheck {
            range,
            read: read.clone(),
            device: *device,
            revision,
        })
    }

    /// The read `checked` is of: its file open where the bytes start, or
    /// a paired server's answer as it arrives (P8-04). The revision it was
    /// checked at is checked again, for the same device, under the
    /// playback's control lock once the bytes are found, which may have
    /// waited for an encode: a seek meanwhile never has old bytes labelled
    /// with its new revision. An HLS segment of this server's own that
    /// failed is logged.
    pub async fn open_read(&self, checked: ReadCheck) -> Result<OpenedRead, VodError> {
        let ReadCheck {
            range,
            read,
            device,
            revision,
        } = checked;
        Box::pin(self.opened(&device, range, &read, revision)).await
    }

    async fn opened(
        &self,
        device: &EndpointId,
        range: RangeOf,
        read: &MediaRead,
        revision: u64,
    ) -> Result<OpenedRead, VodError> {
        let playbacks = &self.services.playbacks;
        if let Some(remote) = &range.remote {
            let relayed = self.remote_answered(&read.handle, remote.read(read).await)?;
            let _control = self
                .hold_revision(device, &read.handle, &read.session, revision)
                .await?;
            playbacks.read(&read.handle, read.offset, relayed.length, read.segment);
            return Ok(OpenedRead {
                size: relayed.size,
                complete: relayed.complete,
                epoch: relayed.epoch,
                length: relayed.length,
                body: Body::Relayed {
                    read: relayed.stream,
                    hold: None,
                    counted: Some(relayed.relayed),
                },
            });
        }
        let result = self.local_range(&range, read).await;
        if let (Some(n), Err(error)) = (read.segment, &result) {
            tracing::warn!(id = %self.played(&read.handle), endpoint = %device.fmt_short(),
                segment = n, %error, "an HLS segment read failed");
        }
        let (file, reply) = result?;
        // Seeking can replace the encode while a read waits. Check again
        // after preparation, outside that wait, before labelling the
        // pinned file with this revision.
        let _control = self
            .hold_revision(device, &read.handle, &read.session, revision)
            .await?;
        // On its chart in playback debug (P3-15).
        playbacks.read(&read.handle, read.offset, reply.sent, read.segment);
        Ok(OpenedRead {
            size: reply.size,
            complete: reply.complete,
            epoch: reply.epoch,
            length: reply.sent,
            body: Body::File {
                file,
                holds: Holds::default(),
            },
        })
    }

    /// `read` of `range`'s playback, played here: its conversion's output
    /// or segment, or its file, open where the bytes start. One whose GPU
    /// decode failed mid-film is ended, for its client to start it again
    /// in software ([`crate::reads::end_for_software`]).
    async fn local_range(
        &self,
        range: &RangeOf,
        read: &MediaRead,
    ) -> Result<(tokio::fs::File, MediaReadReply), PlaybackError> {
        if let Some(conversion) = &range.conversion {
            let answer = self.converted_range(conversion, read).await;
            if matches!(
                answer,
                Err(PlaybackError::Refused(crate::playback::Refusal::Expired))
            ) {
                crate::reads::end_for_software(&self.services.playbacks, &read.handle);
            }
            return answer;
        }
        crate::reads::direct_range(range, read).await
    }

    /// `read` of `conversion`, its playback kept alive while it waits for
    /// the encode ([`crate::reads::converted_range`]).
    pub async fn converted_range(
        &self,
        conversion: &Arc<Conversion>,
        read: &MediaRead,
    ) -> Result<(tokio::fs::File, MediaReadReply), PlaybackError> {
        let keep_alive = || self.services.playbacks.touch(&read.handle);
        crate::reads::converted_range(conversion, read, &keep_alive).await
    }

    /// Refuse with a revision conflict unless `handle`, as `session` on
    /// `device` uses it, is still at `revision`.
    pub async fn check_revision(
        &self,
        device: &EndpointId,
        handle: &PlaybackHandle,
        session: &SessionId,
        revision: u64,
    ) -> Result<(), VodError> {
        let now = self
            .checked(
                handle,
                session,
                &spoolframe_protocol::EndpointKey::from_bytes(*device.as_bytes()),
                Using::Plays,
                |p| p.revision,
            )
            .await?;
        if now != revision {
            return Err(VodError::RevisionConflict(now));
        }
        Ok(())
    }

    /// Take `handle`'s control lock, then check `revision` again under it:
    /// a result prepared without the lock is never labelled with a
    /// revision replaced meanwhile. The lock is held while the guard is.
    pub async fn hold_revision(
        &self,
        device: &EndpointId,
        handle: &PlaybackHandle,
        session: &SessionId,
        revision: u64,
    ) -> Result<crate::keyed_locks::Guard, VodError> {
        let control = self
            .services
            .playbacks
            .control(
                handle,
                session,
                &spoolframe_protocol::EndpointKey::from_bytes(*device.as_bytes()),
            )
            .await
            .map_err(PlaybackError::from)?;
        self.check_revision(device, handle, session, revision)
            .await?;
        Ok(control)
    }

    /// The paired server `handle` plays from, if any, and nothing else of
    /// it: a read of this server's own looks its playback up again after
    /// this, as one may have changed while this was checked.
    async fn remote_of(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
    ) -> Result<Option<Arc<dyn crate::playback::RemoteOrigin>>, VodError> {
        self.use_playback_with(caller, handle, Using::Plays, |p| p.remote.clone())
            .await
    }

    /// What `handle` plays, for the log; the handle itself is never logged.
    pub fn played(&self, handle: &PlaybackHandle) -> String {
        self.services
            .playbacks
            .item(handle)
            .map_or_else(|| "(no open playback)".to_owned(), |id| id.to_string())
    }

    /// A paired server answered a read of `handle`'s at another revision
    /// than before (`moved`): its playback there started again, and its
    /// revision here moves as the device is told it does.
    fn origin_moved(&self, handle: &PlaybackHandle, moved: bool) {
        if moved {
            self.services.playbacks.revised(handle);
        }
    }
}

/// `conversion`'s HLS manifest of `kind` for `variant`, its codecs read
/// first for the multivariant one; none for a playback with no HLS
/// conversion.
pub async fn local_manifest(
    conversion: Option<&Conversion>,
    kind: ManifestKind,
    variant: u32,
) -> Option<String> {
    let conversion = conversion?;
    if kind == ManifestKind::Multivariant {
        conversion.read_codec_strings().await;
    }
    conversion.manifest(kind, variant)
}

/// WebVTT segment `n` of a playback played here, made from `subtitle`
/// ([`crate::reads::subtitle_segment_of`]).
pub async fn local_subtitle_segment(
    conversion: Option<&Conversion>,
    subtitle: Option<Sidecar>,
    n: u32,
) -> Result<Vec<u8>, PlaybackError> {
    crate::reads::subtitle_segment_of(conversion, subtitle, n).await
}
