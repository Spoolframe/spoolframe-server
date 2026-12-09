//! Downloads for offline viewing (feature `spoolframe:downloads`):
//! the messages of [`crate::Request::DownloadOptions`],
//! [`crate::Request::PrepareDownload`], [`crate::Request::DownloadStatus`],
//! [`crate::Request::CancelDownload`] and
//! [`crate::Request::SyncOfflineWatch`], the
//! [`crate::Event::DownloadChanged`] event, and the
//! [`crate::resource::ResourceRequest::Download`] read.
//!
//! A download is a film or an episode written as one file for the
//! device: the source file as it is (with every track, when the device
//! plays it so), a remux of the tracks chosen, or a remux with what the
//! device cannot play converted. Apple devices (iOS, iPadOS, macOS) get
//! MP4, Linux ones Matroska; tvOS and the web have none. Tracks are named
//! by their place in the item's `Tracks`: `audio[i]`, `subtitles[i]`.
//!
//! With `spoolframe:music-downloads` too, a download may be a
//! track: in `original` quality, the file as it is when the device plays
//! it, byte for byte; else, converted, lossless as ALAC (Apple) or FLAC
//! (Linux) and lossy as AAC; or as AAC at 256 kbit/s (`aac256`). A
//! converted track keeps its tags and its cover. What a device follows
//! (an artist, a playlist, Liked) is asked with
//! [`crate::Request::MusicDownloadChanges`], and what it played offline
//! sent with [`crate::Request::SyncOfflinePlays`].
//!
//! With `spoolframe:download-addons`, a device adds tracks to a download
//! it has ([`crate::Request::DownloadAddonOptions`]): a subtitle read as
//! WebVTT ([`crate::Request::ReadTrackSubtitle`]), and an audio track
//! downloaded as a file of its own ([`crate::Request::PrepareAudioAddon`]),
//! which is a download like any other.

use serde::{Deserialize, Serialize};
use spoolframe_types::{ClientCapabilities, Container, MediaId, MediaTracks, Platform};

/// The most ids one `DownloadStatus` asks about, and the most entries one
/// `SyncOfflineWatch` carries.
pub const MAX_ASKED: usize = 500;

/// The device a paired server's item is downloaded for. The user's home
/// server sends it with `DownloadOptions` and `PrepareDownload` on the
/// item's server, which plans for this device rather than for the home
/// server's own `Hello`, as `StartPlayback`'s `capabilities` does for a
/// play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadDevice {
    pub platform: Platform,
    /// What it plays; its platform's own when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ClientCapabilities>,
}

/// What a download is made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadSource {
    /// Original quality: the file, converted only where the device needs
    /// it, at its resolution and with its HDR.
    Original,
    /// The copy in an optimized profile, by name, as
    /// `DownloadOptions::profiles` lists them. A film or an episode only.
    Profile { name: String },
    /// A track as AAC at 256 kbit/s (`spoolframe:music-downloads`),
    /// smaller than the original: for a device short of space. A lossy
    /// file at or under 256 kbit/s the device plays is sent as it is. A
    /// track only.
    Aac256,
    /// A source this build does not know, from a newer client: the server
    /// answers `InvalidInput`.
    #[serde(other)]
    Unknown,
}

/// Which tracks a download carries. The video is always there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadTracks {
    /// Every track of the file: the only choice that may send the file
    /// as it is, byte for byte.
    All,
    /// These, by their place in `Tracks`' `audio` and `subtitles`. Order
    /// and repeats do not count.
    Chosen {
        audio: Vec<u32>,
        subtitles: Vec<u32>,
    },
    /// A choice this build does not know: the server answers
    /// `InvalidInput`.
    #[serde(other)]
    Unknown,
}

impl DownloadTracks {
    /// The same choice, each list in order and without repeats: two
    /// requests that differ only so are one.
    pub fn normalized(&self) -> Self {
        match self {
            Self::Chosen { audio, subtitles } => {
                let sorted = |v: &[u32]| {
                    let mut v = v.to_vec();
                    v.sort_unstable();
                    v.dedup();
                    v
                };
                Self::Chosen {
                    audio: sorted(audio),
                    subtitles: sorted(subtitles),
                }
            }
            other => other.clone(),
        }
    }
}

