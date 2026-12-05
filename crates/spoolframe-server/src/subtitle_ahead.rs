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
//! being opened (that item).
//!
//! The tracks are those a playback started now would read: planned for
//! the device asking, with the person's track preferences and their
//! pick for the series or movie, as [`crate::tracks::choose`] picks them
//! at a start. Besides, the forced tracks in the chosen audio's
//! language, which a player shows over that audio. Never every track of
//! every file.

use std::sync::Arc;

use spoolframe_catalog::Catalog;
use spoolframe_media::encoders::Encoders;
use spoolframe_media::{MediaDescriptor, Prober, SubtitleKind, SubtitleSource};
use spoolframe_protocol::{ConvertedSubtitle, PlaybackPlan, Quality, Selection, SubtitleAction};
use spoolframe_types::{ClientCapabilities, Delivery, MediaId, SubtitleFormat, TrackPreferences};

use crate::planner;
use crate::principal::Principal;
use crate::store::Store;
use crate::subtitles::{AheadFor, Subtitles, TextSource};
use crate::tracks;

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

/// Whom, and on what device, a playback would be planned for.
#[derive(Debug, Clone)]
pub struct Viewer {
    pub principal: Principal,
    /// Their track preferences when this server keeps none of theirs (a
    /// paired server's user, P8-04); else read from the store.
    pub preferences: Option<TrackPreferences>,
    /// The device's `Hello.language`.
    pub device_language: Option<String>,
    pub caps: Option<ClientCapabilities>,
    pub share: Option<u64>,
    pub wan: bool,
    pub quality: Quality,
    pub encoders: Encoders,
}

/// What is read ahead: an item, with what a track override for it
/// applies to ([`tracks::scope_of`]), both known to the caller.
#[derive(Debug, Clone)]
pub struct Target {
    pub id: MediaId,
    pub scope: String,
    pub for_: AheadFor,
}

/// Read ahead the tracks a playback of `target` by `viewer` would read
/// as text. Each failure is logged and ends it: nothing waits on this.
///
/// At most [`Subtitles::MAX_AHEAD_LOOKUPS`] look an item up at once
/// (its file from the catalog, its probe): a details page opened while
/// they are busy is skipped, a next episode waits its turn.
pub async fn item(sources: &Sources, viewer: &Viewer, target: &Target) {
    let Some(_lookup) = sources
        .subtitles
        .ahead_lookup(target.for_ == AheadFor::NextEpisode)
        .await
    else {
        tracing::debug!(id = %target.id, "too many items looked up to read subtitles ahead");
        return;
    };
    let (id, for_) = (&target.id, target.for_);
    // Its file, its probe and the person's choices are read at most once
    // in a while for one device and quality.
    if !sources.subtitles.ahead_due(&due_key(viewer, id)) {
        return;
    }
    sources.subtitles.ahead_looked_up();
    let path = match sources.catalog.media_path(id).await {
        Ok(path) => path,
        Err(e) => {
            tracing::debug!(%id, error = %e, "no file to read subtitles ahead of");
            return;
        }
    };
    let descriptor = match sources.prober.describe_idle(&path).await {
        Ok(descriptor) => descriptor,
        Err(e) => {
            tracing::debug!(%id, error = %e, "cannot describe a file to read subtitles ahead");
            return;
        }
    };
    // Nothing a read ahead takes (only text files beside it, read in
    // moments): no read of preferences for it.
    if !descriptor.subtitles.iter().any(|s| {
        s.kind == SubtitleKind::Bitmap || matches!(s.source, SubtitleSource::Embedded { .. })
    }) {
        return;
    }
    let preferences = match &viewer.preferences {
        Some(preferences) => preferences.clone(),
        None => match sources.store.track_preferences(viewer.principal).await {
            Ok(preferences) => preferences,
            Err(e) => {
                tracing::debug!(%id, error = %e, "cannot read track preferences");
                return;
            }
        },
    };
    let Some(selections) = selections(sources, viewer, &preferences, target, &descriptor).await
    else {
        return;
    };
    let bitmap =
        planner::Bitmap::Preferred(sources.subtitles.preference(preferences.subtitles.bitmap));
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
            .read_ahead(
                TextSource {
                    path: &path,
                    stream,
                    to,
                },
                for_,
            )
            .await;
        tracing::debug!(%id, index, ?done, "subtitle read ahead");
    }
}

/// What [`Subtitles::ahead_due`] knows a look at `id` for `viewer` by:
/// the person, the item, and what plans its playback (the quality, and
/// the device's capabilities, delivery as well as subtitle formats, with
/// its link). Another device or quality may read another track or
/// format, so it is looked at again.
fn due_key(viewer: &Viewer, id: &MediaId) -> String {
    use std::hash::{Hash, Hasher};
    let mut plan = std::collections::hash_map::DefaultHasher::new();
    format!(
        "{:?} {:?} {:?} {}",
        viewer.quality, viewer.caps, viewer.share, viewer.wan
    )
    .hash(&mut plan);
    format!("{} {id} {:016x}", viewer.principal, plan.finish())
}

/// The selections a start of `id` by `viewer` would play, and one per
/// forced track in the chosen audio's language besides.
async fn selections(
    sources: &Sources,
    viewer: &Viewer,
    preferences: &TrackPreferences,
    target: &Target,
    descriptor: &MediaDescriptor,
) -> Option<Vec<Selection>> {
    let (id, scope) = (&target.id, &target.scope);
    let override_ = sources
        .store
        .track_override(viewer.principal, scope)
        .await
        .inspect_err(|e| tracing::debug!(%id, error = %e, "cannot read a track override"))
        .ok()?;
    let media = descriptor.tracks();
    let chosen = tracks::choose(
        &media,
        preferences,
        override_.as_ref(),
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
    Some(std::iter::once(chosen).chain(forced).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let base = due_key(&viewer(Quality::default(), Some(caps.clone())), &id);
        assert_eq!(
            base,
            due_key(&viewer(Quality::default(), Some(caps.clone())), &id)
        );
        let bitrate = Quality::Bitrate {
            max_bitrate: 2_000_000,
        };
        assert_ne!(base, due_key(&viewer(bitrate, Some(caps)), &id));
        assert_ne!(
            base,
            due_key(&viewer(Quality::default(), Some(other_caps)), &id)
        );
    }
}
