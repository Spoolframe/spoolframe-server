//! client/1's resource streams: media, subtitle and download reads,
//! answered as bytes on a stream of their own.

use super::*;

impl ClientProtocol {
    pub(super) async fn resource(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        send: SendStream,
        recv: RecvStream,
        frame: Result<Vec<u8>, codec::CodecError>,
        (limits, streams): (&'static str, usize),
    ) {
        let request = frame
            .as_ref()
            .map_err(ToString::to_string)
            .and_then(|bytes| codec::decode::<ResourceRequest>(bytes).map_err(|e| e.to_string()));
        // A read of a playback's media is its `segment read` span, linked
        // to its playback, and a child of the app's span when the read
        // names one (`ResourceRequest::Media.trace`), as an RPC's is; else
        // a root of its own. Any other resource (an image, a subtitle, a
        // download) carries no trace context: a `resource` span, a root.
        let span = match &request {
            Ok(ResourceRequest::Media { request, trace, .. }) => {
                let span = self.segment_read_span(request);
                // Before the span is first entered.
                if let Some(parent) = trace.as_deref().and_then(TraceParent::parse) {
                    crate::telemetry::adopt(&span, parent);
                }
                span
            }
            _ => tracing::info_span!(
                target: crate::metrics::stage::PERF,
                "resource",
                kind = resource_kind(&request),
                limits,
                peer.streams = streams,
                outcome = tracing::field::Empty,
            ),
        };
        use tracing::Instrument as _;
        self.send_resource(connection, state, send, recv, frame, request)
            .instrument(span)
            .await;
    }

    /// The `segment read` span of `read`, which its answer runs in: an HLS
    /// segment, or a range of the file or the progressive output. About
    /// one per 6 s segment, per playback.
    pub(super) fn segment_read_span(&self, read: &MediaRead) -> tracing::Span {
        use tracing::field::Empty;
        let span = tracing::info_span!(
            "segment read",
            segment.index = read.segment.map(i64::from),
            segment.rung = read.segment.map(|_| i64::from(read.variant)),
            read.offset = read.offset as i64,
            read.length = read.length as i64,
            read.bytes = Empty,
            read.waited_for_encode = Empty,
            read.wait_ms = Empty,
            conversion.epoch = Empty,
            outcome = Empty,
        );
        if let Some(trace) = self.services.playbacks.traced(&read.handle) {
            trace.mark(&span);
        }
        span
    }

    /// The answer to a resource stream's `request`, in the span it runs in.
    pub(super) async fn send_resource(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        mut send: SendStream,
        recv: RecvStream,
        frame: Result<Vec<u8>, codec::CodecError>,
        request: Result<ResourceRequest, String>,
    ) {
        let result = match request {
            Ok(request) => self.open_resource(connection, state, request, recv).await,
            Err(message) => Err(Error::Malformed { message }),
        };
        if let (Err(error), Ok(bytes)) = (&result, &frame) {
            self.refused(connection, Frame::Resource(bytes), error)
                .await;
        }
        let span = tracing::Span::current();
        match &result {
            Ok((ResourceMetadata::Media { epoch, .. }, length, _)) => {
                span.record("read.bytes", *length as i64);
                span.record("conversion.epoch", i64::from(*epoch));
            }
            Ok(_) => {}
            Err(error) => {
                span.record("outcome", crate::telemetry::error_kind(error));
            }
        }
        let opened = result.is_ok();
        let stall = self.connections.admission().stalled_read;
        // The write: how long the reader took the bytes, and for bytes in
        // hand the longest one part waited, which says a slow reader
        // from a slow link.
        let write = tracing::info_span!(
            target: crate::metrics::stage::PERF,
            "resource.write",
            bytes = tracing::field::Empty,
            stalled_ms = tracing::field::Empty,
        );
        let sent = async {
            match result {
                Ok((metadata, length, body)) => {
                    let media = matches!(metadata, ResourceMetadata::Media { .. });
                    write_frame(&mut send, &ResourceResponse::Ready { length, metadata }).await?;
                    // How many bytes a streamed body sent; bytes in hand
                    // are whole, and not counted as media reads.
                    tracing::Span::current().record("bytes", length);
                    let copied: Option<u64> = match body {
                        Body::Bytes(bytes) => {
                            let longest = send_unless_stalled(&mut send, &bytes, stall).await?;
                            tracing::Span::current()
                                .record("stalled_ms", longest.as_millis() as u64);
                            None
                        }
                        Body::File { file, holds } => {
                            let copied =
                                copy_unless_stalled(file.take(length), &mut send, stall).await?;
                            drop(holds);
                            Some(copied)
                        }
                        Body::Relayed {
                            read: stream,
                            hold,
                            counted,
                        } => {
                            let relayed = relay_unless_stalled(
                                stream,
                                length,
                                &mut send,
                                stall,
                                counted.as_deref(),
                            )
                            .await?;
                            drop(hold);
                            Some(relayed)
                        }
                    };
                    if let Some(copied) = copied {
                        if media {
                            self.services.metrics.media_reads.inc();
                            self.services.metrics.media_read_bytes.add(copied);
                        }
                        if copied != length {
                            return Err(codec::CodecError::Io(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "resource ended before its advertised length",
                            )));
                        }
                    }
                }
                Err(error) => {
                    self.count_error(&error);
                    write_frame(&mut send, &ResourceResponse::Error { error }).await?
                }
            }
            Ok::<_, codec::CodecError>(())
        };
        let sent = tracing::Instrument::instrument(sent, write).await;
        match sent {
            Ok(()) => {
                let _ = send.finish();
                delivered(&send).await;
                if opened {
                    span.record("outcome", "ok");
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "resource read failed");
                let _ = send.reset(0u32.into());
                span.record("outcome", "send_failed");
            }
        }
    }