/// What a download in original quality with every track would be
/// (`DownloadOptions::original`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OriginalDownload {
    /// The file itself, byte for byte: the device plays it as it is.
    AsIs,
    /// A remux, with nothing converted: another container, or subtitles
    /// beside the file to carry.
    Remux,
    /// What the device cannot play is converted first (the server keeps
    /// the conversion for the next download): the video when `video`,
    /// and the audio tracks in `audio`, by place. A choice of tracks
    /// that leaves out every one of them, and keeps the video, is a
    /// remux.
    Convert { video: bool, audio: Vec<u32> },
    /// A kind this build does not know.
    #[serde(other)]
    Unknown,
}

/// A subtitle a download would leave out, and why (`DownloadOptions`):
/// a picture subtitle in an Apple file when the viewer prefers pictures
/// (MP4 carries none), or one the server cannot write to a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct LeftOutSubtitle {
    /// Its place in `Tracks`' `subtitles`.
    pub subtitle: u32,
    /// Said to the user as it is.
    pub reason: String,
}

/// What the device may download of an item (`DownloadOptions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DownloadOptionsInfo {
    /// The item's tracks, as `Tracks` gives them: what `Chosen` names by
    /// place.
    pub tracks: MediaTracks,
    /// The choice to show first: one or two audio tracks in the viewer's
    /// languages, and every text subtitle in their languages, with the
    /// subtitle playback would pick. Always `Chosen`.
    pub preferred: DownloadTracks,
    /// The optimized profiles a download may be made in, in the order
    /// the admin set.
    pub profiles: Vec<String>,
    /// What original quality with every track would be. For a choice of
    /// tracks: `convert` when the video is converted or a chosen audio
    /// track is among `audio`, else `remux`.
    pub original: OriginalDownload,
    /// The subtitles this device's download would leave out, of all the
    /// item's, with why: leave them unticked.
    pub left_out: Vec<LeftOutSubtitle>,
    /// About each option: `Original` first, then each of `profiles` in
    /// its order. Films and episodes only: empty for a track.
    pub estimates: Vec<DownloadEstimate>,
}

/// What may be added to a download of an item without fetching the film
/// again (`DownloadAddonOptions`, feature `spoolframe:download-addons`):
/// each audio track as a file of its own, and each subtitle as WebVTT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DownloadAddonOptions {
    /// The item's tracks, as `Tracks` gives them: what `track` names by
    /// place.
    pub tracks: MediaTracks,
    /// Every audio track, in `tracks.audio`'s order.
    pub audio: Vec<AddonAudio>,
    /// Every subtitle, in `tracks.subtitles`'s order.
    pub subtitles: Vec<AddonSubtitle>,
}

/// An audio track as an add-on (`PrepareAudioAddon`): an M4A on an Apple
/// device, a Matroska audio file on Linux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct AddonAudio {
    /// Its place in `Tracks`' `audio`.
    pub track: u32,
    /// About how many bytes its file is; `None` when the server cannot
    /// tell (a lossless track, or a film whose length is not known).
    pub size: Option<u64>,
    /// Why it cannot be an add-on, said to the user as it is; `None`
    /// when it can.
    pub left_out: Option<String>,
}

/// A subtitle as an add-on (`ReadTrackSubtitle`), always WebVTT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct AddonSubtitle {
    /// Its place in `Tracks`' `subtitles`.
    pub track: u32,
    /// Why it cannot be an add-on (teletext or CEA-608 the server cannot
    /// read, pictures in a language it cannot read as text), said to the
    /// user as it is; `None` when it can.
    pub left_out: Option<String>,
}

/// About one download option (`DownloadOptions`): how large it is and
/// whether it waits for a conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DownloadEstimate {
    pub source: DownloadSource,
    /// About how many bytes the file is with every track: the item's
    /// own size where nothing is converted, else the converted video's
    /// rate and the rest of the file's over its length. `None` when the
    /// server cannot tell (the file's length is not known).
    pub size_bytes: Option<u64>,
    pub readiness: DownloadReadiness,
}

