//! Subtitles read ahead of a play: the tracks a playback would read as
//! text (P2-07), an embedded text track converted or a bitmap one read
//! with OCR, read before anyone presses play, into the cache that
//! playback reads them from ([`Subtitles::read_ahead`]).
//!
//! An embedded track's packets are spread through the whole film, so
//! reading one as text reads all of it: 68 s for a Blu-ray remux's PGS
//! track on Fulcrum's disk pool, past what an app waits for its
//! subtitle. Two
//! moments say what will be played next: an episode's playback starting
//! (its show's next episode, in Next up order), and an item's details
//! being opened (that item). The read ahead hears of both as a job of the
//! next up hook ([`crate::next_up`]), while `subtitles.read_ahead` is on.
//!
//! The tracks are those a playback started now would read: planned for
//! the device asking, with the person's track preferences and their
//! pick for the series or movie, as [`crate::tracks::choose`] picks them
//! at a start. Besides, the forced tracks in the chosen audio's
//! language, which a player shows over that audio. Never every track of
//! every file.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;

use spoolframe_catalog::Catalog;
use spoolframe_media::{MediaDescriptor, Prober};
use spoolframe_protocol::{ConvertedSubtitle, PlaybackPlan, Selection, SubtitleAction};
use spoolframe_types::{Delivery, MediaId, SubtitleFormat, TrackPreferences};

use crate::meter::Counter;
use crate::next_up::{AheadFor, NextUp, NextUpJob, Viewer};
use crate::planner;
use crate::recent::Recent;
use crate::store::Store;
use crate::subtitles::{ReadAhead, Subtitles, TextSource};
use crate::tracks;
use tokio::sync::Semaphore;

/// The most forced tracks read ahead beside the chosen one.
const MAX_FORCED: usize = 2;

/// The subtitle a playback planned as `plan` reads as text (P2-07): its
/// index in `descriptor` and the format, if it reads one. What a
/// playback's preparing reads, and so what is read ahead.
pub fn read_as_text(
    plan: &PlaybackPlan,
    descriptor: &MediaDescriptor,
) -> Option<(u32, SubtitleFormat)> {
    match plan {
        PlaybackPlan::Direct {
            subtitle: Some(planned),
            ..
        } => {
            let stream = descriptor.subtitles.get(planned.index as usize)?;
            // Planned as another format than its own.
            (planned.format != spoolframe_media::codecs::subtitle_format(&stream.codec))
                .then_some((planned.index, planned.format))
        }
        PlaybackPlan::Converted {
            delivery, subtitle, ..
        } => match (delivery, subtitle) {
            // For HLS, any text, as the WebVTT of its subtitle rendition.
            (
                Delivery::Hls,
                Some(ConvertedSubtitle {
                    index,
                    action:
                        SubtitleAction::Copy { .. }
                        | SubtitleAction::Convert { .. }
                        | SubtitleAction::Ocr { .. },
                }),
            ) => Some((*index, SubtitleFormat::WebVtt)),
            (
                _,
                Some(ConvertedSubtitle {
                    index,
                    action: SubtitleAction::Ocr { to, .. },
                }),
            ) => Some((*index, *to)),
            _ => None,
        },
        _ => None,
    }
}

/// What the read ahead works with.
#[derive(Clone)]
pub struct Sources {
    pub catalog: Arc<dyn Catalog>,
    pub prober: Arc<Prober>,
    pub store: Store,
    pub subtitles: Arc<Subtitles>,
}

/// How long an item read ahead for a person is not looked at again.
const AHEAD_AGAIN: Duration = Duration::from_secs(10 * 60);

/// The most items remembered as read ahead lately.
const MAX_AHEAD_SEEN: usize = 4096;

/// Items looked up to be read ahead at once: each asks the catalog for
/// its file (Plex, uncached) and probes it.
pub const MAX_AHEAD_LOOKUPS: usize = 2;

/// The read ahead as a job told of each next up
/// ([`crate::next_up::NextUpHook`]), on while `subtitles.read_ahead` is:
/// a live setting.
pub struct SubtitlesAhead {
    sources: Sources,
    on: AtomicBool,
    /// Places for items looked up ([`MAX_AHEAD_LOOKUPS`]).
    lookups: Arc<Semaphore>,
    /// What was looked at lately, for a person on a device
    /// ([`due_key`]): not again for [`AHEAD_AGAIN`].
    seen: Recent<String>,
    /// Items looked up (their file asked for, probed).
    looked: Counter,
}