    pub(super) async fn open_resource(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        request: ResourceRequest,
        recv: RecvStream,
    ) -> Result<(ResourceMetadata, u64, Body), Error> {
        let Some(hello) = state.hello.get() else {
            return Err(Error::HandshakeRequired);
        };
        // The boundary requests have (L1), for a resource's too: an image
        // of a paired server's is not there for a client that did not
        // name the feature (F8-11). Who asks is checked where the session
        // is known: an image's in `find_artwork`, a download's in
        // `read_download`.
        if self.federation_named(hello).is_none()
            && spoolframe_protocol::federation::names_federated(&request)
        {
            return Err(Error::NotFound {
                what: "a paired server's item".into(),
            });
        }
        match request {
            ResourceRequest::Download {
                session,
                id,
                offset,
                length,
            } => {
                self.read_download(
                    connection,
                    state,
                    hello,
                    session,
                    id.as_str(),
                    offset,
                    length,
                )
                .await
            }
            ResourceRequest::SetPlaylistArt {
                session,
                id,
                length,
            } => {
                let artwork = self
                    .set_playlist_art(connection, state, hello, session, id.as_str(), length, recv)
                    .await?;
                Ok((
                    ResourceMetadata::PlaylistArt { artwork },
                    0,
                    Body::Bytes(Vec::new()),
                ))
            }
            ResourceRequest::Artwork { request, max_bytes } => {
                let id = request.id.clone();
                let image = self.find_artwork(connection, state, hello, request).await?;
                let length = image.bytes.len() as u64;
                if length > max_bytes {
                    return Err(Error::ReplyTooLarge { bytes: length });
                }
                Ok((
                    ResourceMetadata::Artwork {
                        content_type: image.content_type,
                        etag: image.etag,
                        faces: self.faces_for(hello, &id).await,
                    },
                    length,
                    Body::Bytes(image.bytes),
                ))
            }
            ResourceRequest::Media {
                request, revision, ..
            } => {
                let vod = self.services.vod();
                let device = connection.remote_id();
                // Its playback, then its session's lock; an HLS segment
                // refused at either is logged, as one the service fails to
                // read is.
                let checked = self
                    .checked_read(connection, state, &request, revision)
                    .await;
                if let (Some(n), Err(error)) = (request.segment, &checked) {
                    tracing::warn!(id = %vod.played(&request.handle), endpoint = %device.fmt_short(),
                        segment = n, %error, "an HLS segment read failed");
                }
                let checked = checked?;
                let revision = checked.revision();
                let read = vod.open_read(checked).await.map_err(vod_error)?;
                Ok((
                    ResourceMetadata::Media {
                        size: read.size,
                        complete: read.complete,
                        epoch: read.epoch,
                        revision,
                    },
                    read.length,
                    read.body,
                ))
            }
            request => {
                let (session, handle, revision, read) = match request {
                    ResourceRequest::Subtitle {
                        session,
                        handle,
                        revision,
                        offset,
                        version,
                    } => (
                        session,
                        handle.clone(),
                        revision,
                        Request::ReadSubtitle {
                            handle,
                            offset,
                            version,
                        },
                    ),
                    ResourceRequest::SubtitleSegment {
                        session,
                        handle,
                        revision,
                        segment,
                    } => (
                        session,
                        handle.clone(),
                        revision,
                        Request::ReadSubtitleSegment { handle, n: segment },
                    ),
                    // A kind added to the protocol with no handler here:
                    // refused, not a panic that ends the connection's task.
                    other => {
                        tracing::warn!(
                            kind = other.kind(),
                            "a resource request of a kind this server does not serve"
                        );
                        return Err(Error::Unsupported {
                            request: format!("resource request {}", other.kind()),
                        });
                    }
                };
                let (session, who) = self
                    .authenticate_unrestricted_or_remote(connection, state, Some(session))
                    .await?;
                state.locks.lock().use_session(&session)?;
                // A stale revision is refused before any work.
                let device = connection.remote_id();
                self.services
                    .vod()
                    .check_revision(&device, &handle, &session, revision)
                    .await
                    .map_err(vod_error)?;
                // The text is found, or waited for (up to READ_WAIT while
                // OCR runs), holding no lock: a seek, a subtitle change, a
                // stop or a progress report on this playback goes on
                // meanwhile (review 2026-10-11 M8). As for media, the
                // revision is checked again under the control lock after,
                // so a subtitle changed meanwhile is never labelled with
                // this revision.
                // Unlocked: the check above let it in.
                let reply = self
                    .serve(
                        connection,
                        state,
                        hello,
                        (session.clone(), who),
                        true,
                        read,
                        None,
                    )
                    .await?;
                let _control = self
                    .services
                    .vod()
                    .hold_revision(&device, &handle, &session, revision)
                    .await
                    .map_err(vod_error)?;
                let (format, bytes, total, version) = match reply {
                    Reply::SubtitleChunk {
                        format,
                        bytes,
                        total,
                        version,
                    } => (format, bytes, total, version),
                    Reply::Subtitle { format, bytes } => {
                        let total = bytes.len() as u64;
                        (format, bytes, total, 0)
                    }
                    _ => unreachable!(),
                };
                let length = bytes.len() as u64;
                if length > MAX_READ {
                    return Err(Error::ReplyTooLarge { bytes: length });
                }
                Ok((
                    ResourceMetadata::Subtitle {
                        format,
                        total,
                        version,
                        revision,
                    },
                    length,
                    Body::Bytes(bytes),
                ))
            }
        }
    }

