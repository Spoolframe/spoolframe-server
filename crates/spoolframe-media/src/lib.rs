//! Spoolframe's own view of a media file (ARCHITECTURE §6, rule 2): it
//! runs ffprobe itself and never trusts Plex to say how a file plays.
//!
//! [`MediaDescriptor`] is the full, server-side description the playback
//! planner works from. [`MediaDescriptor::tracks`] is the part a client
//! sees.

pub mod bitmap;
mod capped;
mod codec_string;
pub mod codecs;
pub mod decode;
mod descriptor;
pub mod dvb;
pub mod encoders;
mod external;
pub mod gpus;
pub mod harden;
pub mod keyframe_index;
mod keyframe_store;
pub mod ocr;
pub mod pgs;
pub mod picture;
mod probe;
mod record;
pub mod roles;
pub mod sandbox;
pub mod subsync;
pub mod subtitle_file;
pub mod vobsub;

pub use keyframe_store::KeyframeStore;

/// `work` run on the blocking pool and awaited: `None` only when it was
/// cancelled, which only a runtime shutting down does. A panic in it is
/// resumed here, as if it had been the caller's.
pub(crate) async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => Some(done),
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => None,
        },
    }
}

/// One number for the subtitle files beside `media` as they are now (each
/// one's path, size and modification time), as [`Prober::describe`] keys
/// its descriptor on them: what tells work done for a film that a sidecar
/// was added, rewritten or removed. A directory listing and a stat of
/// each: call it off the async workers. Kept in memory only; not stable
/// across builds.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (ahead.rs)"
)]
pub fn sidecar_stamp(media: &std::path::Path) -> u64 {
    external::find_stamped(media).1.hash64()
}
pub use probe::{Ahead, KeyframeTimes, KeyframesFrom, ProbeError, Prober};
pub use record::codec_string_of_mp4;

pub use descriptor::{
    AudioStream, DolbyVision, DvBase, MAX_DURATION, MediaDescriptor, SubtitleKind, SubtitleSource,
    SubtitleStream, VideoRange, VideoStream,
};