impl std::fmt::Debug for SubtitlesAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitlesAhead")
            .field("on", &self.on)
            .finish_non_exhaustive()
    }
}

impl SubtitlesAhead {
    pub fn new(sources: Sources, on: bool) -> Self {
        Self {
            sources,
            on: AtomicBool::new(on),
            lookups: Arc::new(Semaphore::new(MAX_AHEAD_LOOKUPS)),
            seen: Recent::new(AHEAD_AGAIN, MAX_AHEAD_SEEN),
            looked: Counter::default(),
        }
    }

    /// `subtitles.read_ahead` changed: from the next next up on.
    pub fn set_on(&self, on: bool) {
        if self.on.swap(on, Ordering::SeqCst) != on {
            tracing::info!(on, "subtitles read ahead of a play");
        }
    }

    /// A place to look an item up, held while it is: waited for if
    /// `wait`, else `None` while all are taken.
    async fn lookup(&self, wait: bool) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let lookups = self.lookups.clone();
        if wait {
            lookups.acquire_owned().await.ok()
        } else {
            lookups.try_acquire_owned().ok()
        }
    }

    /// Items looked up (their file asked for, probed) to be read ahead.
    pub fn looked(&self) -> u64 {
        self.looked.get()
    }

    /// Read ahead the tracks a playback of `next` would read as text.
    /// Each failure is logged and ends it: nothing waits on this.
    ///
    /// At most [`MAX_AHEAD_LOOKUPS`] look an item up at once (its file
    /// from the catalog, its probe): a details page opened while they
    /// are busy is skipped, a next episode waits its turn. Its file and
    /// its probe are read at most once in [`AHEAD_AGAIN`] for one device,
    /// quality and set of the person's choices: a pick or preferences
    /// changed since are looked at again. A look that left a track
    /// unqueued for want of room is not counted as done.
    pub async fn item(&self, next: &NextUp) {
        let (viewer, target) = (&next.viewer, &next.target);
        let Some(_lookup) = self.lookup(target.for_ == AheadFor::NextEpisode).await else {
            tracing::debug!(id = %target.id, "too many items looked up to read subtitles ahead");
            return;
        };
        let choices = match Choices::read(&self.sources.store, next).await {
            Ok(choices) => choices,
            Err(e) => {
                tracing::debug!(id = %target.id, error = %e, "cannot read track preferences");
                return;
            }
        };
        let key = due_key(viewer, &target.id, &choices);
        if !self.seen.due(key.clone()) {
            return;
        }
        self.looked.inc();
        if read(&self.sources, next, &choices).await == Look::Full {
            self.seen.forget(&key);
        }
    }
}

impl NextUpJob for SubtitlesAhead {
    fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    fn work<'a>(&'a self, next: &'a NextUp) -> BoxFuture<'a, ()> {
        Box::pin(self.item(next))
    }
}

/// What chooses the tracks a start plays: the person's track preferences
/// and their pick for the series or movie.
struct Choices {
    preferences: TrackPreferences,
    override_: Option<spoolframe_policy::tracks::TrackOverride>,
}

impl Choices {
    /// The choices of `next`'s viewer for its target.
    async fn read(store: &Store, next: &NextUp) -> Result<Self, crate::store::StoreError> {
        let (viewer, target) = (&next.viewer, &next.target);
        let preferences = async {
            match &viewer.preferences {
                Some(preferences) => Ok(preferences.clone()),
                None => store.track_preferences(viewer.principal).await,
            }
        };
        let override_ = store.track_override(viewer.principal, &target.scope);
        let (preferences, override_) = tokio::try_join!(preferences, override_)?;
        Ok(Self {
            preferences,
            override_,
        })
    }
}

/// How a look at an item ended.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// Done: what it would read is queued, made, or not to be read.
    Done,
    /// A track was not queued: too many wait to be read ahead.
    Full,
}

