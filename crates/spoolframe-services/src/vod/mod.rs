//! A playback's requests (RFC-016 §3.5, §3.9): what plays and how
//! (a plan, a start, a paired server's item played through this server),
//! the control transaction (progress, a track or quality changed, a seek,
//! a stop), and what is read of a playback (its revision and progress
//! sequence, manifests, subtitles, media ranges, an HTTP URL).
//!
//! A start and a control take a [`Seat`](crate::context::Seat): the
//! connection a playback is held by, and its link, asked when needed.
//! What stays the handler's: decoding and encoding, the gates, the
//! profile locks a read is checked against, the events pushed to the
//! device, and who is told when a paired server's user's playback ends
//! ([`Started::follow`], [`Control::Stop`]).
//!
//! Every call is served the catalog without the libraries hidden from
//! who asks ([`Caller::hidden`]): it enters that scope itself.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use spoolframe_catalog::CatalogError;
use spoolframe_media::{MediaDescriptor, SubtitleSource, SubtitleStream};
use spoolframe_protocol::{
    BitmapSubtitles, ChosenTracks, ConvertedSubtitle, ConvertedVideo, PlaybackHandle, PlaybackPlan,
    Selection,
};
use spoolframe_types::{Delivery, MediaId, SubtitleFormat};

use crate::context::{Caller, ClientInfo, LinkReading};
use crate::encode::job::JobError;
use crate::encode::{Conversion, ConversionSource};
use crate::federation::ProxyError;
use crate::media::MediaError;
use crate::planner;
use crate::playback::{
    CopyUse, FileId, KeyframesFrom, OriginError, Playback, PlaybackError, Sidecar, Source, Using,
};
use crate::principal::Who;
use crate::services::Services;
use crate::store::StoreError;
use crate::tracks;
use crate::watch::WatchError;

mod control;
mod reads;
mod start;

pub use control::{Control, Controlled, Replan};
pub use reads::{OpenedRead, ReadCheck, local_manifest, local_subtitle_segment};
pub use start::{Start, Started};

/// Why a playback played from a paired server ended when that server's
/// connection closed, or its answer said it was gone there (P8-04).
pub const ORIGIN_GONE: &str = "the paired server it plays from is gone";

/// Why a playback's request was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum VodError {
    /// The playback, or what was read of it.
    #[error(transparent)]
    Playback(#[from] PlaybackError),
    /// Not at the revision the device expects: the revision now.
    #[error("the playback configuration changed (revision {0})")]
    RevisionConflict(u64),
    /// The device reads all the conversions it may hold.
    #[error("the device reads all its conversions")]
    DeviceFull,
    /// Off the LAN, and the uplink plays as many as it may: how many.
    #[error("the uplink plays its most streams ({max})")]
    WanStreamsFull { max: u32 },
    /// Nothing the device plays fits: why.
    #[error("cannot play: {}", .0.join("; "))]
    CannotPlay(Vec<String>),
    /// The request is not one the server can act on; why, for the client.
    #[error("{0}")]
    Invalid(String),
    /// Nothing by that name for who asks; what was looked for.
    #[error("{0} not found")]
    NotFound(String),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A paired server's item that could not start through this server.
    #[error(transparent)]
    Proxy(#[from] ProxyError),
    /// The paired server a playback plays from refused or failed: its own
    /// answer, opaque, for the handler to tell.
    #[error(transparent)]
    Origin(OriginError),
}

impl crate::traced::Outcome for VodError {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Playback(_) => "playback",
            Self::RevisionConflict(_) => "revision_conflict",
            Self::DeviceFull => "device_full",
            Self::WanStreamsFull { .. } => "wan_streams_full",
            Self::CannotPlay(_) => "cannot_play",
            Self::Invalid(_) => "invalid",
            Self::NotFound(_) => "not_found",
            Self::Media(_) => "media",
            Self::Catalog(_) => "catalog",
            Self::Watch(_) => "watch",
            Self::Store(_) => "store",
            Self::Proxy(_) => "proxy",
            Self::Origin(_) => "origin",
        }
    }
}

