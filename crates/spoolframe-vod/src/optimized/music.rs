//! A track's copy (PX-51): the one audio track the pool converts, as the
//! track's download plan asks. `downloads::music` decides when a track
//! is converted and re-exports these.

use spoolframe_media::MediaDescriptor;
use spoolframe_types::AudioCodec;

use crate::store::device_class::{DeviceClass, MusicQuality};
use crate::store::optimized::AudioRecipe;

/// AAC's rate for a lossy file converted in original quality: the best
/// a player tells from the source, in stereo.
pub const BEST_AAC: u64 = 320_000;

/// AAC's rate in the 256 kbit/s quality.
pub const AAC_256: u64 = 256_000;

/// Whether a lossless codec: ffprobe's name of the track's.
pub fn lossless(ffprobe: &str) -> bool {
    matches!(
        ffprobe,
        "flac"
            | "alac"
            | "ape"
            | "wavpack"
            | "tta"
            | "tak"
            | "shorten"
            | "mlp"
            | "truehd"
            | "wmalossless"
            | "dst"
    ) || ffprobe.starts_with("pcm_")
        || ffprobe.starts_with("dsd_")
}

/// The track a copy of `descriptor`'s file for `class` in `quality`
/// stores, if it converts: what `spoolframe_server::downloads::music::plan`
/// decides and the pool makes.
pub fn recipe(
    descriptor: &MediaDescriptor,
    class: DeviceClass,
    quality: MusicQuality,
) -> Option<AudioRecipe> {
    let audio = descriptor.audio.first()?;
    let channels = audio.channels.unwrap_or(2).max(1);
    let lossless = lossless(&audio.codec);
    let (codec, bitrate) = match quality {
        MusicQuality::Aac256 => (AudioCodec::Aac, AAC_256),
        MusicQuality::Original if lossless => match class {
            DeviceClass::Apple => (AudioCodec::Alac, 0),
            DeviceClass::Linux => (AudioCodec::Flac, 0),
        },
        MusicQuality::Original => (AudioCodec::Aac, BEST_AAC),
    };
    Some(AudioRecipe {
        stream: audio.index,
        codec,
        channels,
        bitrate,
    })
}