/// Read ahead what a playback of `next` would read as text with
/// `choices`, its lookup already allowed.
async fn read(sources: &Sources, next: &NextUp, choices: &Choices) -> Look {
    let (viewer, target) = (&next.viewer, &next.target);
    let (id, for_) = (&target.id, target.for_);
    let Some(path) = next.path().await else {
        return Look::Done;
    };
    let descriptor = match sources.prober.describe_idle(path).await {
        Ok(descriptor) => descriptor,
        Err(e) => {
            tracing::debug!(%id, error = %e, "cannot describe a file to read subtitles ahead");
            return Look::Done;
        }
    };
    let Choices {
        preferences,
        override_,
    } = choices;
    let selections = selections(viewer, preferences, override_.as_ref(), &descriptor);
    let bitmap =
        planner::Bitmap::Preferred(sources.subtitles.preference(preferences.subtitles.bitmap));
    let mut look = Look::Done;
    for selection in selections {
        let plan = planner::plan_for(
            &descriptor,
            viewer.caps.as_ref(),
            viewer.quality,
            viewer.share,
            viewer.wan,
            selection,
            bitmap,
            &viewer.encoders,
            sources.subtitles.ocr(),
        );
        let Some((index, to)) = read_as_text(&plan, &descriptor) else {
            continue;
        };
        let stream = &descriptor.subtitles[index as usize];
        let done = sources
            .subtitles
            .read_ahead(TextSource { path, stream, to }, for_)
            .await;
        tracing::debug!(%id, index, ?done, "subtitle read ahead");
        if done == ReadAhead::Full {
            look = Look::Full;
        }
    }
    look
}

/// What a look at `id` for `viewer` is known by: the person, the item,
/// what plans its playback (the quality, and the device's capabilities,
/// delivery as well as subtitle formats, with its link) and what chooses
/// its tracks (`choices`), hashed. Another device or quality may read
/// another track or format, and so may a pick or preferences changed
/// since, so each is looked at again.
fn due_key(viewer: &Viewer, id: &MediaId, choices: &Choices) -> String {
    use std::hash::{Hash, Hasher};
    let mut plan = std::collections::hash_map::DefaultHasher::new();
    // The device's language too: preferences that say "the device's
    // language" choose by it.
    (
        viewer.quality,
        &viewer.caps,
        viewer.share,
        viewer.wan,
        &viewer.device_language,
    )
        .hash(&mut plan);
    // Neither has `Hash`; their JSON says all they hold.
    serde_json::to_string(&(&choices.preferences, &choices.override_))
        .unwrap_or_default()
        .hash(&mut plan);
    format!("{} {id} {:016x}", viewer.principal, plan.finish())
}

/// The selections a start by `viewer` would play, and one per forced
/// track in the chosen audio's language besides.
fn selections(
    viewer: &Viewer,
    preferences: &TrackPreferences,
    override_: Option<&spoolframe_policy::tracks::TrackOverride>,
    descriptor: &MediaDescriptor,
) -> Vec<Selection> {
    let media = descriptor.tracks();
    let chosen = tracks::choose(
        &media,
        preferences,
        override_,
        viewer.device_language.as_deref(),
    )
    .selection;
    let audio_language = chosen
        .audio
        .and_then(|i| media.audio.get(i as usize))
        .and_then(|a| a.language.clone());
    let forced = media
        .subtitles
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            s.forced
                && Some(*i as u32) != chosen.subtitle
                && match (&s.language, &audio_language) {
                    (Some(s), Some(a)) => spoolframe_types::language::same_language(s, a),
                    _ => false,
                }
        })
        .take(MAX_FORCED)
        .map(|(i, _)| Selection {
            audio: chosen.audio,
            subtitle: Some(i as u32),
        });
    std::iter::once(chosen).chain(forced).collect()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made with blocking calls"
)]
mod tests {
    use super::*;
    use crate::principal::Principal;
    use spoolframe_media::encoders::Encoders;
    use spoolframe_protocol::Quality;
    use spoolframe_types::ClientCapabilities;

