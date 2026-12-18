//! What the use cases share of an item's media (RFC-016 §3.9): its file
//! and description, a person's track preferences and what their override
//! applies to, a subtitle's text and its chunks. Downloads and playbacks
//! both ask them, so they live below either.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use spoolframe_catalog::CatalogError;
use spoolframe_media::{MediaDescriptor, SubtitleSource, SubtitleStream};
use spoolframe_protocol::SUBTITLE_CHUNK;
use spoolframe_types::{MediaId, SubtitleFormat};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;

use crate::principal::Who;
use crate::services::Services;
use crate::store::StoreError;
use crate::subtitles::{TextSource, TextState};

/// Why an item's media, or a subtitle's text, could not be had.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The media file could not be described; the cause is in the log.
    #[error("the media file could not be read")]
    Unreadable,
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A subtitle file could not be read; the cause is in the log.
    #[error("the subtitle file could not be read")]
    SubtitleUnreadable,
    /// The subtitle file is not the one an earlier chunk was of.
    #[error("the subtitle file changed")]
    SubtitleChanged,
}

/// An item's media, as the use cases ask for it.
pub struct Media<'a> {
    services: &'a Services,
}

impl Services {
    /// What the use cases share of an item's media.
    pub fn media(&self) -> Media<'_> {
        Media { services: self }
    }
}

impl Media<'_> {
    /// `id`'s media file and Spoolframe's description of it.
    pub async fn describe(
        &self,
        id: &MediaId,
    ) -> Result<(PathBuf, Arc<MediaDescriptor>), MediaError> {
        let path = self.services.catalog.media_path(id).await?;
        let descriptor = self.services.prober.describe(&path).await.map_err(|e| {
            tracing::warn!(%id, error = %e, "cannot describe a media file");
            MediaError::Unreadable
        })?;
        Ok((path, descriptor))
    }

    /// `who`'s track preferences: a paired server's user's as their own
    /// server gave them with the play token (P8-04), this server having
    /// none of theirs; anyone else's as kept here.
    pub async fn track_preferences(
        &self,
        who: &Who,
    ) -> Result<spoolframe_types::TrackPreferences, MediaError> {
        match who {
            Who::Remote(remote) => Ok(remote.preferences.clone().unwrap_or_default()),
            _ => Ok(self
                .services
                .auth
                .store()
                .track_preferences(who.principal())
                .await?),
        }
    }

    /// What a track override for `id` applies to: its show for an episode,
    /// so a pick carries to the rest of the series; else `id` itself.
    pub async fn override_scope(&self, id: &MediaId) -> Result<MediaId, MediaError> {
        Ok(crate::tracks::override_scope(self.services.catalog.as_ref(), id).await?)
    }

    /// Item `id`'s tracks, as `Tracks` answers: `descriptor`'s, each
    /// subtitle with its timing (PX-03) and, for `who`, where it was
    /// downloaded from (PX-02).
    pub async fn item_tracks(
        &self,
        id: &MediaId,
        descriptor: &MediaDescriptor,
        who: &Who,
    ) -> Result<spoolframe_types::MediaTracks, MediaError> {
        let mut tracks = descriptor.tracks();
        let timings = self.services.subtitle_timings.timings(descriptor).await;
        for (track, timing) in tracks.subtitles.iter_mut().zip(timings) {
            track.timing = timing;
        }
        let downloads = self
            .services
            .subtitle_downloads
            .downloads(id, descriptor, &who.actor())
            .await?;
        for (track, download) in tracks.subtitles.iter_mut().zip(downloads) {
            track.download = download;
        }
        Ok(tracks)
    }

    /// `stream` of the file at `path` as `to` text, being made or made:
    /// reading it starts now (or is joined, or is cached).
    pub async fn text_of(
        &self,
        path: &Path,
        stream: &SubtitleStream,
        to: SubtitleFormat,
    ) -> watch::Receiver<TextState> {
        // A synced or offset subtitle (PX-03) is made from what it is
        // served as.
        let served;
        let stream = match &stream.source {
            SubtitleSource::External { path } => {
                let resolved = self.services.subtitle_timings.resolve(path).await;
                served = SubtitleStream {
                    source: SubtitleSource::External { path: resolved },
                    ..stream.clone()
                };
                &served
            }
            SubtitleSource::Embedded { .. } => stream,
        };
        self.services
            .subtitles
            .text(TextSource { path, stream, to })
            .await
    }
}

