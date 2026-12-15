//! Range reads of a playback (P2-04, P2-05, P2-07): a direct playback's
//! file, a conversion's progressive output or HLS segments, and the
//! WebVTT segments of its subtitle rendition. client/1's `MediaRead` and
//! the HTTP playback port (PX-49) both read through these.
//!
//! They still answer with the client protocol's `Error`; the reads take
//! the playback's own error once the playback service owns them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use spoolframe_catalog::Catalog;
use spoolframe_protocol::{Error, MAX_READ, MediaRead, MediaReadReply, PlaybackHandle, SessionId};
use tokio::io::AsyncSeekExt;
use tokio::sync::watch;

use crate::auth::Auth;
use crate::encode::job::{EncodeJob, JobError, Progress};
use crate::encode::{Conversion, Init, hls};
use crate::playback::{FileId, Playback, Playbacks, Refusal, Sidecar, Using};
use crate::sharing::Sharing;
use crate::subtitles::TextState;
use crate::wire_errors::internal;

/// The target of the lines `client` logged before RFC-016 moved
/// their code here, so a `SPOOLFRAME_LOG` filter or the admin Logs page
/// that names that module still matches them.
const CLIENT_TARGET: &str = "spoolframe_server::client";

/// What [`use_playback_checked`] reads of the server: the playbacks, and
/// the sessions, catalog and sharing that a playback is checked against
/// again.
#[derive(Clone, Copy)]
pub(crate) struct PlaybackChecks<'a> {
    pub(crate) playbacks: &'a Arc<Playbacks>,
    pub(crate) auth: &'a Auth,
    pub(crate) catalog: &'a Arc<dyn Catalog>,
    pub(crate) sharing: &'a Sharing,
}

/// `handle`'s playback, as `session` on `endpoint` uses it `how`, taking
/// only what `read` reads of it: what client/1's `use_playback_with`
/// does for a request, and the HTTP playback port (PX-49) for the
/// playback's own session and device. The session is checked again at
/// most every `playback::RECHECK`, and whether its item is still served
/// with it (B-10).
pub(crate) async fn use_playback_checked<T>(
    services: PlaybackChecks<'_>,
    handle: &PlaybackHandle,
    session: &SessionId,
    endpoint: &str,
    how: Using,
    read: impl FnOnce(&Playback) -> T,
) -> Result<T, Error> {
    let playbacks = services.playbacks;
    let using = playbacks
        .use_handle_with(handle, session, endpoint, how, read)
        .map_err(playback_refusal)?;
    if using.recheck {
        let live = services
            .auth
            .endpoint_who(&session.0, endpoint)
            .await
            .map_err(internal)?;
        let Some(live) = live else {
            playbacks.end_session(session);
            return Err(Error::Unauthenticated);
        };
        // Beside the read, not before it: a Plex that is slow or down
        // must not hold up a file this server reads on its own.
        let catalog = services.catalog.clone();
        let playbacks = playbacks.clone();
        let item = using.item;
        // Looked up as its viewer is served the catalog (P9-12), named
        // here: this read may come over the HTTP playback port, in no
        // request's scope, and the task below would carry none anyway. An
        // item hidden from them ends their playback alone; one nobody is
        // served any more ends everyone's (B-10).
        let hidden = services.sharing.hidden_from(&live.actor());
        let handle = handle.clone();
        tokio::spawn(async move {
            let narrowed = !hidden.is_empty();
            let looked_up = crate::catalog::scope::within(hidden, catalog.item(&item)).await;
            match looked_up {
                Err(e) if crate::catalog::unserved(&e) && narrowed => {
                    playbacks.end(&handle, crate::playback::EndReason::AccessRemoved);
                }
                Err(e) if crate::catalog::unserved(&e) => {
                    playbacks.end_item(&item, crate::playback::EndReason::AccessRemoved);
                }
                _ => {}
            }
        });
    }
    Ok(using.playback)
}