    fn viewer(quality: Quality, caps: Option<ClientCapabilities>) -> Viewer {
        Viewer {
            principal: Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
                uuid::Uuid::from_u128(1),
            )),
            preferences: None,
            device_language: None,
            caps,
            share: None,
            wan: false,
            quality,
            encoders: Encoders::software_baseline(),
        }
    }

    /// No preferences and no pick.
    fn nothing_chosen() -> Choices {
        Choices {
            preferences: TrackPreferences::default(),
            override_: None,
        }
    }

    /// A look is known by what plans the playback: another quality, or a
    /// device that plays other containers, is looked at again; the same
    /// is not.
    #[test]
    fn a_look_is_known_by_its_quality_and_device() {
        let id: MediaId = "plex:movie:1".parse().unwrap();
        let caps = ClientCapabilities::default();
        let mut other_caps = caps.clone();
        other_caps
            .containers
            .insert(spoolframe_types::Container::Matroska);
        let none = nothing_chosen();
        let base = due_key(&viewer(Quality::default(), Some(caps.clone())), &id, &none);
        assert_eq!(
            base,
            due_key(&viewer(Quality::default(), Some(caps.clone())), &id, &none)
        );
        let bitrate = Quality::Bitrate {
            max_bitrate: 2_000_000,
        };
        assert_ne!(base, due_key(&viewer(bitrate, Some(caps)), &id, &none));
        assert_ne!(
            base,
            due_key(&viewer(Quality::default(), Some(other_caps)), &id, &none)
        );
    }

    /// A pick for the series or movie made since the last look, or other
    /// preferences, may choose another track: it is looked at again.
    #[test]
    fn a_look_is_known_by_the_person_s_choices() {
        let id: MediaId = "plex:movie:1".parse().unwrap();
        let viewer = viewer(Quality::default(), None);
        let base = due_key(&viewer, &id, &nothing_chosen());
        let picked = Choices {
            override_: Some(spoolframe_policy::tracks::TrackOverride {
                subtitle: Some(spoolframe_policy::tracks::SubtitleChoice::Off),
                ..Default::default()
            }),
            ..nothing_chosen()
        };
        assert_ne!(base, due_key(&viewer, &id, &picked));
        let mut preferences = TrackPreferences::default();
        preferences.subtitles.mode = spoolframe_types::SubtitleMode::Always;
        let preferred = Choices {
            preferences,
            ..nothing_chosen()
        };
        assert_ne!(base, due_key(&viewer, &id, &preferred));
    }

    /// Two devices alike but for their language: preferences for "the
    /// device's language" choose another track on each, so the second is
    /// looked at too.
    #[test]
    fn a_look_is_known_by_the_device_s_language() {
        let id: MediaId = "plex:movie:1".parse().unwrap();
        let mut english = viewer(Quality::default(), None);
        english.device_language = Some("en".into());
        let mut french = english.clone();
        french.device_language = Some("fr".into());
        let chosen = nothing_chosen();
        assert_ne!(
            due_key(&english, &id, &chosen),
            due_key(&french, &id, &chosen)
        );
    }

    /// At most two items are looked up to be read ahead at once: a
    /// details page's is skipped while both are taken, a next episode's
    /// waits for one.
    #[tokio::test]
    async fn items_are_looked_up_to_be_read_ahead_two_at_a_time() {
        use spoolframe_media::sandbox::Tool;
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-ahead-lookups").await;
        let subtitles = Arc::new(
            Subtitles::new(
                spoolframe_media::ocr::Ocr::disabled(),
                Tool::unconfined("ffmpeg"),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &crate::subtitles::OcrSettings {
                    mode: crate::subtitles::OcrMode::Never,
                    threads: 1,
                    cache_bytes: 1 << 20,
                    cache_dir: dir.as_ref().join("subtitles"),
                },
            )
            .unwrap(),
        );
        let ahead = Arc::new(SubtitlesAhead::new(
            Sources {
                catalog: Arc::new(crate::catalog::LiveCatalog::default()),
                prober: Arc::new(Prober::new(
                    Tool::unconfined("ffprobe"),
                    Prober::DEFAULT_TIMEOUT,
                )),
                store: Store::open(dir.as_ref())
                    .await
                    .unwrap()
                    .with_clock(crate::clock::Clock::frozen()),
                subtitles,
            },
            true,
        ));
        let first = ahead.lookup(false).await.expect("a place");
        let _second = ahead.lookup(false).await.expect("a place");
        assert!(ahead.lookup(false).await.is_none(), "a third at once");
        let waiting = tokio::spawn({
            let ahead = ahead.clone();
            async move { ahead.lookup(true).await.is_some() }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "a next episode's did not wait");
        drop(first);
        assert!(waiting.await.unwrap());
    }
}