/// Whether a download option waits for a conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadReadiness {
    /// Nothing to convert, or the server already keeps the conversion:
    /// the file is written at once.
    Ready,
    /// The server converts first: the download waits for it.
    ConvertsFirst,
    /// A kind this build does not know.
    #[serde(other)]
    Unknown,
}

/// Where a download is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadState {
    /// Waiting its turn: for its conversion, for room on the server, or
    /// for a place to write it.
    Waiting,
    /// What the device cannot play is being converted, or picture
    /// subtitles read as text: `done_percent` of it, and about
    /// `eta_secs` to go, once known.
    Converting {
        done_percent: Option<u8>,
        eta_secs: Option<u64>,
    },
    /// The file is being written: `done_percent` of it, once known.
    Writing { done_percent: Option<u8> },
    /// The file is whole: `size` bytes, with this SHA-256 (64 hex
    /// digits). Read it with `ResourceRequest::Download`.
    Ready { size: u64, sha256: String },
    /// It could not be made: a conversion failed, the file is gone, or
    /// the server removed it a day after its last read. `PrepareDownload`
    /// again tries again, under the same id.
    Failed {
        /// Said to the user as it is.
        reason: String,
        /// Why, for the app to choose what to show and offer. An older
        /// server leaves it out, and it reads as `other`.
        #[serde(default)]
        cause: DownloadFailure,
    },
    /// A state this build does not know: ask `DownloadStatus` later.
    #[serde(other)]
    Unknown,
}

/// Why a download failed (`DownloadState::Failed`), beside its reason in
/// words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadFailure {
    /// The device has no room for it: `needed_bytes` more must be free.
    /// A device's own; a server never sends it.
    NoSpace { needed_bytes: u64 },
    /// The server's conversion of it (its video, its audio, or picture
    /// subtitles read as text) failed, or stopped with the server.
    ServerStoppedConverting,
    /// The media file it is made from is gone from the server, or
    /// changed since it was prepared.
    SourceMissing,
    /// Talking to the server failed: a device's own, for an answer that
    /// broke off or made no sense, or a file that arrived damaged.
    Network,
    /// A paired server's item that is no longer available before
    /// its file was made: that server stopped sharing it, or the servers
    /// unpaired. A download made already stays `Ready`, marked
    /// [`DownloadInfo::no_longer_available`].
    NoLongerAvailable,
    /// Anything else: the reason says.
    #[default]
    Other,
    /// A cause this build does not know.
    #[serde(other)]
    Unknown,
}

/// What to offer for a download that failed, by its cause
/// ([`DownloadFailure::suggested`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum FailureRemedy {
    /// It needs `needed_bytes` more free: offer to manage storage, then
    /// try again.
    ManageStorage { needed_bytes: u64 },
    /// It may come whole another time: offer to try again.
    Retry,
    /// The same request finds the same: offer only to remove it.
    Remove,
}

impl DownloadFailure {
    /// What to offer for this cause; `None` for one that does not say
    /// (`Other`, or a cause this build does not know): whether to try
    /// again then depends on the download, as the SDK's
    /// `LocalDownload::can_retry` decides.
    pub fn suggested(&self) -> Option<FailureRemedy> {
        match self {
            Self::NoSpace { needed_bytes } => Some(FailureRemedy::ManageStorage {
                needed_bytes: *needed_bytes,
            }),
            Self::Network | Self::ServerStoppedConverting => Some(FailureRemedy::Retry),
            Self::SourceMissing | Self::NoLongerAvailable => Some(FailureRemedy::Remove),
            Self::Other | Self::Unknown => None,
        }
    }
}

/// The tracks a download's file carries, by their place in `Tracks`, in
/// the file's order after its video.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct FileTracks {
    pub audio: Vec<u32>,
    pub subtitles: Vec<u32>,
}

/// What a download's file is: for a player, and for labelling its tracks
/// offline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DownloadFile {
    pub container: Container,
    pub tracks: FileTracks,
}