pub(crate) fn playback_refusal(refusal: Refusal) -> Error {
    match refusal {
        Refusal::Expired => Error::PlaybackExpired,
        Refusal::Stopped => Error::PlaybackStopped,
        Refusal::SignedOut | Refusal::NotYours => Error::Unauthenticated,
    }
}

/// How long a read past what an encode has written waits for more.
pub(crate) const READ_WAIT: Duration = spoolframe_protocol::policy::wait::READ;

/// A range of a converted playback's progressive output (P2-04): the bytes
/// written so far, waiting a while for more when the read is past them.
pub(crate) async fn converted_range(
    conversion: &Arc<Conversion>,
    read: &MediaRead,
    keep_alive: &(dyn Fn() + Sync),
) -> Result<(tokio::fs::File, MediaReadReply), Error> {
    if let Some(n) = read.segment {
        return segment_range(conversion, n, read, keep_alive).await;
    }
    let job = conversion.job();
    if read.epoch != job.epoch {
        return Err(Error::PlaybackRestarted { epoch: job.epoch });
    }
    // Asking for bytes ahead is reading: it may let a paused encode go on.
    job.read_to(read.offset);
    let offset = read.offset;
    // Still nothing after the wait: say so, and the client asks again.
    let now = wait_for(&job, keep_alive, |p| p.bytes > offset || p.done.is_some()).await;
    if let Some(Err(reason)) = &now.done {
        // The GPU decoder refused the stream mid-film (a change to 4:2:2
        // that VA-API does not take). A second run cannot go on in this
        // file: its Matroska header would land mid-stream. The client is
        // told the playback expired instead, and the caller ends it: every
        // SDK starts an expired playback again at its own position, and
        // that start decodes the film in software.
        if conversion.gpu_decode_failed_mid_film(&job) {
            return Err(Error::PlaybackExpired);
        }
        return Err(Error::PlaybackFailed {
            reason: reason.for_client().to_owned(),
        });
    }
    let size = now.bytes;
    let sent = read
        .length
        .min(MAX_READ)
        .min(size.saturating_sub(read.offset));
    job.read_to(read.offset + sent);
    let file = job.dir().join("out.mkv");
    let unreadable = |e: std::io::Error| {
        tracing::warn!(target: CLIENT_TARGET, path = %file.display(), error = %e, "cannot read an encode's output");
        Error::PlaybackFailed {
            reason: "the conversion's output could not be read".into(),
        }
    };
    let handle = open_at(&file, read.offset, sent)
        .await
        .map_err(unreadable)?;
    Ok((
        handle,
        MediaReadReply {
            sent,
            size,
            complete: matches!(now.done, Some(Ok(()))),
            epoch: job.epoch,
        },
    ))
}

/// End `handle`'s playback, whose read [`converted_range`] answered
/// `PlaybackExpired`: its GPU decode failed mid-film. Its client starts it
/// again where it is, as it does any playback the server ended, and finds
/// its slot free; the new start decodes in software.
pub(crate) fn end_for_software(playbacks: &crate::playback::Playbacks, handle: &PlaybackHandle) {
    // Reads in flight together are each answered so: the first ends it.
    let Some(item) = playbacks.item(handle) else {
        return;
    };
    // The handle is never logged; "a playback ended" names the playback.
    tracing::info!(
        target: CLIENT_TARGET,
        item = %item,
        "the GPU decoder refused the film mid-way; the playback ends for its client to \
         start it again, decoded in software"
    );
    // Logged as failed, with the run's reason: the conversion's failure
    // says more than this.
    playbacks.end(
        handle,
        crate::playback::EndReason::Failed("decoding on the GPU failed mid-film".into()),
    );
}