/// A playback's requests, as the use cases serve them.
pub struct Vod<'a> {
    services: &'a Services,
}

impl Services {
    /// A playback's requests: plans, starts, controls and reads.
    pub fn vod(&self) -> Vod<'_> {
        Vod { services: self }
    }
}

/// `f`, the vod service's `call`, served the catalog without what is
/// hidden from `caller`, in its span ([`crate::traced::call`], which also
/// boxes it).
fn scoped<'a, T, F>(
    caller: &Caller,
    call: &'static str,
    f: F,
) -> impl Future<Output = Result<T, VodError>> + 'a
where
    F: Future<Output = Result<T, VodError>> + 'a,
{
    crate::catalog::scope::within_shared(caller.hidden.clone(), crate::traced::call("vod", call, f))
}

/// What [`Vod::next_up`] says will likely be played next.
pub(crate) enum NextUpOf {
    /// This item, whose details are open, with what a track override
    /// for it applies to, from the item the details show.
    Item { id: MediaId, scope: MediaId },
    /// The show's next episode after this one, whose playback started.
    NextAfter(crate::optimized::ahead::Played),
    /// The show's next episode after this one, playing, whose series
    /// pick changed mid-play: read from the catalog in the background.
    NextAfterPicked(MediaId),
}

/// What a playback is planned for: the device's capabilities, and the
/// share of the uplink it plays within (PX-46).
pub(crate) struct PlayCaps {
    caps: Option<spoolframe_types::ClientCapabilities>,
    share: Option<u64>,
    /// Planned off the LAN: of the request's one reading of its path.
    wan: bool,
}

impl PlayCaps {
    /// The device's capabilities (`over`, else its handshake's) with
    /// `display`, held to `cap`, the per-stream cap off the LAN, as the
    /// device's own limit is: every quality, Original too. And `share`, or
    /// `onward`, the share a paired server plays it on to its own device
    /// over (P8-04), if smaller: the play fits both legs.
    fn resolve(
        caller: &Caller,
        link: &LinkReading,
        over: Option<&spoolframe_types::ClientCapabilities>,
        display: Option<&spoolframe_types::DisplayCapabilities>,
        cap: Option<u64>,
        share: Option<u64>,
        onward: Option<u64>,
    ) -> Self {
        let caps = capabilities_over(caller, over, display).map(|mut caps| {
            caps.max_bitrate = caps.max_bitrate.into_iter().chain(cap).min();
            caps
        });
        Self {
            caps,
            share: share.into_iter().chain(onward).min(),
            wan: !link.on_lan,
        }
    }
}

/// What a playback plans for (P8-04): `over`, the device's own when a
/// paired server plays on to it, else its handshake's; `display`, the
/// screen's, over their HDR formats and bit depth (PGPU-06). `None` when
/// the device gave none. Every plan's capabilities are formed here,
/// through
/// [`ClientCapabilities::with_display`](spoolframe_types::ClientCapabilities::with_display)
/// even with no display, so the planner never reads a 0 height or frame
/// rate.
fn capabilities_over(
    caller: &Caller,
    over: Option<&spoolframe_types::ClientCapabilities>,
    display: Option<&spoolframe_types::DisplayCapabilities>,
) -> Option<spoolframe_types::ClientCapabilities> {
    over.or(caller.negotiated.capabilities.as_deref())
        .map(|caps| caps.with_display(display))
}

/// What a playback plays (PX-37): `plan`, of what `source` reads (the
/// film at `film`, or a copy) described as `descriptor`.
struct Planned {
    plan: PlaybackPlan,
    film: PathBuf,
    descriptor: Arc<MediaDescriptor>,
    source: Source,
}

impl Planned {
    /// The file it reads.
    fn read_path(&self) -> &Path {
        self.source.read_path(&self.film)
    }
}

/// What a playback needs to play, prepared ([`Vod::prepare`]): the
/// subtitle the client fetches beside it, the size of what it reads with
/// the file read for direct play, the conversion, and how long its
/// keyframes took to read and where from.
type Prepared = (
    Option<Sidecar>,
    (u64, Option<FileId>),
    Option<Arc<Conversion>>,
    Option<(Duration, KeyframesFrom)>,
);

