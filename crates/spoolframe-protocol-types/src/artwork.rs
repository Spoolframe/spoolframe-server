//! Artwork sizes and faces, which a catalog names.

use serde::{Deserialize, Serialize};

/// The widths the server serves. A fixed set, not a free number: a free
/// width would let one client fill the cache with every width there is.
/// Clients pick the smallest that covers what they draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ArtworkSize {
    /// 160 px wide.
    Thumb,
    /// 320 px wide.
    Small,
    /// 640 px wide.
    Medium,
    /// 1280 px wide.
    Large,
    /// As the catalog has it.
    Original,
    /// A size this build does not know.
    #[serde(other)]
    Unknown,
}

impl ArtworkSize {
    /// The width to scale down to; `None` for the original.
    pub fn width(self) -> Option<u32> {
        match self {
            ArtworkSize::Thumb => Some(160),
            ArtworkSize::Small => Some(320),
            ArtworkSize::Medium => Some(640),
            ArtworkSize::Large => Some(1280),
            ArtworkSize::Original | ArtworkSize::Unknown => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ArtworkSize::Thumb => "thumb",
            ArtworkSize::Small => "small",
            ArtworkSize::Medium => "medium",
            ArtworkSize::Large => "large",
            ArtworkSize::Original => "original",
            ArtworkSize::Unknown => "unknown",
        }
    }
}

/// A face found in a backdrop (experimental `smart-crop`). Each edge is a
/// fraction of the image's width or height, from its left or top, so it
/// holds at every [`ArtworkSize`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ArtworkFace {
    pub left: f32,
    pub right: f32,
    /// A box runs from about the brow to the chin: hair is above it.
    pub top: f32,
    pub bottom: f32,
    /// The eyes' height: the mean of the two.
    pub eyes: f32,
}