/// Wait up to [`READ_WAIT`] for `job` to get where `ready` says, keeping
/// the playback alive meanwhile; then how far it has got.
async fn wait_for(
    job: &EncodeJob,
    keep_alive: &(dyn Fn() + Sync),
    ready: impl Fn(&Progress) -> bool,
) -> Progress {
    let mut progress = job.progress();
    // Whether the read waited for the encode, and how long, on its
    // `segment read` span.
    let waited = !ready(&progress.borrow());
    let began = tokio::time::Instant::now();
    let deadline = began + READ_WAIT;
    let now = loop {
        keep_alive();
        let slice = tokio::time::timeout(Duration::from_secs(1), progress.wait_for(&ready)).await;
        match slice {
            Ok(Ok(p)) => break p.clone(),
            Ok(Err(_)) => break job.progress().borrow().clone(),
            Err(_) if tokio::time::Instant::now() >= deadline => {
                break job.progress().borrow().clone();
            }
            Err(_) => {}
        }
    };
    let took = began.elapsed();
    let span = tracing::Span::current();
    span.record("read.waited_for_encode", waited);
    span.record("read.wait_ms", took.as_millis() as i64);
    job.read_waited(waited.then_some(took));
    now
}

/// `file` at `offset`, to send `sent` bytes from. With nothing to send the
/// file may not exist yet; an empty stand-in does.
async fn open_at(file: &Path, offset: u64, sent: u64) -> std::io::Result<tokio::fs::File> {
    if sent == 0 {
        return tokio::fs::File::open("/dev/null").await;
    }
    let mut handle = tokio::fs::File::open(file).await?;
    handle.seek(std::io::SeekFrom::Start(offset)).await?;
    Ok(handle)
}

/// A range of a rung's kept init segment ([`Init::Kept`]): whole, so
/// read at once.
async fn kept_init(
    file: &Path,
    read: &MediaRead,
    epoch: u32,
) -> Result<(tokio::fs::File, MediaReadReply), Error> {
    let unreadable = |e: std::io::Error| {
        tracing::warn!(target: CLIENT_TARGET, path = %file.display(), error = %e, "cannot read a kept init segment");
        Error::PlaybackFailed {
            reason: "a segment of the conversion could not be read".into(),
        }
    };
    let mut handle = tokio::fs::File::open(file).await.map_err(unreadable)?;
    let size = handle.metadata().await.map_err(unreadable)?.len();
    let sent = read
        .length
        .min(MAX_READ)
        .min(size.saturating_sub(read.offset));
    handle
        .seek(std::io::SeekFrom::Start(read.offset.min(size)))
        .await
        .map_err(unreadable)?;
    Ok((
        handle,
        MediaReadReply {
            sent,
            size,
            complete: true,
            epoch,
        },
    ))
}