impl Vod<'_> {
    fn store(&self) -> &crate::store::Store {
        self.services.auth.store()
    }

    /// The playback behind `handle`, if `caller`'s session on its device
    /// may use it. The session itself is checked again at most every
    /// `playback::RECHECK`, so reads stay off the database, and whether
    /// its item is still served with it: the backstop to ending playbacks
    /// when sessions end or the catalog changes (B-10).
    async fn use_playback(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
    ) -> Result<Playback, VodError> {
        self.use_playback_with(caller, handle, Using::Plays, Playback::clone)
            .await
    }

    /// [`Self::use_playback`], used `how` (a progress report, which a
    /// paused client sends too, keeps it alive without playing it),
    /// taking only what `read` reads of the playback (review 2026-10-11
    /// M10).
    async fn use_playback_with<T>(
        &self,
        caller: &Caller,
        handle: &PlaybackHandle,
        how: Using,
        read: impl FnOnce(&Playback) -> T,
    ) -> Result<T, VodError> {
        let endpoint = spoolframe_protocol::EndpointKey::from_bytes(*caller.device.as_bytes());
        Ok(self
            .checked(handle, &caller.session, &endpoint, how, read)
            .await?)
    }

    /// `handle`'s playback as `session` on `endpoint` uses it `how`,
    /// taking only what `read` reads of it
    /// ([`crate::reads::use_playback_checked`]): for a request, and for
    /// the HTTP playback port (PX-49), which reads with the playback's own
    /// session and device.
    pub async fn checked<T>(
        &self,
        handle: &PlaybackHandle,
        session: &spoolframe_protocol::SessionId,
        endpoint: &spoolframe_protocol::EndpointKey,
        how: Using,
        read: impl FnOnce(&Playback) -> T,
    ) -> Result<T, PlaybackError> {
        crate::reads::use_playback_checked(
            self.services.checks(),
            handle,
            session,
            endpoint,
            how,
            read,
        )
        .await
    }

    /// `stream` of the file at `path` as `to` text: reading it starts now
    /// (or is joined, or is cached) and the client fetches it when done.
    async fn read_as_text(
        &self,
        path: &Path,
        stream: &SubtitleStream,
        to: SubtitleFormat,
    ) -> Sidecar {
        let state = self.services.media().text_of(path, stream, to).await;
        Sidecar::Made { state, format: to }
    }

    /// A film or episode whose details `caller`'s device opened may be
    /// played next: its subtitles read ahead for this device, planned for
    /// its link as `link` reads, in the background, never waited on. In
    /// the request's scope, which the work it spawns carries.
    pub fn read_ahead_details(
        &self,
        caller: &Caller,
        link: &LinkReading,
        id: MediaId,
        scope: MediaId,
    ) {
        let caps = PlayCaps::resolve(
            caller,
            link,
            None,
            None,
            self.stream_cap(link.on_lan, &caller.who),
            None,
            None,
        );
        self.next_up(
            caller,
            NextUpOf::Item { id, scope },
            &caps,
            spoolframe_protocol::Quality::default(),
        );
    }

    /// Tell the work done ahead of a play ([`crate::next_up`]) that `of`
    /// will likely be played next by `caller` on its device, planned with
    /// `caps` and `quality`: in the background, never waited on.
    fn next_up(
        &self,
        caller: &Caller,
        of: NextUpOf,
        caps: &PlayCaps,
        quality: spoolframe_protocol::Quality,
    ) {
        let hook = self.services.next_up.clone();
        // Every job off: not even the next episode looked up.
        if !hook.on() {
            return;
        }
        let catalog = self.services.catalog.clone();
        let who = &caller.who;
        let viewer = crate::next_up::Viewer {
            principal: who.principal(),
            preferences: match who {
                Who::Remote(remote) => Some(remote.preferences.clone().unwrap_or_default()),
                _ => None,
            },
            device_language: caller.client.language.clone(),
            caps: caps.caps.clone(),
            share: caps.share,
            wan: caps.wan,
            quality,
            encoders: crate::encode::planning_encoders(
                &self.services.jobs,
                &self.services.transcoding.detected(),
            ),
        };
        // Served the catalog as the person's request is (P9-12).
        tokio::spawn(crate::catalog::scope::carry(async move {
            let played = match of {
                NextUpOf::Item { id, scope } => {
                    let target = crate::next_up::Target {
                        id,
                        scope,
                        for_: crate::subtitles::AheadFor::Details,
                    };
                    hook.fire(crate::next_up::NextUp::new(viewer, target, catalog))
                        .await;
                    return;
                }
                NextUpOf::NextAfter(played) => played,
                NextUpOf::NextAfterPicked(id) => match catalog.item(&id).await {
                    Ok(found) => match found.item {
                        spoolframe_types::Item::Episode(episode) => {
                            crate::optimized::ahead::Played::from(&episode)
                        }
                        _ => return,
                    },
                    Err(e) => {
                        tracing::debug!(%id, error = %e, "no episode to work ahead after");
                        return;
                    }
                },
            };
            let target = match crate::optimized::ahead::next_episode(catalog.as_ref(), &played)
                .await
            {
                // An episode's pick is the show's, which is known.
                Ok(Some(next)) => crate::next_up::Target {
                    id: next,
                    scope: played.show_id.clone(),
                    for_: crate::subtitles::AheadFor::NextEpisode,
                },
                Ok(None) => return,
                Err(e) => {
                    tracing::debug!(episode = %played.id, error = %e, "no next episode to work ahead for");
                    return;
                }
            };
            hook.fire(crate::next_up::NextUp::new(viewer, target, catalog))
                .await;
        }));
    }

    /// The plan for a playback: off the LAN or not as its path is now,
    /// with `encoders` ([`crate::encode::planning_encoders`]) and OCR as
    /// this server has them.
    #[expect(
        clippy::too_many_arguments,
        reason = "the call sites name each part; a struct would only repeat them"
    )]
    fn plan(
        &self,
        wan: bool,
        descriptor: &spoolframe_media::MediaDescriptor,
        caps: Option<&spoolframe_types::ClientCapabilities>,
        quality: spoolframe_protocol::Quality,
        share: Option<u64>,
        selection: Selection,
        bitmap: planner::Bitmap,
        encoders: &spoolframe_media::encoders::Encoders,
    ) -> PlaybackPlan {
        planner::plan_for(
            descriptor,
            caps,
            quality,
            share,
            wan,
            selection,
            bitmap,
            encoders,
            self.services.subtitles.ocr(),
        )
    }

    /// [`Self::plan`] of `descriptor`, the film at `path`, or of an
    /// optimized copy of it in its place, or with a copy's audio (PX-37,
    /// [`crate::optimized::play`]): what plays, lent for the playback.
    async fn planned(
        &self,
        (path, descriptor): (&Path, &Arc<MediaDescriptor>),
        caps: &PlayCaps,
        quality: spoolframe_protocol::Quality,
        selection: Selection,
        bitmap: planner::Bitmap,
    ) -> Planned {
        let (share, wan, caps) = (caps.share, caps.wan, caps.caps.as_ref());
        // Once for the film and every copy planned in its place.
        let encoders = crate::encode::planning_encoders(
            &self.services.jobs,
            &self.services.transcoding.detected(),
        );
        let plan = self.plan(
            wan, descriptor, caps, quality, share, selection, bitmap, &encoders,
        );
        let film = |plan| Planned {
            plan,
            film: path.to_path_buf(),
            descriptor: descriptor.clone(),
            source: Source::Film,
        };
        // Only a plan that encodes has anything to gain.
        let Some(pool) = self
            .services
            .optimized
            .as_ref()
            .filter(|_| planner::Kind::of(&plan) == planner::Kind::Transcode)
        else {
            return film(plan);
        };
        let copies = self.ready_copies(pool, path, descriptor, &plan).await;
        if copies.is_empty() {
            return film(plan);
        }
        let described: Vec<&MediaDescriptor> = copies.iter().map(|(_, d)| d).collect();
        let chosen = crate::optimized::play::choose(
            descriptor,
            &plan,
            selection,
            &described,
            |d, selection| self.plan(wan, d, caps, quality, share, selection, bitmap, &encoders),
        );
        let (at, chosen_plan, chosen_descriptor, whole) = match chosen {
            crate::optimized::play::Choice::Source => return film(plan),
            crate::optimized::play::Choice::Copy {
                copy,
                plan,
                descriptor,
            } => (copy, plan, descriptor, true),
            crate::optimized::play::Choice::Audio {
                copy,
                plan,
                descriptor,
            } => (copy, plan, descriptor, false),
        };
        let row = &copies[at].0;
        // Gone since it was described (evicted, deleted): the film.
        let lease = match pool.lease(&row.id).await {
            Ok(Some(lease)) => lease,
            Ok(None) => return film(plan),
            Err(e) => {
                tracing::warn!(copy = %row.id, error = %e, "cannot lend an optimized copy");
                return film(plan);
            }
        };
        // The film's stream the picked audio is, which a stored track of
        // the copy may stand in for.
        let audio_stream = match &chosen_plan {
            PlaybackPlan::Converted {
                audio: Some(audio), ..
            } => descriptor.audio.get(audio.index as usize).map(|t| t.index),
            _ => None,
        };
        let used = CopyUse::new(lease, &row.target, whole, audio_stream);
        let source = if whole {
            Source::WholeCopy(used)
        } else {
            Source::AudioFrom(used)
        };
        tracing::info!(
            copy = %row.id,
            media = %path.display(),
            whole = matches!(source, Source::WholeCopy(_)),
            plan = planner::Kind::of(&chosen_plan).as_str(),
            "a playback plays from an optimized copy"
        );
        Planned {
            plan: chosen_plan,
            film: path.to_path_buf(),
            descriptor: Arc::new(chosen_descriptor),
            source,
        }
    }

    /// The ready copies of the film at `path` (described as `source`) made
    /// from it as it is now that may play `plan` or lend it their audio
    /// ([`crate::optimized::play::worth_describing`]), each described as
    /// the planner sees it: the film with its stored tracks in their
    /// streams' places ([`crate::optimized::play::built`]), each track
    /// read at once. One that cannot be read is passed over, and the film
    /// plays as planned.
    async fn ready_copies(
        &self,
        pool: &crate::optimized::Pool,
        path: &Path,
        source: &MediaDescriptor,
        plan: &PlaybackPlan,
    ) -> Vec<(crate::store::optimized::CopyRow, MediaDescriptor)> {
        let store = self.store();
        let rows = match store.ready_optimized_copies(&path.to_string_lossy()).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(media = %path.display(), error = %e, "cannot list the optimized copies");
                return Vec::new();
            }
        };
        if rows.is_empty() {
            return Vec::new();
        }
        // A copy of the file as it was is not the file now.
        let Ok(stamp) = crate::files::stamp_text(path).await else {
            return Vec::new();
        };
        let described = rows
            .into_iter()
            .filter(|r| {
                r.source_stamp == stamp
                    && crate::optimized::play::worth_describing(plan, source, &r.video)
            })
            .map(|row| async move {
                let files = pool.files_of(&row.tracks);
                let id = &row.id;
                let describe = |file: PathBuf| async move {
                    match self.services.prober.describe(&file).await {
                        Ok(described) => Some(described),
                        Err(e) => {
                            tracing::warn!(copy = %id, error = %e, "cannot describe an optimized copy's track");
                            None
                        }
                    }
                };
                let video = match files.video.clone() {
                    Some(file) => Some(describe(file).await?),
                    None => None,
                };
                let mut audio = Vec::new();
                for (stream, file) in &files.audio {
                    audio.push((*stream, describe(file.clone()).await?));
                }
                let audio: Vec<(u32, &MediaDescriptor)> =
                    audio.iter().map(|(s, d)| (*s, &**d)).collect();
                let built = crate::optimized::play::built(source, video.as_deref(), &audio)?;
                Some((row, built))
            });
        futures_util::future::join_all(described)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// What `plan` of `planned` needs to play as `handle` ([`Prepared`]):
    /// the conversion started at `start`. `replaces` is the playback as it
    /// was, when this is a change: direct play goes on reading the file it
    /// began with, or none. `trace` is the playback's, which its
    /// conversion's spans link to.
    #[expect(
        clippy::too_many_arguments,
        reason = "the call sites name each part; a struct would only repeat them"
    )]
    async fn prepare(
        &self,
        handle: &PlaybackHandle,
        id: &MediaId,
        planned: &Planned,
        plan: &PlaybackPlan,
        quality: spoolframe_protocol::Quality,
        start: Option<Duration>,
        replaces: Option<&Playback>,
        trace: &crate::playback::PlaybackTrace,
    ) -> Result<Prepared, VodError> {
        let (path, descriptor) = (planned.read_path(), &planned.descriptor);
        let video_from = planned.source.video_from();
        let audio_from = planned.source.audio_from();
        Ok(match plan {
            PlaybackPlan::Direct { subtitle, .. } => {
                let subtitle = match subtitle {
                    Some(planned) => {
                        let stream = &descriptor.subtitles[planned.index as usize];
                        // Planned as another format than its own: read
                        // as text (P2-07).
                        if let Some((_, to)) = crate::subtitle_ahead::read_as_text(plan, descriptor)
                        {
                            Some(self.read_as_text(path, stream, to).await)
                        } else if let SubtitleSource::External { path } = &stream.source {
                            Some(Sidecar::File {
                                // Synced or offset (PX-03), what it is
                                // served as.
                                path: self.services.subtitle_timings.resolve(path).await,
                                format: planned.format,
                            })
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                let metadata = tokio::fs::metadata(path).await.map_err(|e| {
                    tracing::warn!(%id, error = %e, "cannot stat a media file");
                    PlaybackError::Unavailable("the media file could not be read".into())
                })?;
                let file = FileId::of(&metadata);
                // The file it began with, if it reads the same one: a
                // re-plan may move it to or from an optimized copy (PX-37).
                if replaces
                    .filter(|p| p.read_path() == path)
                    .and_then(|p| p.file)
                    .is_some_and(|began| began != file)
                {
                    tracing::warn!(%id, "a media file was replaced during its playback");
                    return Err(PlaybackError::Unavailable(
                        "the media file changed during playback".into(),
                    )
                    .into());
                }
                (subtitle, (metadata.len(), Some(file)), None, None)
            }
            PlaybackPlan::Converted {
                delivery,
                video,
                audio,
                subtitle,
                ..
            } => {
                // Frame previews made ahead wait while the playback is
                // prepared (PX-25): its subtitle read, its keyframes read
                // (a whole file, when its index will not do), until its
                // conversion, which counts itself, has started.
                let _preparing = self.services.jobs.encoding().begin();
                // Text the client fetches beside the stream: read from
                // pictures; or, for HLS, any text, as the WebVTT of
                // its subtitle rendition (P2-07).
                let text = match crate::subtitle_ahead::read_as_text(plan, descriptor) {
                    Some((index, to)) => Some(
                        self.read_as_text(path, &descriptor.subtitles[index as usize], to)
                            .await,
                    ),
                    None => None,
                };
                // HLS of a copied video is cut at its keyframes: from the
                // file's index where it lists them all (PX-25).
                let mut keyframes_read = None;
                let keyframes = match (delivery, video) {
                    (Delivery::Hls, Some(ConvertedVideo::Copy { .. })) => {
                        let reading = std::time::Instant::now();
                        let (keyframes, from) = self
                            .services
                            .prober
                            .keyframes_from(video_from.unwrap_or(path))
                            .await
                            .map_err(|e| {
                                tracing::warn!(%id, error = %e, "cannot list keyframes");
                                PlaybackError::Failed(
                                    "the file's keyframes could not be read".into(),
                                )
                            })?;
                        tracing::debug!(%id, ?from, count = keyframes.len(), "keyframes");
                        keyframes_read = Some((reading.elapsed(), KeyframesFrom::of(&from)));
                        Some(keyframes)
                    }
                    _ => None,
                };
                // An AC-3 or E-AC-3 track in fMP4 needs a packet before
                // the first cut: where its first one is, read up to it. A
                // read that fails leaves the conversion as planned.
                let audio_first_ms = match (delivery, audio) {
                    (Delivery::Hls, Some(a))
                        if crate::encode::sample_entry_from_packets(a.action) =>
                    {
                        match descriptor.audio.get(a.index as usize) {
                            Some(stream) => self
                                .services
                                .prober
                                .first_packet_ms(audio_from.unwrap_or(path), stream.index)
                                .await
                                .inspect_err(|e| {
                                    tracing::warn!(%id, error = %e, "cannot read where the audio starts");
                                })
                                .ok()
                                .flatten(),
                            None => None,
                        }
                    }
                    _ => None,
                };
                // A new conversion's first epoch is past the old one's, so
                // reads of the old one are told to start over. The old one
                // runs until the new one has started, so the new one takes
                // no slot of its own: it shares the old one's, or, weighing
                // more or less (a subtitle burned in, or no longer), counts
                // the old one's share as free.
                let replaced = replaces
                    .and_then(|p| p.conversion.as_ref())
                    .map(|c| c.job());
                let first_epoch = match replaces {
                    Some(_) => replaced.as_ref().map_or(0, |job| job.epoch) + 1,
                    None => 0,
                };
                let transcoding = &self.services.transcoding;
                // A subtitle file carried into the conversion is carried as
                // it is served: synced or offset (PX-03), a download synced
                // (PX-02).
                let carried = match subtitle {
                    Some(ConvertedSubtitle { index, .. }) => self.served(descriptor, *index).await,
                    None => descriptor.clone(),
                };
                let conversion = Conversion::start(
                    self.services.jobs.clone(),
                    ConversionSource {
                        handle: handle.as_str(),
                        path,
                        video_from,
                        audio_from,
                        descriptor: carried,
                        plan,
                        gpus: transcoding.detected(),
                        keyframes,
                        audio_first_ms,
                        first_epoch,
                        slot: replaced.and_then(|job| job.slot()),
                        start_rung: planner::start_rung(plan, quality),
                        trace: trace.clone(),
                    },
                    start,
                )
                .await
                .map_err(|e| {
                    if !matches!(e, JobError::Busy) {
                        tracing::warn!(%id, error = %e, "cannot start a conversion");
                    }
                    crate::reads::conversion_error(e)
                })?;
                (text, (0, None), Some(conversion), keyframes_read)
            }
            PlaybackPlan::Unsupported { reasons } => {
                return Err(VodError::CannotPlay(reasons.clone()));
            }
            other => {
                return Err(VodError::CannotPlay(vec![format!(
                    "{other:?} is not served yet"
                )]));
            }
        })
    }

    /// Off the LAN, a playback takes a share of the uplink (PX-46), and
    /// may be one too many: its place, held from here, so a start that
    /// fails on the way gives it back when the admission is dropped. None
    /// on the LAN.
    fn reserve_uplink(
        &self,
        on_lan: bool,
        who: &Who,
    ) -> Result<Option<crate::uplink::Admission>, VodError> {
        if on_lan {
            return Ok(None);
        }
        self.services
            .uplink
            .reserve(uplink_class(who))
            .map(Some)
            .map_err(|full| VodError::WanStreamsFull {
                max: u32::try_from(full.max).unwrap_or(u32::MAX),
            })
    }

    /// The per-stream cap (`network.uplink.per_stream`) on `who`'s
    /// playback over a link on the LAN or not: off the LAN, unless it
    /// spares this server's own accounts and `who` has one.
    fn stream_cap(&self, on_lan: bool, who: &Who) -> Option<u64> {
        if on_lan {
            return None;
        }
        let account = match who {
            Who::Local(_) => crate::uplink::Account::Local,
            _ => crate::uplink::Account::Guest,
        };
        self.services.uplink.settings().stream_cap(account)
    }

    /// `answered`, by the paired server a playback plays from (P8-04): a
    /// playback that server ended ends here too.
    fn remote_answered<T>(
        &self,
        handle: &PlaybackHandle,
        answered: Result<T, OriginError>,
    ) -> Result<T, VodError> {
        answered.map_err(|e| {
            if e.ended.is_some() {
                tracing::info!(handle = %handle.as_str(), error = %e, "the paired server ended a playback; it ends");
                self.services.playbacks.end(
                    handle,
                    crate::playback::EndReason::Failed(ORIGIN_GONE.into()),
                );
            }
            VodError::Origin(e)
        })
    }

    /// `id`'s media file and Spoolframe's description of it.
    async fn describe(&self, id: &MediaId) -> Result<(PathBuf, Arc<MediaDescriptor>), VodError> {
        Ok(self.services.media().describe(id).await?)
    }

    /// `descriptor` with its subtitle `index`, when a file, as what it is
    /// served as (PX-03): its synced or offset copy, when it has one.
    async fn served(&self, descriptor: &Arc<MediaDescriptor>, index: u32) -> Arc<MediaDescriptor> {
        let Some(SubtitleStream {
            source: SubtitleSource::External { path },
            ..
        }) = descriptor.subtitles.get(index as usize)
        else {
            return descriptor.clone();
        };
        let resolved = self.services.subtitle_timings.resolve(path).await;
        if &resolved == path {
            return descriptor.clone();
        }
        let mut served = (**descriptor).clone();
        served.subtitles[index as usize].source = SubtitleSource::External { path: resolved };
        Arc::new(served)
    }

    /// The tracks to plan with: the client's, or, when it sent none, the
    /// ones the principal's preferences and override choose (P1-20).
    async fn selection(
        &self,
        caller: &Caller,
        id: &MediaId,
        descriptor: &MediaDescriptor,
        selection: Option<Selection>,
    ) -> Result<(Selection, Option<ChosenTracks>), VodError> {
        if let Some(selection) = selection {
            return Ok((selection, None));
        }
        let who = &caller.who;
        let store = self.store();
        let preferences = self.track_preferences(who).await?;
        let scope = self.override_scope(id).await?;
        let override_ = store.track_override(who.principal(), &scope).await?;
        let chosen = tracks::choose(
            &descriptor.tracks(),
            &preferences,
            override_.as_ref(),
            caller.client.language.as_deref(),
        );
        Ok((chosen.selection, Some(chosen)))
    }

    /// How a picked bitmap subtitle is shown: as the client asked, or, for
    /// `Auto`, as the principal's preferences say.
    async fn bitmap(
        &self,
        who: &Who,
        requested: BitmapSubtitles,
    ) -> Result<planner::Bitmap, VodError> {
        if let Some(asked) = planner::Bitmap::asked(requested) {
            return Ok(asked);
        }
        let preferences = self.track_preferences(who).await?;
        Ok(planner::Bitmap::Preferred(
            self.services
                .subtitles
                .preference(preferences.subtitles.bitmap),
        ))
    }

    /// `who`'s track preferences ([`crate::media`]).
    async fn track_preferences(
        &self,
        who: &Who,
    ) -> Result<spoolframe_types::TrackPreferences, VodError> {
        Ok(self.services.media().track_preferences(who).await?)
    }

    /// What a track override for `id` applies to ([`crate::media`]).
    async fn override_scope(&self, id: &MediaId) -> Result<MediaId, VodError> {
        Ok(self.services.media().override_scope(id).await?)
    }
}

/// Who plays a playback, on the device `client` describes.
fn viewer(who: &Who, client: &ClientInfo) -> crate::playback::Viewer {
    crate::playback::Viewer {
        user_id: who.principal().to_string(),
        username: who.log_name(),
        display_name: who.display_name().to_owned(),
        device_name: client.device_name.clone(),
        client_name: client.client_name.clone(),
        platform: client.platform,
    }
}

/// Whose share of the uplink a playback off the LAN takes (PX-46): an
/// admin's is the owner's.
fn uplink_class(who: &Who) -> crate::uplink::Class {
    match who {
        Who::Local(user) if user.role == spoolframe_types::Role::Admin => {
            crate::uplink::Class::Owner
        }
        _ => crate::uplink::Class::Guest,
    }
}
