//! One metadata frame followed by exactly `length` raw bytes for every
//! binary resource. Playback revisions are independent of encoder epochs.
use crate::DownloadId;
use crate::{ArtworkFace, ArtworkRequest, Error, MediaRead, PlaybackHandle, PlaylistId, SessionId};
use serde::{Deserialize, Serialize};
use spoolframe_types::{ArtworkId, SubtitleFormat};

/// A request that opens a resource stream. `#[non_exhaustive]` (0.22): a
/// kind of request added later breaks no build, and `Media`'s fields
/// can grow too (built with [`ResourceRequest::media`] outside this
/// crate). The wire has no catch-all: a request this build does not know
/// fails to decode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResourceRequest {
    Artwork {
        request: ArtworkRequest,
        max_bytes: u64,
    },
    #[non_exhaustive]
    Media {
        request: MediaRead,
        revision: u64,
        /// The trace this read is part of, as a W3C `traceparent`, as
        /// [`crate::rpc::RpcRequest::trace`] is: the server's span of the
        /// read is a child of the app's. Telemetry only. Left out when
        /// absent, and ignored by a server that does not know it, so
        /// either side may be older. A server ignores one that is not a
        /// valid traceparent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<String>,
    },
    Subtitle {
        session: SessionId,
        handle: PlaybackHandle,
        revision: u64,
        offset: u64,
        version: Option<u64>,
    },
    SubtitleSegment {
        session: SessionId,
        handle: PlaybackHandle,
        revision: u64,
        segment: u32,
    },
    /// Upload a cover for playlist `id` (`spoolframe:playlist-art`):
    /// the only request whose stream goes on past it, with exactly
    /// `length` bytes of a JPEG, PNG, WebP or HEIC picture. Answered
    /// `ready { length: 0, playlist_art { artwork } }`, with no body.
    /// Refused before the picture is read when the user may not edit the
    /// playlist (`NotAllowed`) or `length` is past
    /// [`crate::playlists::MAX_ART_BYTES`] (`ImageTooLarge`).
    SetPlaylistArt {
        session: SessionId,
        id: PlaylistId,
        length: u64,
    },
    /// Read download `id`'s file (`spoolframe:downloads`): at most
    /// `length` bytes from `offset`, and no more than [`crate::MAX_READ`].
    /// Any offset may be asked, so a download broken off resumes where it
    /// stopped. Answered `ready { length, download { size } }` with the
    /// bytes; `length` is short only at the file's end. `NotFound` for an
    /// id that is not the session user's; `DownloadNotReady` until its
    /// state is `ready`. Not a playback: it takes no playback slot.
    Download {
        session: SessionId,
        id: DownloadId,
        offset: u64,
        length: u64,
    },
}

impl ResourceRequest {
    /// A read of a playback's media at its `revision`, as part of the
    /// app's `trace` (a W3C traceparent), if any.
    #[must_use]
    pub fn media(request: MediaRead, revision: u64, trace: Option<String>) -> Self {
        Self::Media {
            request,
            revision,
            trace,
        }
    }