/// A range of HLS segment `n` (P2-05), 0 being the init segment. Segments
/// are addressed by number, not by epoch: a read far from what is written
/// restarts the encode there and waits for it.
async fn segment_range(
    conversion: &Arc<Conversion>,
    n: u32,
    read: &MediaRead,
    keep_alive: &(dyn Fn() + Sync),
) -> Result<(tokio::fs::File, MediaReadReply), Error> {
    let segments = conversion.segments().ok_or_else(|| Error::NotFound {
        what: "an HLS conversion in this playback".into(),
    })?;
    if n > segments.count() {
        return Err(Error::NotFound {
            what: format!("segment {n}"),
        });
    }
    // Not a failure of the conversion: a rung of a plan replaced since (a
    // ladder planned again as one encode, by `ChangeQuality` or Auto),
    // asked for by a player still on that plan's playlist; or no rung at
    // all. Its media playlist is not found either.
    if !conversion.has_rung(read.variant) {
        return Err(Error::NotFound {
            what: format!("rung {} of this playback's plan", read.variant),
        });
    }
    let job = if n == 0 {
        match conversion
            .init_for(read.variant)
            .await
            .map_err(conversion_error)?
        {
            Init::Job(job) => job,
            Init::Kept(file) => return kept_init(&file, read, conversion.job().epoch).await,
        }
    } else {
        conversion
            .job_for_segment(n, read.variant)
            .await
            .map_err(conversion_error)?
    };
    // A segment is final once ffmpeg has finished it or the encode has
    // ended; the init segment once the first media segment is finished.
    let wanted = if n == 0 { job.first_segment } else { n };
    // The reader is at the end of the segment it waits for, as far as the
    // throttle is concerned, or the encode pauses just short of finishing
    // it. A read of the init segment does not move a reader back.
    let end = segments.start(wanted + 1).unwrap_or(segments.total_ms);
    if n == 0 {
        job.reader_at_least(wanted, end);
    } else {
        job.reader_at(wanted, end);
    }
    let now = wait_for(&job, keep_alive, |p| {
        p.last_segment.is_some_and(|l| l >= wanted) || p.done.is_some()
    })
    .await;
    if let Some(Err(reason)) = &now.done {
        return Err(Error::PlaybackFailed {
            reason: reason.for_client().to_owned(),
        });
    }
    // Not a segment removed meanwhile to make room: asked for again, the
    // encode restarts there.
    let finished = (now.last_segment.is_some_and(|l| l >= wanted) || now.done.is_some())
        && (n == 0 || n >= job.first_kept());
    let name = if n == 0 {
        "init.mp4".to_owned()
    } else {
        format!("seg{n}.m4s")
    };
    let file = job.dir().join(name);
    let unreadable = |e: std::io::Error| {
        tracing::warn!(target: CLIENT_TARGET, path = %file.display(), error = %e, "cannot read a segment");
        Error::PlaybackFailed {
            reason: "a segment of the conversion could not be read".into(),
        }
    };
    // Opened first and measured through the handle: a segment can be
    // removed after the check above (for room, or with all the job's
    // files when the job fails), and an open file stays readable.
    let opened = if finished {
        match tokio::fs::File::open(&file).await {
            Ok(handle) => {
                let size = handle.metadata().await.map_err(unreadable)?.len();
                Some((handle, size))
            }
            // Gone since the check: not ready, as a removed segment is,
            // unless the job has failed by now.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(Err(reason)) = &job.progress().borrow().done {
                    return Err(Error::PlaybackFailed {
                        reason: reason.for_client().to_owned(),
                    });
                }
                None
            }
            Err(e) => return Err(unreadable(e)),
        }
    } else {
        None
    };
    if n == 0 && read.offset == 0 && opened.is_some() {
        conversion.init_written(read.variant, &file).await;
    }
    let complete = opened.is_some();
    let size = opened.as_ref().map_or(0, |(_, size)| *size);
    let sent = read
        .length
        .min(MAX_READ)
        .min(size.saturating_sub(read.offset));
    let handle = match opened {
        Some((mut handle, _)) if sent > 0 => {
            handle
                .seek(std::io::SeekFrom::Start(read.offset))
                .await
                .map_err(unreadable)?;
            handle
        }
        // Nothing to send: an empty stand-in.
        _ => open_at(&file, read.offset, 0).await.map_err(unreadable)?,
    };
    Ok((
        handle,
        MediaReadReply {
            sent,
            size,
            complete,
            epoch: job.epoch,
        },
    ))
}

/// WebVTT segment `n` of an HLS playback's subtitle rendition (P2-07),
/// made from `subtitle`, its text: the cues over that segment's time.
pub(crate) async fn subtitle_segment_of(
    conversion: Option<&Conversion>,
    subtitle: Option<Sidecar>,
    n: u32,
) -> Result<Vec<u8>, Error> {
    let span = conversion
        .filter(|c| c.subtitle_rendition().is_some())
        .and_then(|c| c.segment_span(n));
    let (Some((start_ms, end_ms)), Some(Sidecar::Made { state, .. })) = (span, subtitle) else {
        return Err(Error::NotFound {
            what: format!("subtitle segment {n} in this playback"),
        });
    };
    let path = read_text(state).await?;
    let vtt = tokio::fs::read_to_string(&path).await.map_err(|e| {
        tracing::warn!(target: CLIENT_TARGET, path = %path.display(), error = %e, "cannot read a subtitle");
        Error::Unavailable {
            message: "the subtitle file could not be read".into(),
        }
    })?;
    Ok(hls::subtitle_segment(&vtt, start_ms, end_ms).into_bytes())
}

