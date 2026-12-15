//! The targets a stored copy is made for: the class of device a download
//! is written for, a track download's quality, and the video a track's
//! copy is asked with. Rows of [`super::optimized`] name them, so they
//! are the store's; `downloads` re-exports them where it always had them.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use spoolframe_types::{
    AudioCodec, ClientCapabilities, Container, HdrFormat, Platform, VideoCodec, VideoLimits,
};

use super::optimized::CopyVideo;

/// The kind of device a download is written for: its container, and what
/// it plays as it is. A platform family, from `Hello.platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceClass {
    /// iPhone, iPad and Mac: MP4, text subtitles as `mov_text`.
    Apple,
    /// The Linux app and the SDK's command-line clients: Matroska.
    Linux,
}

impl DeviceClass {
    /// The class of a client on `platform`; `None` for one that has no
    /// downloads (tvOS, Android, Android TV and Xbox for now, the web, a
    /// platform this build does not know).
    pub fn of(platform: Platform) -> Option<Self> {
        match platform {
            Platform::Ios | Platform::Macos => Some(Self::Apple),
            Platform::Linux | Platform::Cli => Some(Self::Linux),
            Platform::Tvos
            | Platform::Android
            | Platform::AndroidTv
            | Platform::Xbox
            | Platform::Web
            | Platform::Unknown => None,
        }
    }

    /// The name in a copy's target, in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Linux => "linux",
        }
    }

    /// The class `s` names, as [`DeviceClass::as_str`] spells it.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "apple" => Some(Self::Apple),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }

    /// The audio codecs a copy for this class keeps as they are; any
    /// other is converted. Apple's players take no DTS or TrueHD; the
    /// Linux app plays every codec the server names.
    pub fn keep_audio(self) -> BTreeSet<AudioCodec> {
        let apple = [
            AudioCodec::Aac,
            AudioCodec::Ac3,
            AudioCodec::Eac3,
            AudioCodec::Alac,
            AudioCodec::Flac,
            AudioCodec::Mp3,
        ];
        match self {
            Self::Apple => apple.into(),
            Self::Linux => apple
                .into_iter()
                .chain([
                    AudioCodec::Dts,
                    AudioCodec::TrueHd,
                    AudioCodec::Opus,
                    AudioCodec::Vorbis,
                    AudioCodec::Pcm,
                ])
                .collect(),
        }
    }
}

impl DeviceClass {
    /// The container its downloads are written in.
    pub fn container(self) -> Container {
        match self {
            Self::Apple => Container::Mp4,
            Self::Linux => Container::Matroska,
        }
    }

    /// What a device of this class plays, for a client that sent no
    /// capabilities: Apple's players take H.264 and HEVC with their HDR;
    /// the Linux app plays every codec the server names.
    pub fn capabilities(self) -> ClientCapabilities {
        let video = match self {
            Self::Apple => [VideoCodec::H264, VideoCodec::Hevc].into(),
            Self::Linux => [
                VideoCodec::H264,
                VideoCodec::Hevc,
                VideoCodec::Av1,
                VideoCodec::Vp9,
                VideoCodec::Vp8,
                VideoCodec::Mpeg2,
                VideoCodec::Mpeg4,
                VideoCodec::Vc1,
            ]
            .into(),
        };
        ClientCapabilities {
            video,
            audio: self.keep_audio(),
            containers: [self.container()].into(),
            max_video: Some(VideoLimits {
                hdr: Some([HdrFormat::Hdr10, HdrFormat::Hlg, HdrFormat::DolbyVision].into()),
                ..VideoLimits::default()
            }),
            ..ClientCapabilities::default()
        }
    }
}

/// A track download's quality (a setting per device).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicQuality {
    /// The file, converted only where the device needs it.
    Original,
    /// AAC at 256 kbit/s.
    Aac256,
}

impl MusicQuality {
    /// The name in a copy's target, in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Aac256 => "aac256",
        }
    }

    /// The quality `s` names, as [`MusicQuality::as_str`] spells it.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "original" => Some(Self::Original),
            "aac256" => Some(Self::Aac256),
            _ => None,
        }
    }
}

/// The video a track's copy is asked with: none, as if copied, so the
/// pool stores no video.
pub const NO_VIDEO: CopyVideo = CopyVideo {
    codec: spoolframe_types::VideoCodec::Unknown,
    height: 0,
    max_bitrate: None,
    tone_map: false,
    copied: true,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_iphone_and_a_mac_download_for_apple() {
        assert_eq!(
            [Platform::Ios, Platform::Macos].map(DeviceClass::of),
            [Some(DeviceClass::Apple); 2]
        );
    }

    #[test]
    fn the_linux_app_and_the_cli_download_for_linux() {
        assert_eq!(
            [Platform::Linux, Platform::Cli].map(DeviceClass::of),
            [Some(DeviceClass::Linux); 2]
        );
    }

    #[test]
    fn an_apple_tv_android_xbox_and_the_web_have_no_downloads() {
        assert_eq!(
            [
                Platform::Tvos,
                Platform::Android,
                Platform::AndroidTv,
                Platform::Xbox,
                Platform::Web,
                Platform::Unknown
            ]
            .map(DeviceClass::of),
            [None; 6]
        );
    }

    #[test]
    fn a_class_s_name_reads_back_as_the_class() {
        for class in [DeviceClass::Apple, DeviceClass::Linux] {
            assert_eq!(DeviceClass::parse(class.as_str()), Some(class));
        }
    }
}