    /// A read of download `id`'s file (PX-38): at most `length` bytes
    /// from `offset`, and at most [`MAX_READ`]. Not a playback: no
    /// admission, no play. The file is held for the read.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_download(
        &self,
        connection: &Connection,
        state: &ConnectionState,
        hello: &spoolframe_protocol::Hello,
        session: SessionId,
        id: &str,
        offset: u64,
        length: u64,
    ) -> Result<(ResourceMetadata, u64, Body), Error> {
        let (session, who) = self
            .authenticate_unrestricted_or_remote(connection, state, Some(session))
            .await?;
        state.locks.lock().use_session(&session)?;
        let slot = match &who {
            // A download token's session (P8-07) reads its own item's
            // download, and a device's its one download; a play token's
            // reads none. Off the LAN it takes a place among the download
            // reads, apart from the plays' WAN streams.
            Who::Remote(remote) => {
                if crate::remote_sessions::allows(remote, &RemoteAsk::ReadDownload).is_none() {
                    return Err(Error::Unauthenticated);
                }
                let status = self
                    .services
                    .downloads
                    .status(&who.principal(), &spoolframe_protocol::DownloadId::from(id))
                    .await
                    .map_err(downloads_error)?;
                if !status.is_some_and(|status| {
                    crate::remote_sessions::reaches_download(remote, id, &status.media_id)
                }) {
                    return Err(no_such_download());
                }
                // Each read begins only while the item is where its token
                // was for, as a start does (C8-03).
                self.still_placed(&session, remote).await?;
                match state.path().on_lan() {
                    true => None,
                    false => Some(self.services.uplink.reserve_download().map_err(|full| {
                        Error::WanStreamsFull {
                            max: u32::try_from(full.max).unwrap_or(u32::MAX),
                        }
                    })?),
                }
            }
            _ => {
                downloads_offered(hello)?;
                None
            }
        };
        let caller = self.caller(connection, state, hello, (&session, &who), true);
        // The source file found, opened, checked unchanged and placed at
        // the offset (or a paired server's read begun): how long a
        // download read waits on the server before its first byte goes.
        // The body's own reads are not in it: the file is read a piece at
        // a time as each piece is written to the stream, in one copy loop
        // (`copy_unless_stalled`), so they are in `resource.write`.
        let read_span = tracing::info_span!(
            target: crate::metrics::stage::PERF,
            "resource.read",
            bytes = tracing::field::Empty,
        );
        let read = tracing::Instrument::instrument(
            self.services
                .download()
                .open(&caller, id, offset, length, slot),
            read_span.clone(),
        )
        .await
        .map_err(download_service_error)?;
        read_span.record("bytes", read.length);
        Ok((
            ResourceMetadata::Download { size: read.size },
            read.length,
            read.body,
        ))
    }
}