/// A range of a direct playback's file: at most [`MAX_READ`] bytes from
/// `read.offset`, from the file the playback started with or not at all
/// (PX-09 B-1).
pub(crate) async fn direct_range(
    playback: &RangeOf,
    read: &MediaRead,
) -> Result<(tokio::fs::File, MediaReadReply), Error> {
    let size = playback.size;
    let sent = read
        .length
        .min(MAX_READ)
        .min(size.saturating_sub(read.offset));
    let unreadable = |e: std::io::Error| {
        tracing::warn!(target: CLIENT_TARGET, path = %playback.path.display(), error = %e, "cannot read a media file");
        Error::Unavailable {
            message: "the media file could not be read".into(),
        }
    };
    let mut file = crate::files::open_nonblocking(&playback.path)
        .await
        .map_err(unreadable)?;
    // The file the playback started with, or none (PX-09 B-1): the
    // path may name another by now.
    let now = FileId::of(&file.metadata().await.map_err(unreadable)?);
    if playback.file != Some(now) {
        tracing::warn!(target: CLIENT_TARGET, path = %playback.path.display(), "a media file was replaced during its playback");
        return Err(Error::Unavailable {
            message: "the media file changed during playback".into(),
        });
    }
    if sent > 0 {
        file.seek(std::io::SeekFrom::Start(read.offset))
            .await
            .map_err(unreadable)?;
    }
    Ok((
        file,
        MediaReadReply {
            sent,
            size,
            complete: true,
            epoch: 0,
        },
    ))
}

/// What a range read uses of its playback (review 2026-10-11 M10).
pub(crate) struct RangeOf {
    pub(crate) revision: u64,
    /// The paired server it plays from (P8-04): its reads are relayed.
    pub(crate) remote: Option<Arc<dyn crate::playback::RemoteOrigin>>,
    pub(crate) conversion: Option<Arc<Conversion>>,
    pub(crate) size: u64,
    pub(crate) path: PathBuf,
    pub(crate) file: Option<FileId>,
}

impl RangeOf {
    pub(crate) fn of(playback: &Playback) -> Self {
        Self {
            revision: playback.revision,
            remote: playback.remote.clone(),
            conversion: playback.conversion.clone(),
            size: playback.size,
            path: playback.read_path().to_path_buf(),
            file: playback.file,
        }
    }
}

/// A conversion that could not start or restart, as the client is told:
/// a failure to run ffmpeg names where it is, so only the log has it
/// (PX-09 finding 23).
pub(crate) fn conversion_error(e: JobError) -> Error {
    match e {
        JobError::Busy => Error::Busy,
        JobError::Prepare(reason) => Error::PlaybackFailed { reason },
        JobError::Spawn(reason) => {
            tracing::warn!(target: CLIENT_TARGET, reason, "cannot run ffmpeg");
            Error::PlaybackFailed {
                reason: crate::encode::job::SPAWN_FAILED.into(),
            }
        }
    }
}

pub(crate) async fn read_text(mut state: watch::Receiver<TextState>) -> Result<PathBuf, Error> {
    let _ = tokio::time::timeout(READ_WAIT, state.wait_for(TextState::finished)).await;
    let now = state.borrow().clone();
    match now {
        TextState::Ready(path) => Ok(path),
        // The reason is in the log.
        TextState::Failed(_) => Err(Error::Unavailable {
            message: "the subtitle could not be read as text".into(),
        }),
        TextState::Waiting => Err(Error::SubtitleNotReady { done_percent: 0 }),
        TextState::Reading { done_percent } => Err(Error::SubtitleNotReady { done_percent }),
    }
}