/// One chunk of a subtitle file (P2-11): at most [`SUBTITLE_CHUNK`] bytes
/// from `offset`, the file's length and its version. At or past the end
/// that is no bytes, so a client's loop ends. Only the chunk is read,
/// however large the file.
///
/// With the `version` of an earlier chunk, a file that is not that one
/// any more is `SubtitleChanged`, and none of it is read.
pub async fn read_subtitle(
    path: &Path,
    offset: u64,
    version: Option<u64>,
) -> Result<(Vec<u8>, u64, u64), MediaError> {
    let (mut file, metadata, now) = open_versioned(path, version, None).await?;
    let unreadable = |e| subtitle_unreadable(path, e);
    let total = metadata.len();
    let mut bytes = Vec::new();
    if offset < total {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(unreadable)?;
        let mut chunk = file.take(SUBTITLE_CHUNK);
        chunk.read_to_end(&mut bytes).await.map_err(unreadable)?;
    }
    Ok((bytes, total, now))
}

/// Open subtitle file `path` and say its version: of the open file, not
/// of the path, so it is of the file the bytes come from, whatever the
/// path names by then. It is taken before the bytes, so a write during
/// the read gives the next chunk's request a version that no longer
/// holds. `moved_by` (ms) is a move of the cues, which is part of the
/// version. With the `version` of an earlier chunk, a file that is not
/// that one any more is `SubtitleChanged`, and none of it is read.
async fn open_versioned(
    path: &Path,
    version: Option<u64>,
    moved_by: Option<i64>,
) -> Result<(tokio::fs::File, std::fs::Metadata, u64), MediaError> {
    let unreadable = |e| subtitle_unreadable(path, e);
    let file = crate::files::open_regular(path).await.map_err(unreadable)?;
    let metadata = file.metadata().await.map_err(unreadable)?;
    let mut now = subtitle_version(&metadata);
    if let Some(by_ms) = moved_by {
        now = hash_u64(&[now, by_ms as u64]);
    }
    if version.is_some_and(|read| read != now) {
        return Err(MediaError::SubtitleChanged);
    }
    Ok((file, metadata, now))
}

/// One chunk of WebVTT file `path` as [`read_subtitle`] reads it, every
/// cue moved later by `by` (a film's start, for a download's MP4). The
/// file is read whole, as a subtitle is small, and moved; the version is
/// the file's and the move's, so a film whose start is read otherwise
/// later is another file to the client.
pub(crate) async fn read_moved_subtitle(
    path: &Path,
    offset: u64,
    version: Option<u64>,
    by: Duration,
) -> Result<(Vec<u8>, u64, u64), MediaError> {
    if by.is_zero() {
        return read_subtitle(path, offset, version).await;
    }
    let by_ms = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
    let (mut file, _, now) = open_versioned(path, version, Some(by_ms)).await?;
    let mut text = Vec::new();
    file.read_to_end(&mut text)
        .await
        .map_err(|e| subtitle_unreadable(path, e))?;
    let moved = spoolframe_media::subsync::shift(
        &text,
        spoolframe_media::subsync::TextFormat::WebVtt,
        by_ms,
    )
    .map_err(|e| subtitle_unreadable(path, e))?;
    let total = moved.len() as u64;
    let from = usize::try_from(offset.min(total)).unwrap_or(moved.len());
    let to = from
        .saturating_add(SUBTITLE_CHUNK as usize)
        .min(moved.len());
    Ok((moved[from..to].to_vec(), total, now))
}

/// `SubtitleUnreadable`, its cause `e` logged with `path`.
fn subtitle_unreadable(path: &Path, e: impl std::fmt::Display) -> MediaError {
    tracing::warn!(path = %path.display(), error = %e, "cannot read a subtitle");
    MediaError::SubtitleUnreadable
}

/// The first eight bytes of the hash of `parts`, each as its bytes.
fn hash_u64(parts: &[u64]) -> u64 {
    let mut hash = blake3::Hasher::new();
    for part in parts {
        hash.update(&part.to_le_bytes());
    }
    let mut first = [0; 8];
    first.copy_from_slice(&hash.finalize().as_bytes()[..8]);
    u64::from_le_bytes(first)
}

/// A value that names a subtitle file as it is now: another one once the
/// file is written again (its length or its modification time changes) or
/// replaced (another inode). A hash, so that a client learns nothing of
/// the server's disk from it.
fn subtitle_version(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    hash_u64(&[
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
    ])
}
