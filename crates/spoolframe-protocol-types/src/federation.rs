//! What a federation token opens.

use serde::{Deserialize, Serialize};

/// What a token opens. A play token opens one item's playback; a
/// download token opens one item's download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TokenScope {
    #[default]
    Play,
    /// One item's download: preparing it, asking how it goes,
    /// cancelling it, reading its file and hearing `DownloadChanged`. The
    /// session it opens lives while the download is made and read, not
    /// minutes as a play's.
    Download,
    /// A scope this build does not know: refused.
    #[serde(other)]
    Unknown,
}

impl TokenScope {
    /// Its name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            TokenScope::Play => "play",
            TokenScope::Download => "download",
            TokenScope::Unknown => "unknown",
        }
    }
}