    /// The request's kind as the wire names it (`type`): `"media"`,
    /// `"download"`. For logs and spans outside this crate, where a match
    /// on this `#[non_exhaustive]` enum needs a wildcard: here the match
    /// is exhaustive, so a new kind fails to build until it is named.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Artwork { .. } => "artwork",
            Self::Media { .. } => "media",
            Self::Subtitle { .. } => "subtitle",
            Self::SubtitleSegment { .. } => "subtitle_segment",
            Self::SetPlaylistArt { .. } => "set_playlist_art",
            Self::Download { .. } => "download",
        }
    }

    /// The session the request is made in. Every kind is made in one; a
    /// new kind fails to build here until it says which.
    #[must_use]
    pub fn session(&self) -> &SessionId {
        match self {
            Self::Artwork { request, .. } => &request.session,
            Self::Media { request, .. } => &request.session,
            Self::Subtitle { session, .. }
            | Self::SubtitleSegment { session, .. }
            | Self::SetPlaylistArt { session, .. }
            | Self::Download { session, .. } => session,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResourceMetadata {
    Artwork {
        content_type: String,
        etag: String,
        /// Experimental (`smart-crop`), for a connection that named it:
        /// the faces in this backdrop, empty if it has none. Left out for
        /// a backdrop not scanned yet, and for any other image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        faces: Option<Vec<ArtworkFace>>,
    },
    Media {
        size: u64,
        complete: bool,
        epoch: u32,
        revision: u64,
    },
    Subtitle {
        format: SubtitleFormat,
        total: u64,
        version: u64,
        revision: u64,
    },
    /// The cover `SetPlaylistArt` stored: the playlist's `artwork` now.
    PlaylistArt { artwork: ArtworkId },
    /// A download's file (`Download`): its whole length.
    Download { size: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResourceResponse {
    Ready {
        length: u64,
        metadata: ResourceMetadata,
    },
    Error {
        error: Error,
    },
}

#[cfg(test)]
mod tests {
    //! `Media.trace` is additive: either side may be older.
    use super::ResourceRequest;
    use crate::codec;
    use crate::{MediaRead, PlaybackHandle, SessionId};
    use serde::{Deserialize, Serialize};

    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn read() -> MediaRead {
        MediaRead {
            session: SessionId::from("session"),
            handle: PlaybackHandle::from("handle"),
            offset: 4096,
            length: 1024,
            epoch: 0,
            segment: None,
            variant: 0,
        }
    }

    fn media(trace: Option<&str>) -> ResourceRequest {
        ResourceRequest::Media {
            request: read(),
            revision: 3,
            trace: trace.map(str::to_owned),
        }
    }

    /// A media read as a peer before `trace` has it.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Before {
        Media { request: MediaRead, revision: u64 },
    }

    /// An app that sends its trace still reaches a server that does not
    /// know the field: it decodes the read as before.
    #[test]
    fn a_read_with_a_trace_decodes_where_trace_is_unknown() {
        let bytes = codec::encode(&media(Some(TRACE))).unwrap();
        assert_eq!(
            codec::decode::<Before>(&bytes).unwrap(),
            Before::Media {
                request: read(),
                revision: 3
            }
        );
    }

    /// A read from an app before the field decodes, with no trace.
    #[test]
    fn a_read_from_before_the_field_decodes_with_no_trace() {
        let old = codec::encode(&Before::Media {
            request: read(),
            revision: 3,
        })
        .unwrap();
        assert_eq!(codec::decode::<ResourceRequest>(&old).unwrap(), media(None));
    }

    /// A read with no trace writes no `trace` key: it is the bytes an
    /// app before the field sent.
    #[test]
    fn a_read_without_a_trace_has_no_key() {
        let bytes = codec::encode(&media(None)).unwrap();
        let old = codec::encode(&Before::Media {
            request: read(),
            revision: 3,
        })
        .unwrap();
        assert_eq!(bytes, old);
    }

    /// Every kind names itself as the wire does, and its session is the
    /// one it was made in.
    #[test]
    fn a_request_s_kind_is_its_wire_type_and_names_its_session() {
        use crate::{ArtworkRequest, ArtworkSize};
        use spoolframe_types::{ArtworkId, Namespace};

        let session = || SessionId::from("session");
        let handle = || PlaybackHandle::from("handle");
        let requests = [
            ResourceRequest::Artwork {
                request: ArtworkRequest {
                    session: session(),
                    id: ArtworkId::new(Namespace::Plex, "/library/metadata/1/thumb/9").unwrap(),
                    size: ArtworkSize::Thumb,
                },
                max_bytes: 1,
            },
            media(None),
            ResourceRequest::Subtitle {
                session: session(),
                handle: handle(),
                revision: 1,
                offset: 0,
                version: None,
            },
            ResourceRequest::SubtitleSegment {
                session: session(),
                handle: handle(),
                revision: 1,
                segment: 0,
            },
            ResourceRequest::SetPlaylistArt {
                session: session(),
                id: "playlist".into(),
                length: 1,
            },
            ResourceRequest::Download {
                session: session(),
                id: "download".into(),
                offset: 0,
                length: 1,
            },
        ];
        for request in requests {
            let json = serde_json::to_value(&request).unwrap();
            assert_eq!(json["type"], request.kind(), "{request:?}");
            assert_eq!(request.session(), &session(), "{request:?}");
        }
    }

    /// The trace round-trips; a value that is not a traceparent is still
    /// a read, never refused (the server ignores the value).
    #[test]
    fn a_read_s_trace_round_trips_and_a_bad_one_is_never_refused() {
        for trace in [TRACE, "not a traceparent"] {
            let bytes = codec::encode(&media(Some(trace))).unwrap();
            assert_eq!(
                codec::decode::<ResourceRequest>(&bytes).unwrap(),
                media(Some(trace))
            );
        }
    }
}