/// A download, as `PrepareDownload` and `DownloadStatus` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadInfo {
    /// The download's id: the session user's, for this item, source and
    /// tracks; the same id each time they prepare the same.
    pub id: String,
    pub state: DownloadState,
    /// What the file is; `None` where the server does not know it.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub file: Option<DownloadFile>,
    /// About how many bytes the file will be, for showing before it is
    /// ready ("Waiting for Wi-Fi · 2.8 GB"): a film's or an episode's as
    /// `DownloadEstimate::size_bytes` says, a track's its file's size, or
    /// its converted rate over its length. Sent with `PrepareDownload`'s
    /// answer and with `DownloadStatus`'s; `None` when the server cannot
    /// tell. An older server leaves it out, or sends it only with
    /// `PrepareDownload`'s answer. `Ready`'s `size` is exact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size: Option<u64>,
    /// A paired server's item's download whose file was made, and
    /// that is no longer available: that server stopped sharing it, or the
    /// servers unpaired. Its state stays `Ready`, so the device keeps a
    /// file it has whole; nothing more of it is read. One not made yet is
    /// `Failed` with the cause `NoLongerAvailable` instead. Left out when
    /// false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_longer_available: bool,
}

/// Where a device got to in an item while it had no server
/// (`SyncOfflineWatch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineWatch {
    /// A film or an episode.
    pub id: MediaId,
    /// Where it stopped; `None` when only `watched` changed.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub position_ms: Option<u64>,
    /// Marked watched (`true`) or unwatched (`false`) on the device;
    /// `None` when only the position changed. With a position, the
    /// server judges watched by its own rules, and `true` makes it
    /// watched whatever they say; `false` alone starts it over.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub watched: Option<bool>,
    /// When, by the device's clock, in Unix seconds.
    pub at: i64,
}

/// What became of one [`OfflineWatch`], and of one [`OfflinePlay`] or
/// [`OfflineLike`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OfflineWatchOutcome {
    /// Written: it was newer than what the server had. A play is always
    /// written, once: sent again, it is `applied` and not counted twice.
    Applied,
    /// Not written: the server has a newer state for the item (from
    /// another device, say). Show the server's.
    Older,
    /// Not written: the item has no watch state (not a film or an
    /// episode; for a play or a like, not a track), or is not on the
    /// server any more.
    NotTracked,
    /// An outcome this build does not know.
    #[serde(other)]
    Unknown,
}

/// The most artists and playlists one `MusicDownloadChanges` asks about,
/// together.
pub const MAX_FOLLOWED: usize = 100;

/// What a device's music download follows: it keeps every track
/// of it, as it is now.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Followed {
    /// Every track of every album of the artist, those it gains later
    /// included.
    Artist { id: MediaId },
    /// The tracks of a playlist, by its id; not All.
    Playlist { id: String },
    /// The tracks of the user's Liked.
    Liked,
    /// One this build does not know.
    #[serde(other)]
    Unknown,
}

/// The tracks a followed thing holds, against the cursor asked with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FollowedTracks {
    /// The same as at the cursor: nothing to do.
    Unchanged,
    /// Every track it holds now, in its order, each once: the device
    /// fetches those it does not have, and deletes those it has that are
    /// no longer here unless another download covers them. Sent with no
    /// cursor, or when something changed since it.
    Tracks { tracks: Vec<MediaId> },
    /// Not on the server any more, or not the user's to see: the device
    /// drops the download.
    Gone,
    /// One this build does not know: ask again with no cursor.
    #[serde(other)]
    Unknown,
}

/// One followed thing's tracks (`MusicDownloadChanges`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowedChange {
    pub followed: Followed,
    pub tracks: FollowedTracks,
}

/// A track played on a device with no server (`SyncOfflinePlays`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflinePlay {
    pub track: MediaId,
    /// When the play ended, by the device's clock, in Unix seconds. With
    /// `track`, what makes the play one: sent twice, it counts once.
    pub at: i64,
    /// How much of it was played: the server judges by its rules whether
    /// it counts as a play.
    pub played_ms: u64,
    /// Where it was started ([`crate::recently_played::PlaySource`]); left
    /// out, none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::recently_played::PlaySource>,
}

/// A track liked or unliked on a device with no server
/// (`SyncOfflinePlays`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineLike {
    pub track: MediaId,
    pub liked: bool,
    /// When, by the device's clock, in Unix seconds.
    pub at: i64,
}
