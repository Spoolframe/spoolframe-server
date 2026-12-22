//! One user signed in on one server from this device. Several
//! sessions share the device's connection to that server; every call says
//! which session it is made in.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use spoolframe_protocol::{
    ArtworkRequest, ArtworkResponse, ArtworkSize, BitmapSubtitles, ChangePassword, ChosenTracks,
    ConfirmPassword, DeviceInfo, DeviceSignInRequest, Feature, FinishPasskeyRegistration,
    FinishPasskeySignIn, HomeScreen, ManifestKind, MediaRead, MediaReadResponse, PasskeyCreation,
    PasskeyInfo, PasskeyRequest, PinProof, PlaybackHandle, PlaybackPlan, PlexLink, PortableTie,
    Previews, Quality, Reply, Request, SearchRequest, SearchResults, SeenPath, Selection,
    SessionId, SessionInfo, TrackPreferencesInfo, UserSummary,
};
use spoolframe_types::{
    ArtworkId, AudioCodec, ClientCapabilities, Delivery, DisplayCapabilities, Item, ItemFilter,
    ItemFilterValues, ItemSort, Library, LibraryId, Marker, MediaId, MediaTracks, PersonId,
    SubtitleFormat, TrackPreferences,
};

use crate::client::Client;
use crate::error::SdkError;
use crate::link::ConnectionPath;
use crate::portable::PortableUserId;
use crate::storage::{Storage, StorageError, keys};

/// A session as it is stored: the token is the secret, the names are what
/// "Who's watching" shows before the server is asked. A session the
/// server ended keeps its names without a token, so its user is still
/// shown, to sign in again.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct StoredSession {
    pub token: Option<SessionId>,
    pub username: String,
    pub display_name: String,
    /// How they last signed in on this device. Absent from the store:
    /// `None`.
    #[serde(default)]
    pub method: Option<SignInMethod>,
    /// The portable identity it signed in with, whether the
    /// session is that identity's own or the account it is tied to here:
    /// what signs it in again. `None` for any other sign-in.
    #[serde(default)]
    pub portable: Option<PortableUserId>,
    /// The user is the server's admin, as the server last said
    /// ([`StoredSession::note_user`]). False for a session kept before it
    /// was.
    #[serde(default)]
    pub admin: bool,
}

impl StoredSession {
    /// A guest's profile: a portable identity's own session, which a
    /// device keeps under the identity's id (hex) and with that identity.
    /// A local account tied to an identity keeps its own username.
    pub(crate) fn is_guest(&self) -> bool {
        self.portable.is_some_and(|id| {
            self.username
                .parse::<PortableUserId>()
                .is_ok_and(|named| named == id)
        })
    }

    /// Keep what `user` says of the role, and its name: true if either
    /// changed.
    pub(crate) fn note_user(&mut self, user: &UserSummary) -> bool {
        let admin = user.role == spoolframe_types::Role::Admin;
        let changed = self.admin != admin || self.display_name != user.display_name;
        self.admin = admin;
        self.display_name = user.display_name.clone();
        changed
    }
}

/// Someone who signed in on a server from this device, as "Who's
/// watching" shows them: from what the device keeps, without asking the
/// server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedProfile {
    pub username: String,
    /// As of their last sign-in or [`crate::Client::profiles`].
    pub display_name: String,
    pub sign_in: ProfileSignIn,
    /// How their last successful sign-in on this device was made, so
    /// "Who's watching" can offer the same again once their session has
    /// ended. `None` when none is recorded for the profile.
    pub method: Option<SignInMethod>,
    /// With [`SignInMethod::Portable`], the identity to sign in again
    /// with: [`crate::Client::sign_in_portable`], no password asked.
    pub portable: Option<PortableUserId>,
    /// They are the server's admin, as the server last said: for an
    /// "Admin" label, and to offer "Turn on with <admin>'s PIN" with no
    /// admin signed in. Kept at sign-in, and again whenever this device
    /// asks the server who they are ([`crate::Client::profiles`],
    /// [`Session::whoami`]). False for a profile kept before it was.
    pub admin: bool,
}

/// How "Confirm it's you" confirms a user ([`Session::reauth_options`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reauth {
    /// With an app passkey: sign `request`, then
    /// [`Session::finish_confirm_passkey`]. A user who cancels the
    /// passkey's sheet may use their password instead.
    Passkey { request: PasskeyRequest },
    /// They have no app passkey: their password
    /// ([`Session::confirm_password`]). One with no password either gets
    /// [`SdkError::NoPassword`] there: confirm on the server's web page.
    Password,
}

/// How a profile signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum SignInMethod {
    /// [`crate::Client::sign_in`], with a password.
    Password,
    /// [`crate::Client::finish_passkey_sign_in`], with a passkey.
    Passkey,
    /// [`crate::Client::await_device_sign_in`]: approved on another device
    /// they were signed in on.
    Device,
    /// [`crate::Client::sign_in_portable`] or
    /// [`crate::Client::redeem_invite_portable`]: this device's credential
    /// for a portable identity. Signing in again asks nothing:
    /// call [`crate::Client::sign_in_portable`] with
    /// [`SavedProfile::portable`].
    Portable,
}

/// How choosing a saved profile signs them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileSignIn {
    /// A session is kept: choosing them signs in without asking. The
    /// server may still have ended it since; [`crate::Client::profiles`]
    /// asks it, and a session it ended turns into `Password`.
    Automatic,
    /// Their session ended (it expired, was revoked, or the server no
    /// longer knows it): they sign in again, with their password or a
    /// passkey. [`SavedProfile::method`] says which they used last.
    Password,
}

impl From<&StoredSession> for SavedProfile {
    fn from(stored: &StoredSession) -> Self {
        Self {
            username: stored.username.clone(),
            display_name: stored.display_name.clone(),
            sign_in: match stored.token {
                Some(_) => ProfileSignIn::Automatic,
                None => ProfileSignIn::Password,
            },
            method: stored.method,
            portable: stored.portable,
            admin: stored.admin,
        }
    }
}

pub(crate) async fn load(
    storage: &dyn Storage,
    server: &EndpointId,
) -> Result<Vec<StoredSession>, StorageError> {
    match storage.secret(&keys::sessions(&server.to_string())).await? {
        None => Ok(Vec::new()),
        Some(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| StorageError(format!("the sessions cannot be read: {e}"))),
    }
}

pub(crate) async fn save(
    storage: &dyn Storage,
    server: &EndpointId,
    sessions: &[StoredSession],
) -> Result<(), StorageError> {
    let key = keys::sessions(&server.to_string());
    if sessions.is_empty() {
        return storage.set_secret(&key, None).await;
    }
    let bytes = serde_json::to_vec(sessions).expect("sessions always serialize");
    storage.set_secret(&key, Some(bytes)).await
}

/// A page of a library.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ItemsPage {
    pub items: Vec<Item>,
    /// How many items the page's filter keeps in all, across every page
    /// (the "37" of "37 of 412"); without a filter, the library's count.
    pub total: u32,
    /// Experimental (`federation`): the items listed that are no
    /// longer available, their paired server unpaired or their library
    /// no longer shared ([`Session::recently_played`]): shown as such, and
    /// not played. Empty elsewhere.
    pub unavailable: Vec<MediaId>,
    /// A meta library's sources left out of this page because their
    /// server cannot be reached, each with its server: "Kids (Cabin) is
    /// offline. Some items are missing." Empty elsewhere.
    pub unavailable_sources: Vec<crate::types::LibrarySource>,
}

/// An item and what is under it: a show's seasons, a season's episodes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct ItemDetail {
    pub item: Item,
    pub children: Vec<Item>,
    /// The item's intro and credits, in order of start. Empty when
    /// it has none.
    pub markers: Vec<Marker>,
    /// The playlists the user sees that hold it. Empty when none.
    pub playlists: Vec<spoolframe_protocol::playlists::PlaylistRef>,
    /// Its heart: a track's `All` or `None`, an album's `All`,
    /// `Some` or `None`. `None` for anything else.
    pub liked: Option<spoolframe_protocol::playlists::Liked>,
    /// An album's tracks among `children` that are liked. Empty
    /// otherwise.
    pub liked_children: Vec<MediaId>,
    /// Experimental: where the item is from, its title's copies on
    /// other servers in Play from order, and the copy that plays. Only
    /// with [`crate::Experimental::federation`], and from a server that
    /// sends them.
    pub copies: Option<spoolframe_protocol::Copies>,
    /// A show's type, how its episodes are listed: Periodic by air date,
    /// a tab per year; Anime with a Seasons | Absolute order switch
    /// ([`crate::gate::On::episode_order`]). Only on a show, from a server
    /// with `spoolframe:meta-libraries` on; `None` reads as Regular.
    pub show_type: Option<crate::types::ShowType>,
}

/// How the server would play an item.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct Plan {
    pub plan: PlaybackPlan,
    /// The tracks the server chose, when none were asked for.
    pub chosen: Option<ChosenTracks>,
}

/// A started playback, read through [`Session::read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    pub handle: PlaybackHandle,
    pub plan: PlaybackPlan,
    /// The size of the file the handle reads; 0 for a converted playback,
    /// whose size grows as it is encoded (see [`Chunk::size`]).
    pub size: u64,
    /// The tracks the server chose, when none were asked for.
    pub chosen: Option<ChosenTracks>,
    /// The encode the reads are of: 0 at the start, one more after each
    /// [`Session::seek_playback`].
    pub epoch: u32,
    /// The item's intro and credits, as in [`ItemDetail::markers`]. Their
    /// times are the item's own, wherever the playback started.
    pub markers: Vec<Marker>,
    /// The item's running time, when the server knows it.
    pub duration: Option<Duration>,
    /// Whether the server counts this device off its LAN, as of this
    /// start or the last re-plan: `Some(true)`, it holds the play to its
    /// uplink; `Some(false)`, it does not. Show this for what the server
    /// counted: it knows `network.wan_prefixes`, and
    /// [`crate::ConnectionPath`] is only the address as this device sees
    /// it, so a WireGuard address the server lists there is
    /// [`crate::ConnectionPath::Lan`] and `Some(true)`. It is the verdict
    /// of the server this session talks to: the paired server on a direct
    /// route, the user's own on a proxied one. `None`: an older server,
    /// which does not say.
    pub wan: Option<bool>,
    /// The path that verdict was made of, as the server sees it: the LAN,
    /// a direct path or a relay, and the address or relay. For an
    /// overlay beside [`Playback::wan`]. `None`: an older server.
    pub seen_path: Option<SeenPath>,
}

/// A playback after [`Session::change_subtitle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackChange {
    pub plan: PlaybackPlan,
    /// As [`Playback::size`].
    pub size: u64,
    /// As [`Playback::epoch`]; 0 for direct play.
    pub epoch: u32,
    /// As [`Playback::wan`], as of this re-plan.
    pub wan: Option<bool>,
    /// As [`Playback::seen_path`], as of this re-plan.
    pub seen_path: Option<SeenPath>,
}

/// How to start a playback, beyond its tracks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackOptions {
    /// Where a converted playback's encode begins. Direct play
    /// reads from wherever the app likes.
    pub start: Option<Duration>,
    /// How a picked bitmap subtitle (PGS) is shown.
    pub bitmap: BitmapSubtitles,
    /// The quality the viewer chose for it.
    pub quality: PlaybackQuality,
    /// The screen this playback is for (PGPU-06): its mode, HDR formats
    /// and bit depth, within the device's capabilities. Given, it holds
    /// for the life of the playback, its re-plans and restarts too.
    /// `None`: the screen as the app says it ([`crate::Client::set_display`]),
    /// read again at each re-plan, so a mode switched since counts.
    pub display: Option<DisplayCapabilities>,
    /// How a conversion of this playback reaches the device, over the
    /// order of the device's capabilities ([`crate::Device::capabilities`]).
    /// Given, it holds for the life of the playback, its re-plans and
    /// restarts too. The device's other capabilities stay as they are, so
    /// a file it plays is still played as it is. `None`: the first way the
    /// device's capabilities list. [`Session::playback_plan_on`] has no such
    /// word on the wire: its plan is for the device's own order.
    pub delivery: Option<ConversionDelivery>,
    /// The sound this playback may carry, in place of the device's
    /// capabilities ([`crate::Device::capabilities`]): a setting for the
    /// receiver, say. Given, it holds for the life of the playback, its
    /// re-plans and restarts too, and goes with `delivery`. `None`: the
    /// device's. [`Session::playback_plan_on`] has no such word on the wire:
    /// its plan is for the device's own list.
    pub audio: Option<PlaybackAudio>,
    /// Where a track's play was started: the playlist, the album, or the
    /// queue by hand ([`crate::queue::PlayQueue::current_source`],
    /// [`crate::PlaylistCursor::source`]). The server keeps it with the
    /// play for Home's "Recently played" row
    /// ([`crate::On::recently_played_row`]); one that does not know it
    /// ignores it. `None`: no source, and the
    /// play shows its album.
    pub source: Option<crate::PlaySource>,
}

/// The sound one playback may carry. A file whose picked audio track is
/// not in `codecs`, or has more than `max_channels`, is not played as it is:
/// the planner encodes that track to what is listed, and copies the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackAudio {
    /// All the codecs it takes, in place of
    /// [`ClientCapabilities::audio`]: one the device listed and this does
    /// not is not sent, and one this adds is copied. Empty means no codec,
    /// as it does in `ClientCapabilities`, not "the device's": a file with
    /// no sound still plays, and one with sound is
    /// [`SdkError::CannotPlay`], as there is nothing to encode it to.
    pub codecs: BTreeSet<AudioCodec>,
    /// In place of [`ClientCapabilities::max_audio_channels`], which the
    /// planner holds every codec to: a receiver may take more than the
    /// device itself. `None` keeps the device's.
    pub max_channels: Option<u32>,
}

/// How a conversion reaches the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum ConversionDelivery {
    /// HLS playlists and segments.
    Hls,
    /// One stream written as it is encoded.
    Progressive,
}

/// What `StartPlayback` says the device takes, where it differs from
/// Hello's `device`: the server takes a play's capabilities whole, in
/// place of Hello's, so all of `device` goes, with `delivery` first in its
/// list and `audio` over its sound. The planner converts by the list's
/// first way it knows, and plays a file as it is while the list has
/// [`Delivery::Range`]. `None` for neither: Hello's apply.
fn play_capabilities(
    device: &ClientCapabilities,
    delivery: Option<ConversionDelivery>,
    audio: Option<PlaybackAudio>,
) -> Option<ClientCapabilities> {
    if delivery.is_none() && audio.is_none() {
        return None;
    }
    let mut caps = device.clone();
    if let Some(delivery) = delivery {
        let chosen = match delivery {
            ConversionDelivery::Hls => Delivery::Hls,
            ConversionDelivery::Progressive => Delivery::Progressive,
        };
        caps.delivery = device.deliveries();
        caps.delivery.retain(|way| *way != chosen);
        caps.delivery.insert(0, chosen);
    }
    if let Some(audio) = audio {
        caps.audio = audio.codecs;
        caps.max_audio_channels = audio.max_channels.or(caps.max_audio_channels);
    }
    Some(caps)
}

/// The quality a viewer chooses for a playback. The app's own
/// limit (`ClientCapabilities::max_bitrate`) stays a ceiling over each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum PlaybackQuality {
    /// For the link, as the SDK measures it ([`Session::link_rate`]): a
    /// slow link starts as a conversion sized to it, and a direct play
    /// that stalls on it is switched to one.
    #[default]
    Auto,
    /// At most this many bits per second, whatever the link.
    Bitrate(u64),
    /// The file as it is, whatever the link: converted only for what the
    /// device cannot play. It may buffer on a slow link.
    Original,
}

/// Part of a converted playback's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub bytes: Vec<u8>,
    /// Bytes written so far: the whole output (or segment) once
    /// `complete`.
    pub size: u64,
    /// The encode has finished it: no more bytes will come.
    pub complete: bool,
    pub epoch: u32,
}

/// A converted read's answer with its bytes still arriving: what
/// a [`Chunk`] holds, handed on piece by piece, so a player gets the first
/// bytes of a segment while the rest is on the link. The link meter is fed
/// as they arrive, as for a [`Chunk`].
#[derive(Debug)]
pub struct ChunkStream {
    /// The bytes this answer carries: all of the body.
    pub sent: u64,
    /// Bytes written so far: the whole output (or segment) once
    /// `complete`.
    pub size: u64,
    /// The encode has finished it: no more bytes will come.
    pub complete: bool,
    pub epoch: u32,
    body: ChunkBody,
    received: u64,
}

#[derive(Debug)]
enum ChunkBody {
    Arriving(crate::connection::BodyStream),
    /// A backend that reads whole hands its chunk on at once.
    Whole(Option<Vec<u8>>),
    /// A test backend's body, as its simulated link lets it through.
    #[cfg(all(test, feature = "media-readers"))]
    Pieces(Pieces),
}

#[cfg(all(test, feature = "media-readers"))]
pub(crate) struct Pieces(
    pub(crate) futures_util::stream::BoxStream<'static, Result<Vec<u8>, SdkError>>,
);

#[cfg(all(test, feature = "media-readers"))]
impl std::fmt::Debug for Pieces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pieces")
    }
}

impl ChunkStream {
    /// The next piece of the body, as much as arrived; `None` once all of
    /// it (`sent` bytes) did. An error part-way (a lost connection, a
    /// stall) ends it: read again from `offset + received()`.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, SdkError> {
        let piece = match &mut self.body {
            ChunkBody::Arriving(body) => body.next().await?,
            ChunkBody::Whole(bytes) => bytes.take().filter(|b| !b.is_empty()),
            #[cfg(all(test, feature = "media-readers"))]
            ChunkBody::Pieces(Pieces(pieces)) => {
                futures_util::StreamExt::next(pieces).await.transpose()?
            }
        };
        if let Some(piece) = &piece {
            self.received += piece.len() as u64;
        }
        Ok(piece)
    }

    /// The bytes handed on so far.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// All that is left of the body, as one [`Chunk`].
    pub async fn into_chunk(mut self) -> Result<Chunk, SdkError> {
        let mut bytes = Vec::new();
        while let Some(piece) = self.next().await? {
            bytes.extend_from_slice(&piece);
        }
        Ok(Chunk {
            bytes,
            size: self.size,
            complete: self.complete,
            epoch: self.epoch,
        })
    }
}

#[cfg(all(test, feature = "media-readers"))]
impl ChunkStream {
    /// A body of `sent` bytes arriving as `pieces` yields them.
    pub(crate) fn pieces(sent: u64, size: u64, pieces: Pieces) -> Self {
        Self {
            sent,
            size,
            complete: true,
            epoch: 0,
            body: ChunkBody::Pieces(pieces),
            received: 0,
        }
    }
}

impl ChunkStream {
    /// A direct read's bytes, read whole, handed on as one piece, of a
    /// file of `size` bytes: a caller ending at `size` reads on to there.
    pub(crate) fn whole(bytes: Vec<u8>, size: u64) -> Self {
        Self::from(Chunk {
            bytes,
            size,
            complete: true,
            epoch: 0,
        })
    }
}

impl From<Chunk> for ChunkStream {
    /// A chunk read whole, handed on as one piece.
    fn from(chunk: Chunk) -> Self {
        Self {
            sent: chunk.bytes.len() as u64,
            size: chunk.size,
            complete: chunk.complete,
            epoch: chunk.epoch,
            body: ChunkBody::Whole(Some(chunk.bytes)),
            received: 0,
        }
    }
}

/// An external subtitle, whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtitle {
    pub format: SubtitleFormat,
    pub bytes: Vec<u8>,
}

/// One chunk of a subtitle, as the server answered it.
struct SubtitleChunk {
    format: SubtitleFormat,
    bytes: Vec<u8>,
    total: u64,
    version: u64,
}

/// A subtitle as its chunks arrive: `bytes` of the `total` the
/// first chunk named, of the file with the `version` it named.
struct Chunks {
    format: SubtitleFormat,
    total: u64,
    version: u64,
    bytes: Vec<u8>,
}

impl Chunks {
    fn complete(&self) -> bool {
        self.bytes.len() as u64 == self.total
    }

    /// Join the next chunk, as the server answered it. The read fails
    /// when the chunk is not the next part of the same file: joined, it
    /// would be a wrong file that looks whole, or a read that never ends.
    fn add(&mut self, chunk: SubtitleChunk) -> Result<(), SdkError> {
        if chunk.format != self.format || chunk.total != self.total || chunk.version != self.version
        {
            return Err(SdkError::Protocol(format!(
                "the subtitle changed while it was read: {:?} of {} bytes (version {:x}), then {:?} of {} (version {:x})",
                self.format, self.total, self.version, chunk.format, chunk.total, chunk.version
            )));
        }
        let have = self.bytes.len() as u64;
        if chunk.bytes.is_empty() && have < self.total {
            return Err(SdkError::Protocol(format!(
                "no bytes of the subtitle at {have} of {}",
                self.total
            )));
        }
        let now = have + chunk.bytes.len() as u64;
        if now > self.total {
            return Err(SdkError::Protocol(format!(
                "{now} bytes of a subtitle of {}",
                self.total
            )));
        }
        self.bytes.extend(chunk.bytes);
        Ok(())
    }
}

/// Where a subtitle's chunks come from: a playback on the server, or a
/// stand-in for one in the tests.
trait SubtitleChunks {
    /// The chunk at `offset`. With `version`, only of the file an earlier
    /// chunk came from; [`SdkError::SubtitleChanged`] if it is another.
    async fn chunk(&self, offset: u64, version: Option<u64>) -> Result<SubtitleChunk, SdkError>;
}

/// The subtitle chunk `reply` holds.
fn chunk_of(reply: Reply) -> Result<SubtitleChunk, SdkError> {
    match reply {
        Reply::SubtitleChunk {
            format,
            bytes,
            total,
            version,
        } => Ok(SubtitleChunk {
            format,
            bytes,
            total,
            version,
        }),
        other => Err(unexpected(other)),
    }
}

/// A subtitle read whole from `source`.
///
/// The server answers `SubtitleChanged` when the file is no longer the
/// one the first chunk came from. The chunks read so far are then of a
/// file that is gone, and the read starts again from 0, once: a file that
/// changes during two reads is still being written, and the caller reads
/// it again later.
async fn read_whole(source: &impl SubtitleChunks) -> Result<Subtitle, SdkError> {
    match read_once(source).await {
        Err(SdkError::SubtitleChanged) => read_once(source).await,
        read => read,
    }
}

/// The chunks from 0 until the total the first one named, joined.
async fn read_once(source: &impl SubtitleChunks) -> Result<Subtitle, SdkError> {
    let first = source.chunk(0, None).await?;
    let mut chunks = Chunks {
        format: first.format,
        total: first.total,
        version: first.version,
        bytes: Vec::new(),
    };
    chunks.add(first)?;
    while !chunks.complete() {
        let offset = chunks.bytes.len() as u64;
        chunks.add(source.chunk(offset, Some(chunks.version)).await?)?;
    }
    Ok(Subtitle {
        format: chunks.format,
        bytes: chunks.bytes,
    })
}

/// The selected external subtitle of a playback on the server.
struct PlaybackSubtitle<'a> {
    session: &'a Session,
    handle: &'a PlaybackHandle,
}

impl SubtitleChunks for PlaybackSubtitle<'_> {
    async fn chunk(&self, offset: u64, version: Option<u64>) -> Result<SubtitleChunk, SdkError> {
        let request = Request::ReadSubtitle {
            handle: self.handle.clone(),
            offset,
            version,
        };
        chunk_of(self.session.call(request).await?)
    }
}

/// A film's or an episode's subtitle as WebVTT, outside a playback
/// (`ReadTrackSubtitle`, feature `spoolframe:download-addons`).
struct TrackSubtitle<'a> {
    session: &'a Session,
    id: &'a MediaId,
    subtitle: u32,
}

impl SubtitleChunks for TrackSubtitle<'_> {
    async fn chunk(&self, offset: u64, version: Option<u64>) -> Result<SubtitleChunk, SdkError> {
        let request = Request::ReadTrackSubtitle {
            id: self.id.clone(),
            subtitle: self.subtitle,
            offset,
            version,
        };
        chunk_of(self.session.call(request).await?)
    }
}

/// One of the user's devices as [`Session::forget_device`] and
/// [`Session::set_pin_required`] name it: its key, or text an app passed
/// (from Kotlin or Swift). Text is sent as it is, and the server answers
/// it as it did before the SDK took a typed key: after its own checks (a
/// recent sign-in, this device), as a device the user does not have. An
/// `&EndpointKey` converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRef<'a> {
    Key(&'a spoolframe_protocol::EndpointKey),
    /// Text as an app gave it.
    Text(&'a str),
}

impl<'a> From<&'a spoolframe_protocol::EndpointKey> for DeviceRef<'a> {
    fn from(key: &'a spoolframe_protocol::EndpointKey) -> Self {
        Self::Key(key)
    }
}

impl DeviceRef<'_> {
    /// As the request carries it.
    fn wire(self) -> String {
        match self {
            Self::Key(key) => key.to_string(),
            Self::Text(text) => text.to_owned(),
        }
    }
}

impl Session {
    /// Subtitle `subtitle` of `id` read whole as `ReadTrackSubtitle`
    /// answers it, once: [`SdkError::SubtitleNotReady`] while the server
    /// reads pictures as text. The gate's call waits that out.
    pub(crate) async fn track_subtitle(
        &self,
        id: &MediaId,
        subtitle: u32,
    ) -> Result<Subtitle, SdkError> {
        read_whole(&TrackSubtitle {
            session: self,
            id,
            subtitle,
        })
        .await
    }
}

/// One signed-in user on one server. Cheap to clone.
#[derive(Clone)]
pub struct Session {
    pub(crate) client: Client,
    pub(crate) server: EndpointId,
    pub(crate) token: SessionId,
    pub(crate) user: UserSummary,
    /// Whether `WhoAmI` said the user may leave the server, when this
    /// session was made.
    pub(crate) can_leave: bool,
    /// Whether the server trusted this device for the user when the
    /// session was made; `None` for a session found again rather
    /// than made ([`crate::Client::profiles`]).
    pub(crate) remembered: Option<bool>,
    /// Signed in with a one-time password an admin reset to: the session
    /// may only change the password or sign out until it does. Shared by
    /// every clone, so a change made through one is seen by all.
    pub(crate) password_change_required: Arc<AtomicBool>,
}

/// A [`Session`] without its client, for what the client itself keeps
/// (the download manager's sessions): a session holds the client,
/// so the client holding sessions would never be dropped.
#[derive(Clone)]
pub(crate) struct SessionParts {
    server: EndpointId,
    token: SessionId,
    pub(crate) user: UserSummary,
    can_leave: bool,
}

impl SessionParts {
    /// The session again, on `client`.
    pub(crate) fn attach(self, client: Client) -> Session {
        Session {
            client,
            server: self.server,
            token: self.token,
            user: self.user,
            can_leave: self.can_leave,
            remembered: None,
            password_change_required: Arc::default(),
        }
    }
}

/// A [`Session`] that does not keep its client open: what a catalog
/// cache entry reads itself again with. The cache is the client's, so
/// a whole session there would keep the client from ever being dropped.
#[derive(Clone)]
pub(crate) struct WeakSession {
    client: crate::WeakClient,
    parts: SessionParts,
    remembered: Option<bool>,
    password_change_required: Arc<AtomicBool>,
}

impl WeakSession {
    pub(crate) fn of(session: &Session) -> Self {
        Self {
            client: session.client.downgrade(),
            parts: session.parts(),
            remembered: session.remembered,
            password_change_required: session.password_change_required.clone(),
        }
    }

    /// The session, while any clone of its client is held, with its
    /// user's newest token here: the one it was made with may have been
    /// replaced by a resume or a sign-in since, and revoked.
    pub(crate) fn upgrade(&self) -> Option<Session> {
        let mut session = self.parts.clone().attach(self.client.upgrade()?);
        let newest = session
            .client
            .inner
            .newest_tokens
            .lock()
            .get(&(session.server, session.user.user_id.to_string()))
            .cloned();
        if let Some(token) = newest {
            session.token = token;
        }
        session.remembered = self.remembered;
        session.password_change_required = self.password_change_required.clone();
        Some(session)
    }
}

impl Session {
    pub(crate) fn parts(&self) -> SessionParts {
        SessionParts {
            server: self.server,
            token: self.token.clone(),
            user: self.user.clone(),
            can_leave: self.can_leave,
        }
    }
}

/// A profile explicitly selected by the application. All session operations
/// remain available; choosing another profile relocks this one's PIN.
#[derive(Debug, Clone)]
pub struct ActiveProfile(pub(crate) Session);

impl std::ops::Deref for ActiveProfile {
    type Target = Session;
    fn deref(&self) -> &Session {
        &self.0
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("server", &self.server)
            .field("user", &self.user.username)
            .finish_non_exhaustive()
    }
}

/// The reply was not the one the request has. Named by its variant, for
/// an error that is logged: never its fields, which can carry a sign-in
/// code or a token (`DeviceSignInStarted`, `LoggedIn`).
pub(crate) fn unexpected(reply: Reply) -> SdkError {
    SdkError::Protocol(format!("unexpected reply {}", reply.name()))
}

/// The revision a media read's `RevisionConflict` says the playback is at.
fn media_conflict(response: &MediaReadResponse) -> Option<u64> {
    match response {
        MediaReadResponse::Err(spoolframe_protocol::Error::RevisionConflict { revision }) => {
            Some(*revision)
        }
        _ => None,
    }
}

/// A re-plan's answer: the new plan, or the reply that is not one.
fn playback_changed(reply: Reply) -> Result<PlaybackChange, SdkError> {
    match reply {
        Reply::PlaybackChanged {
            plan,
            size,
            epoch,
            wan,
            seen_path,
        } => Ok(PlaybackChange {
            plan,
            size,
            epoch,
            wan,
            seen_path,
        }),
        other => Err(unexpected(other)),
    }
}

/// A `ChangeAudio` the server named the feature for but did not know:
/// the playback is relayed from a paired server older than 0.20, which
/// refuses it as a request it does not know. Told as the feature being
/// off, so the app starts again with the track, as it does on such a
/// server itself.
fn audio_change_refused(error: SdkError) -> SdkError {
    match error {
        SdkError::NotOnServer { .. } => SdkError::FeatureOff {
            feature: Feature::ChangeAudio,
        },
        other => other,
    }
}

impl Session {
    /// The server's key.
    pub fn server(&self) -> spoolframe_protocol::EndpointKey {
        crate::client::endpoint_key(&self.server)
    }

    /// The server's key, as the endpoint id it is: [`Session::server`]
    /// without the hex string.
    pub fn server_id(&self) -> EndpointId {
        self.server
    }

    /// Where a browser reaches the server's web UI (its `admin.public_url`),
    /// as the Hello of the connection this session is on said: for links
    /// into it, such as `<web_url>/profile` to link a Plex account.
    /// `None` when the server has no public URL. Read it when the link is
    /// shown, not once: a reconnect may bring a new one.
    pub fn web_url(&self) -> Option<String> {
        self.client.server_info(self.server)?.web_url
    }

    /// The experimental features the server turned on for this device,
    /// as the Hello of the connection this session is on said:
    /// those [`crate::ClientOptions::experimental`] asked for that the
    /// server knows and has on. None before a connection, or from a server
    /// that knows none. Read it when it matters: a reconnect may change it.
    pub fn experimental(&self) -> crate::Experimental {
        self.client
            .server_info(self.server)
            .map(|info| crate::Experimental::of(&info.experimental))
            .unwrap_or_default()
    }

    /// Whether regular feature `feature` is on for the connection this
    /// session is on: this device named it
    /// ([`crate::ClientOptions::features`]) and the server has it. False
    /// before a connection. Read it when it matters: a reconnect may change
    /// it.
    pub fn has_feature(&self, feature: Feature) -> bool {
        self.client
            .server_info(self.server)
            .is_some_and(|info| info.features.contains(feature))
    }

    /// Experimental (`http-playback`): where a player with no Iroh
    /// (an AirPlay receiver) fetches playback `handle` over plain HTTP from
    /// the server's own port, or why not. Without the feature turned on
    /// ([`Session::experimental`]) it is [`HttpPlaybackRefusal::Off`] and
    /// the server is not asked. Asked again for the same playback, the
    /// same URL while it lives.
    ///
    /// [`HttpPlaybackRefusal::Off`]: crate::HttpPlaybackRefusal::Off
    pub async fn http_playback_url(
        &self,
        handle: &PlaybackHandle,
    ) -> Result<crate::HttpPlayback, SdkError> {
        use crate::{HttpPlayback, HttpPlaybackRefusal};
        if !self.experimental().http_playback {
            return Ok(HttpPlayback::Refused(HttpPlaybackRefusal::Off));
        }
        let request = Request::HttpPlaybackUrl {
            handle: handle.clone(),
        };
        match self.call(request).await? {
            Reply::HttpPlaybackUrl { url } => Ok(HttpPlayback::Url(url)),
            Reply::HttpPlaybackRefused { reason } => Ok(HttpPlayback::Refused(reason)),
            other => Err(unexpected(other)),
        }
    }

    /// How this device reaches the server now, for a player's
    /// diagnostics. Asks nothing and never dials: without a connection it
    /// is [`ConnectionPath::Unknown`].
    pub fn connection_path(&self) -> ConnectionPath {
        self.client.path_of(self.server)
    }

    /// How fast the link to the server carried direct play lately, in bits
    /// per second: over the last few seconds of fetching, or the
    /// last such reading if it is no more than ten minutes old. `None`
    /// until enough was read directly to tell.
    pub fn link_rate(&self) -> Option<u64> {
        self.client
            .link(self.server)
            .meter()
            .recent(std::time::Instant::now())
            .map(|bytes| (bytes * 8.0) as u64)
    }

    /// Who this session is, as of sign-in or the last [`Session::whoami`].
    pub fn user(&self) -> &UserSummary {
        &self.user
    }

    /// Whether this device was trusted for the user once the sign-in that
    /// made this session was done: for "Approved and remembered" or
    /// "Approved, not remembered" after a device sign-in, where the
    /// approver decides. `None` for a session found again by
    /// [`crate::Client::profiles`]; ask [`crate::Client::trusted_profiles`]
    /// or [`Session::devices`] then.
    pub fn remembered(&self) -> Option<bool> {
        self.remembered
    }

    /// One request in this session. A session the server no longer knows
    /// is forgotten here, and the caller gets [`SdkError::SignInRequired`].
    // Not an `async fn` of its own: every request of the SDK goes through
    // here, and one more future around each made the deepest chains (a
    // catalog view's) overflow the query depth of rustc 1.98 and 1.99.
    pub(crate) fn call(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<Reply, SdkError>> + Send + '_ {
        self.call_aged(request, None)
    }

    /// [`Session::call`] of a `SavePosition` for `aged`: its `ago_ms` is
    /// that place's age as the request goes out
    /// ([`crate::Client::respond_aged`]).
    pub(crate) async fn call_aged(
        &self,
        request: Request,
        aged: Option<crate::Place>,
    ) -> Result<Reply, SdkError> {
        // A change clears what it touches before it is sent (a read
        // meanwhile asks the server) and after, whatever the answer: one
        // that timed out may still have been made.
        let clear = self.catalog().and(crate::catalog_cache::clears(&request));
        if let Some(clear) = &clear {
            self.clear_catalog(clear);
        }
        let answer = self.call_uncached(request, aged).await;
        if let Some(clear) = &clear {
            self.clear_catalog(clear);
        }
        answer
    }

    async fn call_uncached(
        &self,
        request: Request,
        aged: Option<crate::Place>,
    ) -> Result<Reply, SdkError> {
        if matches!(
            request,
            Request::ReadSubtitle { .. } | Request::ReadSubtitleSegment { .. }
        ) {
            return self.subtitle_resource(request).await;
        }
        let answer = self
            .client
            .respond_aged(self.server, Some(&self.token), request, aged)
            .await
            .inspect_err(|e| {
                if *e == SdkError::SignInRequired {
                    self.tell_profile(crate::ProfileChange::SessionEnded {
                        user: spoolframe_protocol::UserId::from(self.user.user_id.to_string()),
                        reason: crate::SessionEndReason::SignedOut,
                    });
                }
            })?;
        match answer {
            spoolframe_protocol::Response::Ok(reply) => Ok(reply),
            spoolframe_protocol::Response::Err(e) => Err(self.failed(e).await),
        }
    }

    async fn subtitle_resource(&self, request: Request) -> Result<Reply, SdkError> {
        use spoolframe_protocol::resource::{ResourceMetadata, ResourceRequest, ResourceResponse};
        let handle = match &request {
            Request::ReadSubtitle { handle, .. } | Request::ReadSubtitleSegment { handle, .. } => {
                handle
            }
            _ => unreachable!(),
        };
        let chunk = matches!(request, Request::ReadSubtitle { .. });
        let at = |revision| match &request {
            Request::ReadSubtitle {
                handle,
                offset,
                version,
            } => ResourceRequest::Subtitle {
                session: self.token.clone(),
                handle: handle.clone(),
                revision,
                offset: *offset,
                version: *version,
            },
            Request::ReadSubtitleSegment { handle, n } => ResourceRequest::SubtitleSegment {
                session: self.token.clone(),
                handle: handle.clone(),
                revision,
                segment: *n,
            },
            _ => unreachable!(),
        };
        let timeouts = self.client.inner.timeouts;
        let maximum = if chunk {
            spoolframe_protocol::SUBTITLE_CHUNK
        } else {
            spoolframe_protocol::MAX_READ
        };
        let (revision, (reply, bytes)) = self
            .at_revision(
                handle,
                |revision| {
                    let request = at(revision);
                    async move {
                        let answer = self
                            .client
                            .on_connection(self.server, Some(&self.token), true, |conn| {
                                let request = &request;
                                async move {
                                    conn.resource(
                                        request,
                                        maximum,
                                        timeouts.of_read(),
                                        timeouts.request,
                                    )
                                    .await
                                }
                            })
                            .await?;
                        Ok((revision, answer))
                    }
                },
                |(_, (reply, _))| match reply {
                    ResourceResponse::Error {
                        error: spoolframe_protocol::Error::RevisionConflict { revision },
                    } => Some(*revision),
                    _ => None,
                },
            )
            .await?;
        match reply {
            ResourceResponse::Ready {
                metadata:
                    ResourceMetadata::Subtitle {
                        format,
                        total,
                        version,
                        revision: actual,
                    },
                ..
            } if revision == actual => Ok(if chunk {
                Reply::SubtitleChunk {
                    format,
                    bytes,
                    total,
                    version,
                }
            } else {
                Reply::Subtitle { format, bytes }
            }),
            ResourceResponse::Error { error } => Err(self.failed(error).await),
            _ => Err(SdkError::Protocol(
                "subtitle returned another resource kind or revision".into(),
            )),
        }
    }

    pub(crate) async fn failed(&self, error: spoolframe_protocol::Error) -> SdkError {
        let error = SdkError::from_server(error);
        let user = self.user.user_id.clone();
        match error {
            SdkError::SignInRequired => {
                if let Err(e) = self.client.end_session(self.server, &self.token).await {
                    return e;
                }
                self.tell_profile(crate::ProfileChange::SessionEnded {
                    user,
                    reason: crate::SessionEndReason::Ended,
                });
            }
            SdkError::PasswordChangeRequired => {
                self.tell_profile(crate::ProfileChange::PasswordChangeRequired { user });
            }
            _ => {}
        }
        error
    }

    /// Pass a change to this session's profile on; nobody listening is
    /// fine.
    fn tell_profile(&self, change: crate::ProfileChange) {
        let _ = self.client.inner.profile_events.send(crate::ProfileEvent {
            server: crate::client::endpoint_key(&self.server),
            change,
        });
    }

    /// Ask the server who this session is.
    pub async fn whoami(&self) -> Result<UserSummary, SdkError> {
        match self.call(Request::WhoAmI).await? {
            Reply::WhoAmI(spoolframe_protocol::WhoAmIReply { user, .. }) => {
                self.client.note_user(self.server, &user).await;
                Ok(user)
            }
            other => Err(unexpected(other)),
        }
    }

    /// End this session on the server and forget it here, profile and
    /// all: signing out is leaving "Who's watching".
    pub async fn sign_out(&self) -> Result<(), SdkError> {
        match self.call(Request::Logout).await {
            Ok(Reply::LoggedOut) | Err(SdkError::SignInRequired) => {}
            Ok(other) => return Err(unexpected(other)),
            Err(e) => return Err(e),
        }
        self.client
            .drop_session(self.server, &self.user.username, &self.token)
            .await
    }

    /// Sign out a session kept but not wanted (a device sign-in given up
    /// as it was kept): ended on the server if it can be reached, and
    /// forgotten here either way.
    pub(crate) async fn discard(self) {
        let Err(e) = self.sign_out().await else {
            return;
        };
        tracing::info!(error = %e, "a session not wanted was not ended on the server; forgotten here");
        if let Err(e) = self
            .client
            .drop_session(self.server, &self.user.username, &self.token)
            .await
        {
            tracing::warn!(error = %e, "a session not wanted could not be forgotten here");
        }
    }

    /// This user's live sessions on every device.
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, SdkError> {
        match self.call(Request::ListSessions).await? {
            Reply::Sessions { sessions } => Ok(sessions),
            other => Err(unexpected(other)),
        }
    }

    /// The catalog cache, when the client keeps one.
    fn catalog(&self) -> Option<Arc<crate::catalog_cache::CatalogCache>> {
        self.client.inner.catalog.clone()
    }

    /// A newer session of this user on this server was made here since.
    fn replaced(&self) -> bool {
        self.client
            .inner
            .newest_tokens
            .lock()
            .get(&(self.server, self.user.user_id.to_string()))
            .is_some_and(|newest| *newest != self.token)
    }

    /// This session's kept reads: its own, not its user's other
    /// sessions'.
    fn catalog_scope(&self) -> crate::catalog_cache::Scope {
        let digest = blake3::hash(self.token.expose().as_bytes());
        let (session, _) = digest
            .as_bytes()
            .split_first_chunk::<8>()
            .expect("32 bytes");
        crate::catalog_cache::Scope {
            server: self.server.to_string(),
            user: self.user.user_id.to_string(),
            session: u64::from_le_bytes(*session),
        }
    }

    /// Forget what `clear` covers of what this session's user read here,
    /// in every session of theirs: a change is the user's.
    pub(crate) fn clear_catalog(&self, clear: &crate::catalog_cache::Clear) {
        if let Some(catalog) = self.catalog() {
            catalog.clear_user(&self.server.to_string(), self.user.user_id.as_str(), clear);
        }
    }

    /// Forget this session's kept catalog reads
    /// ([`crate::ClientOptions::catalog_cache`]): the next reads ask the
    /// server. For a pull to refresh.
    pub fn forget_catalog(&self) {
        self.clear_catalog(&crate::catalog_cache::Clear::Everything);
    }

    /// This session's kept catalog reads whose re-read came back
    /// different ([`crate::ClientOptions::catalog_cache`]): the screen
    /// showing one reads it again. Nothing comes with the cache off.
    pub fn catalog_changes(&self) -> crate::CatalogChanges {
        crate::CatalogChanges::of(self.catalog_scope(), self.catalog().as_ref())
    }

    /// `read` from the catalog cache, else `fetch`ed; with no cache,
    /// always `fetch`ed.
    /// Its span, `sdk.catalog_read`, says how the catalog cache answered:
    /// `fresh`, `stale` (answered, and read again behind), `miss`,
    /// `disabled` (no cache: [`crate::ClientOptions::catalog_cache`]), or
    /// `replaced` (a newer session of the user was made here: read past
    /// the cache with this one's token).
    /// On a miss, `flight` says whether this read began the fetch
    /// (`leader`), joined one in flight (`joined`), or fetched on its own
    /// past the limit of reads in flight (`bypass`).
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.catalog_read",
        skip_all,
        fields(cache = tracing::field::Empty, flight = tracing::field::Empty)
    )]
    pub(crate) async fn cached<T: 'static, F, Fut>(
        &self,
        read: crate::CatalogKey,
        fetch: F,
        wrap: fn(T) -> crate::catalog_cache::Value,
        unwrap: fn(crate::catalog_cache::Value) -> Option<T>,
    ) -> Result<T, SdkError>
    where
        // `Fn`: a read whose scope was cleared while it was in flight
        // fetches again; kept with the entry, to read it again when the
        // server says it changed.
        F: Fn(Session) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<T, SdkError>> + Send + 'static,
    {
        let Some(catalog) = self.catalog() else {
            tracing::Span::current().record("cache", "disabled");
            return fetch(self.clone()).await;
        };
        // A session its user replaced here (signed in again, resumed) is
        // neither answered from nor joined to what the newer one reads:
        // it may have been revoked, which only its own token's read finds.
        if self.replaced() {
            tracing::Span::current().record("cache", "replaced");
            return fetch(self.clone()).await;
        }
        let fetch = Arc::new(fetch);
        // What this caller reads now is read with its own token: a
        // session revoked, its user signed in again here since, is not
        // answered with the newer session's authority (review of PR #87).
        let now = {
            let (fetch, caller) = (fetch.clone(), self.clone());
            move || {
                let fetching = fetch(caller.clone());
                async move { fetching.await.map(wrap) }
            }
        };
        // Weak: the re-read is kept with the entry, in the client's
        // cache, and reads with the user's newest token.
        let session = WeakSession::of(self);
        let again = move || {
            let fetching = session.upgrade().map(&*fetch);
            async move {
                match fetching {
                    Some(fetching) => fetching.await.map(wrap),
                    None => Err(SdkError::Unavailable("the client is closed".into())),
                }
            }
        };
        let value = catalog
            .read_as(&self.catalog_scope(), read, now, again)
            .await?;
        unwrap(value).ok_or_else(|| SdkError::Protocol("the catalog kept another kind".into()))
    }

    pub async fn home(&self) -> Result<HomeScreen, SdkError> {
        use crate::catalog_cache::Value;
        self.cached(
            crate::CatalogKey::Home,
            |s| async move { s.home_fresh().await },
            |home| Value::Home(Box::new(home)),
            |value| match value {
                Value::Home(home) => Some(*home),
                _ => None,
            },
        )
        .await
    }

    async fn home_fresh(&self) -> Result<HomeScreen, SdkError> {
        match self.call(Request::Home).await? {
            Reply::Home(home) => Ok(home),
            other => Err(unexpected(other)),
        }
    }

    pub async fn libraries(&self) -> Result<Vec<Library>, SdkError> {
        use crate::catalog_cache::Value;
        self.cached(
            crate::CatalogKey::Libraries,
            |s| async move { s.libraries_fresh().await },
            Value::Libraries,
            |value| match value {
                Value::Libraries(libraries) => Some(libraries),
                _ => None,
            },
        )
        .await
    }

    async fn libraries_fresh(&self) -> Result<Vec<Library>, SdkError> {
        match self.call(Request::Libraries).await? {
            Reply::Libraries { libraries } => Ok(libraries),
            other => Err(unexpected(other)),
        }
    }

    /// `limit` top-level items of `library`, from `offset`.
    pub async fn items(
        &self,
        library: &LibraryId,
        offset: u32,
        limit: u32,
    ) -> Result<ItemsPage, SdkError> {
        self.items_sorted(library, offset, limit, None, None).await
    }

    /// [`Session::items`] in `sort`'s order (title A to Z when `None`),
    /// only those `filter` keeps; `total` counts those. A key or filter
    /// part the library does not list in [`Session::item_filter_values`]
    /// is [`SdkError::InvalidInput`]. With neither, the library's plain
    /// listing, as [`Session::items`].
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.items",
        skip_all,
        fields(
            offset,
            limit,
            sorted = sort.is_some(),
            filtered = filter.as_ref().is_some_and(|f| !f.is_empty()),
            returned = tracing::field::Empty,
            total = tracing::field::Empty,
        )
    )]
    pub async fn items_sorted(
        &self,
        library: &LibraryId,
        offset: u32,
        limit: u32,
        sort: Option<ItemSort>,
        filter: Option<ItemFilter>,
    ) -> Result<ItemsPage, SdkError> {
        use crate::catalog_cache::Value;
        // An empty filter keeps everything: the plain listing.
        let filter = filter.filter(|f| !f.is_empty());
        let page = match crate::CatalogKey::items(
            library,
            offset,
            limit,
            sort.as_ref(),
            filter.as_ref(),
        ) {
            Some(read) => {
                let library = library.clone();
                self.cached(
                    read,
                    move |s| {
                        let (library, filter) = (library.clone(), filter.clone());
                        async move { s.items_fresh(&library, offset, limit, sort, filter).await }
                    },
                    Value::Items,
                    |value| match value {
                        Value::Items(page) => Some(page),
                        _ => None,
                    },
                )
                .await?
            }
            // No key to keep it under: asked, never kept.
            None => {
                self.items_fresh(library, offset, limit, sort, filter)
                    .await?
            }
        };
        let span = tracing::Span::current();
        span.record("returned", page.items.len());
        span.record("total", page.total);
        Ok(page)
    }

    async fn items_fresh(
        &self,
        library: &LibraryId,
        offset: u32,
        limit: u32,
        sort: Option<ItemSort>,
        filter: Option<ItemFilter>,
    ) -> Result<ItemsPage, SdkError> {
        let request = Request::Items {
            library: library.clone(),
            offset,
            limit,
            sort,
            filter,
        };
        match self.call(request).await? {
            Reply::Items {
                items,
                total,
                unavailable_sources,
                ..
            } => Ok(ItemsPage {
                items,
                total,
                unavailable: Vec::new(),
                unavailable_sources,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// What `library` can be sorted and filtered by, and the values its
    /// items have: what an app builds its controls from. Only what this
    /// build can name ([`ItemFilterValues::known`]): a newer server's
    /// sort key, filter part, resolution or range is left out.
    pub async fn item_filter_values(
        &self,
        library: &LibraryId,
    ) -> Result<ItemFilterValues, SdkError> {
        self.item_filter_values_in(library, None).await
    }

    /// [`Session::item_filter_values`] of a meta library in `scope`: the
    /// values of the sources it takes in, paired servers' among them in
    /// Federated and All. `None` is Home.
    /// Kept by the catalog cache ([`crate::CatalogKey::FilterValues`]),
    /// per library and scope as given.
    #[tracing::instrument(
        target = "spoolframe_perf",
        level = "trace",
        name = "sdk.filter_values",
        skip_all,
        fields(scoped = scope.is_some())
    )]
    pub async fn item_filter_values_in(
        &self,
        library: &LibraryId,
        scope: Option<crate::types::MetaScope>,
    ) -> Result<ItemFilterValues, SdkError> {
        use crate::catalog_cache::Value;
        let read = crate::CatalogKey::FilterValues {
            library: library.clone(),
            scope,
        };
        let library = library.clone();
        self.cached(
            read,
            move |s| {
                let library = library.clone();
                async move { s.item_filter_values_fresh(&library, scope).await }
            },
            |values| Value::FilterValues(Box::new(values)),
            |value| match value {
                Value::FilterValues(values) => Some(*values),
                _ => None,
            },
        )
        .await
    }

    async fn item_filter_values_fresh(
        &self,
        library: &LibraryId,
        scope: Option<crate::types::MetaScope>,
    ) -> Result<ItemFilterValues, SdkError> {
        let request = Request::ItemFilterValues {
            library: library.clone(),
            scope,
        };
        match self.call(request).await? {
            Reply::ItemFilterValues { values } => Ok(values.known()),
            other => Err(unexpected(other)),
        }
    }

    pub async fn item(&self, id: &MediaId) -> Result<ItemDetail, SdkError> {
        let writer = self.offline_writer();
        let detail = self.item_cached(id).await?;
        // A track's heart, kept for offline.
        if let (Item::Track(_), Some(liked)) = (&detail.item, detail.liked) {
            let liked = match liked {
                spoolframe_protocol::playlists::Liked::All => Some(true),
                spoolframe_protocol::playlists::Liked::None => Some(false),
                _ => None,
            };
            if let Some(liked) = liked {
                self.client
                    .inner
                    .downloads
                    .learn_hearts(&writer, [(id.clone(), liked)]);
            }
        }
        Ok(detail)
    }

    /// The writer of what this session's reads keep for offline, taken
    /// before the server is asked
    /// ([`crate::downloads::playlist_cache::Writer`]).
    pub(crate) fn offline_writer(&self) -> crate::downloads::playlist_cache::Writer {
        self.client
            .inner
            .downloads
            .writer(self.server, &self.user.user_id, &self.user.username)
    }

    async fn item_cached(&self, id: &MediaId) -> Result<ItemDetail, SdkError> {
        use crate::catalog_cache::Value;
        let asked = id.clone();
        self.cached(
            crate::CatalogKey::Item(id.clone()),
            move |s| {
                let asked = asked.clone();
                async move { s.item_fresh(&asked).await }
            },
            |detail| Value::Item(Box::new(detail)),
            |value| match value {
                Value::Item(detail) => Some(*detail),
                _ => None,
            },
        )
        .await
    }

    /// [`Session::item`] from the server, never the catalog cache.
    pub(crate) async fn item_fresh(&self, id: &MediaId) -> Result<ItemDetail, SdkError> {
        match self.call(Request::Item { id: id.clone() }).await? {
            Reply::Item {
                item,
                children,
                markers,
                playlists,
                liked,
                liked_children,
                copies,
                show_type,
            } => Ok(ItemDetail {
                item,
                children,
                markers: markers.into_vec(),
                playlists,
                liked,
                liked_children,
                copies,
                show_type,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// A scoped, grouped search: the top match and a group per
    /// kind, or, with `request.kind`, one kind's page for "See all". With
    /// [`crate::Experimental::federation`] the server answers with hits
    /// ([`Session::search_hits`]); this gives their items.
    pub async fn search(&self, request: SearchRequest) -> Result<SearchResults, SdkError> {
        match self.call(Request::Search(request)).await? {
            Reply::Search(results) => Ok(results),
            Reply::SearchHits(hits) => Ok(hits.map(|hit| hit.item)),
            other => Err(unexpected(other)),
        }
    }

    /// One page of the items a person found by [`Self::search`] is in.
    pub async fn person_items(
        &self,
        person: &PersonId,
        offset: u32,
        limit: u32,
    ) -> Result<ItemsPage, SdkError> {
        let request = Request::PersonItems {
            person: person.clone(),
            offset,
            limit,
        };
        match self.call(request).await? {
            Reply::Items { items, total, .. } => Ok(ItemsPage {
                items,
                total,
                unavailable: Vec::new(),
                unavailable_sources: Vec::new(),
            }),
            other => Err(unexpected(other)),
        }
    }

    /// The audio and subtitle tracks of a movie or episode.
    pub async fn tracks(&self, id: &MediaId) -> Result<MediaTracks, SdkError> {
        match self.call(Request::Tracks { id: id.clone() }).await? {
            Reply::Tracks(tracks) => Ok(tracks),
            other => Err(unexpected(other)),
        }
    }

    /// How the server would play `id` on this device with `selection`;
    /// with `None`, the server chooses the tracks from the user's
    /// preferences and says which in [`Plan::chosen`].
    pub async fn playback_plan(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
    ) -> Result<Plan, SdkError> {
        self.playback_plan_with(id, selection, BitmapSubtitles::Auto)
            .await
    }

    /// [`Session::playback_plan`], showing a picked bitmap subtitle as
    /// `bitmap` says.
    pub async fn playback_plan_with(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
        bitmap: BitmapSubtitles,
    ) -> Result<Plan, SdkError> {
        self.playback_plan_on(id, selection, bitmap, None).await
    }

    /// [`Session::playback_plan_with`] for a screen showing `display`
    /// (PGPU-06), as [`PlaybackOptions::display`] would start it.
    pub async fn playback_plan_on(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
        bitmap: BitmapSubtitles,
        display: Option<DisplayCapabilities>,
    ) -> Result<Plan, SdkError> {
        let request = Request::PlaybackPlan {
            id: id.clone(),
            selection,
            bitmap,
            display: display.or_else(|| self.client.display()),
        };
        match self.call(request).await? {
            Reply::PlaybackPlan { plan, chosen } => Ok(Plan { plan, chosen }),
            other => Err(unexpected(other)),
        }
    }

    /// Start playing `id`, with `selection` or, for `None`, the tracks the
    /// server chooses. [`SdkError::CannotPlay`] says why it cannot.
    pub async fn start_playback(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
    ) -> Result<Playback, SdkError> {
        self.start_playback_with(id, selection, PlaybackOptions::default())
            .await
    }

    /// [`Session::start_playback`], with `options`. A converted plan
    /// starts the server's encode: read it with
    /// [`Session::read_chunk`] (progressive) or [`Session::manifest`] and
    /// [`Session::read_segment`] (HLS). [`SdkError::Busy`] means the
    /// server is converting all it may. The link's measured rate
    /// ([`Session::link_rate`]) goes with it: a slow link starts as a
    /// conversion sized to it.
    pub async fn start_playback_with(
        &self,
        id: &MediaId,
        selection: Option<Selection>,
        options: PlaybackOptions,
    ) -> Result<Playback, SdkError> {
        let request = Request::StartPlayback {
            id: id.clone(),
            selection,
            start_ms: options.start.map(millis),
            bitmap: options.bitmap,
            quality: self.wire_quality(options.quality),
            display: options.display.or_else(|| self.client.display()),
            capabilities: play_capabilities(
                &self.client.inner.device.capabilities,
                options.delivery,
                options.audio,
            ),
            onward_share: None,
            source: options.source,
        };
        match self.call(request).await? {
            Reply::PlaybackStarted {
                handle,
                plan,
                size,
                chosen,
                epoch,
                markers,
                duration,
                wan,
                seen_path,
            } => Ok(Playback {
                handle,
                plan,
                size,
                chosen,
                epoch,
                markers: markers.into_vec(),
                duration,
                wan,
                seen_path,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Restart a converted playback's encode at `position`. Reads
    /// go on with the returned epoch, from offset 0 (or from the segment
    /// at `position`).
    pub async fn seek_playback(
        &self,
        handle: &PlaybackHandle,
        position: Duration,
    ) -> Result<u32, SdkError> {
        let request = Request::SeekPlayback {
            handle: handle.clone(),
            position_ms: millis(position),
        };
        match self.call(request).await? {
            Reply::PlaybackSeeked { epoch } => Ok(epoch),
            other => Err(unexpected(other)),
        }
    }

    /// Unlock this profile on this device with its PIN. Text that is no
    /// PIN ([`crate::Pin::new`]) is [`SdkError::InvalidInput`], sent to no
    /// one and counted as no guess. A wrong
    /// PIN is [`SdkError::InvalidCredentials`], too many in a while
    /// [`SdkError::RateLimited`]; after 10 wrong in a row the session here
    /// is ended ([`SdkError::SignInRequired`]) and the user signs in with
    /// their password. Switching to another profile and back locks it
    /// again.
    ///
    /// The PIN that unlocks it is kept here, hashed, to unlock its
    /// downloads offline ([`crate::Downloads::unlock_offline`]),
    /// and the profile is unlocked for them too if it is
    /// [`crate::Downloads::set_profile`]'s.
    pub async fn unlock(&self, pin: &str) -> Result<(), SdkError> {
        // Not a PIN cannot be theirs: no guess is spent on it.
        crate::Pin::new(pin).map_err(|e| SdkError::InvalidInput(e.to_string()))?;
        self.done(Request::UnlockProfile {
            pin: pin.to_owned(),
        })
        .await?;
        self.locks()
            .unlocked_online(&self.server(), &self.user.user_id, pin)
            .await;
        Ok(())
    }

    fn locks(&self) -> &std::sync::Arc<crate::downloads::Locks> {
        &self.client.inner.downloads.locks
    }

    /// Set or change this user's PIN: 4 to 8 digits. A user with none
    /// ([`UserSummary::pin`]) sets their first with no `proof`. A user who
    /// has one changes it only with a [`PinProof`]; without one it is
    /// [`SdkError::InvalidInput`].
    ///
    /// [`PinProof::Pin`] is checked as [`Session::unlock`] checks a PIN and
    /// counts towards the same limit, with the same errors (10 wrong in a
    /// row sign this device out), but unlocks nothing.
    /// [`PinProof::Password`] is for a forgotten PIN: checked as
    /// [`Client::sign_in`](crate::Client::sign_in) checks it, a wrong one
    /// is a failed sign-in as this user from this device
    /// ([`SdkError::InvalidCredentials`], then [`SdkError::RateLimited`]),
    /// and it never signs the session out. A user with no password
    /// (passkeys or SSO only) gets [`SdkError::NoPassword`]: offer the PIN
    /// proof, or [`Session::web_url`]. A locked profile gets
    /// [`SdkError::ProfileLocked`].
    pub async fn set_pin(&self, pin: &str, proof: Option<PinProof>) -> Result<(), SdkError> {
        self.done(Request::SetPin {
            pin: pin.to_owned(),
            proof,
        })
        .await?;
        self.locks()
            .pin_set(&self.server(), &self.user.user_id, pin)
            .await;
        Ok(())
    }

    /// Remove this user's PIN, and where it is asked for, with a
    /// [`PinProof`], checked as for [`Session::set_pin`].
    pub async fn clear_pin(&self, proof: PinProof) -> Result<(), SdkError> {
        self.done(Request::ClearPin { proof }).await?;
        self.locks()
            .pin_cleared(&self.server(), &self.user.user_id)
            .await;
        Ok(())
    }

    /// The devices this user has signed in from, with where the PIN is
    /// asked for.
    pub async fn devices(&self) -> Result<Vec<DeviceInfo>, SdkError> {
        let asked = self.locks().asking();
        match self.call(Request::ListDevices).await? {
            Reply::Devices { devices } => {
                if let Some(here) = devices.iter().find(|d| d.this_device) {
                    self.locks().seen_as_of(
                        asked,
                        &self.server(),
                        &self.user.user_id,
                        here.pin_required,
                    );
                }
                Ok(devices)
            }
            other => Err(unexpected(other)),
        }
    }

    /// This user's Plex account link: `None` when not linked. Read
    /// only: to link or unlink, open `<web_url>/profile`
    /// ([`Session::web_url`]) in a browser.
    pub async fn plex_link(&self) -> Result<Option<PlexLink>, SdkError> {
        match self.call(Request::GetPlexLink).await? {
            Reply::PlexLink { link } => Ok(link),
            other => Err(unexpected(other)),
        }
    }

    /// Trust `device` (an endpoint id from [`Session::devices`]; this
    /// device for `None`) for this user, or stop, and say whether
    /// it opens their profile at start (`auto_login`, which needs trust).
    ///
    /// - Trust and auto-login can be turned on for this device only
    ///   ([`SdkError::InvalidInput`] for another: that is the web UI's),
    ///   and only soon after signing in
    ///   ([`SdkError::RecentSignInRequired`]: confirm it is them with
    ///   [`Session::confirm_password`] or [`Session::begin_confirm_passkey`]).
    /// - Auto-login turns it off for this device's other profiles, and the
    ///   PIN off for this profile here; [`Session::set_pin_required`] on
    ///   turns auto-login off. Say so before either.
    /// - Turning trust off ends the user's sessions on that device. On
    ///   this device that is this session: it is forgotten here, and the
    ///   profile stays in [`crate::Client::saved_profiles`] to sign in
    ///   again. For another device it needs a recent sign-in.
    pub async fn set_device_trust(
        &self,
        device: Option<&spoolframe_protocol::EndpointKey>,
        trusted: bool,
        auto_login: bool,
    ) -> Result<(), SdkError> {
        let own = device.is_none_or(|d| d.to_string() == self.client.id());
        self.done(Request::SetDeviceTrust {
            device: device.map(|d| d.to_string()),
            trusted,
            auto_login,
        })
        .await?;
        if own && auto_login {
            // Auto-login turns the PIN off for this profile here.
            self.locks().seen(&self.server(), &self.user.user_id, false);
        }
        if own && !trusted {
            self.client.end_session(self.server, &self.token).await?;
        }
        Ok(())
    }

    /// Delete another of this user's devices (an endpoint id from
    /// [`Session::devices`]): their sessions there end and are
    /// forgotten, with its trust and PIN requirement, and it leaves
    /// [`Session::devices`]. If it signs in again it is listed as new.
    /// Other profiles on that device are kept.
    ///
    /// - Always needs a recent sign-in ([`SdkError::RecentSignInRequired`]:
    ///   confirm it is them with [`Session::confirm_password`] or
    ///   [`Session::begin_confirm_passkey`], then call again).
    /// - This device is [`SdkError::InvalidInput`]: use
    ///   [`Session::sign_out`].
    /// - A device that is not this user's is [`SdkError::NotFound`].
    pub async fn forget_device<'a>(
        &self,
        device: impl Into<DeviceRef<'a>>,
    ) -> Result<(), SdkError> {
        self.done(Request::ForgetDevice {
            device: device.into().wire(),
        })
        .await
    }

    /// Ask for this user's PIN on `device` (an endpoint id from
    /// [`Session::devices`]; this device for `None`), or stop asking.
    /// Asked for on this device, it is kept here for offline before the
    /// server is asked: [`SdkError::Storage`] if the app's secret storage
    /// cannot keep it (the server has it on already; ask again to keep it
    /// here). The server refusing it undoes that; a reply lost with its
    /// connection leaves it asked for here until the server next says
    /// otherwise ([`Session::devices`]).
    pub async fn set_pin_required(
        &self,
        device: Option<DeviceRef<'_>>,
        required: bool,
    ) -> Result<(), SdkError> {
        // The server's change and what is kept here of it are one task,
        // awaited: an app dropping the call while the server answers does
        // not leave the profile open offline once the server has the PIN
        // on (Codex review of 0.21.3).
        let (session, device) = (self.clone(), device.map(DeviceRef::wire));
        let setting = tokio::spawn(crate::call_scope::in_this_call(async move {
            session.set_pin_required_now(device, required).await
        }));
        match setting.await {
            Ok(set) => set,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => Err(SdkError::Unavailable(e.to_string())),
        }
    }

    /// [`Session::set_pin_required`], in its own task.
    async fn set_pin_required_now(
        &self,
        device: Option<String>,
        required: bool,
    ) -> Result<(), SdkError> {
        let own = device.as_deref().is_none_or(|d| d == self.client.id());
        let (server, user_id) = (self.server(), &self.user.user_id);
        // Asked for here: kept here before the server is asked, and
        // saved, so neither a reply lost with its connection nor an app
        // closed right after leaves the profile open offline once the
        // server has it on (Codex review of 0.21.3). Only a refusal by
        // the server undoes it; a lost reply leaves it asked for here,
        // which is safe, until the server next says otherwise.
        let required_here = own && required;
        let before = self.locks().required_here(&server, user_id);
        let kept = if required_here {
            Some(self.locks().require(&server, user_id).await)
        } else {
            None
        };
        if let Err(e) = self
            .done(Request::SetPinRequired { device, required })
            .await
        {
            if required_here && refused(&e) {
                self.locks().undo_require(&server, user_id, before).await;
            }
            return Err(e);
        }
        if own && !required {
            self.locks().seen(&server, user_id, false);
        }
        // Not kept here: the server has it on; asking again keeps it.
        kept.transpose()?;
        Ok(())
    }

    /// Begin making a passkey for this user in the app: what the
    /// platform's passkey API makes one with, for the relying party in
    /// [`PasskeyCreation::rp_id`] (this server's, from the server id
    /// pinned with its key), from [`PasskeyCreation::origin`], with
    /// user verification. The account's name in it is
    /// `<username> @ <server name>`. Only soon after
    /// signing in: a session older than 10 minutes gets
    /// [`SdkError::RecentSignInRequired`] (confirm it is them with
    /// [`Session::confirm_password`] or [`Session::begin_confirm_passkey`],
    /// then ask). The challenge is made for this session's server, as
    /// for [`crate::Client::begin_passkey_sign_in`].
    pub async fn begin_passkey_registration(&self) -> Result<PasskeyCreation, SdkError> {
        match self.call(Request::BeginPasskeyRegistration).await? {
            Reply::PasskeyRegistrationBegun(begun) => {
                let server_id = self.client.pinned_server_id(self.server).await?;
                Ok(begun.for_server(
                    &spoolframe_protocol::EndpointKey::from_bytes(*self.server.as_bytes()),
                    &server_id,
                ))
            }
            other => Err(unexpected(other)),
        }
    }

    /// Keep the passkey the platform made for it, named for this device
    /// (`made.name`, 1 to 64 characters, or [`SdkError::InvalidInput`]).
    /// The user's profile shows it as "Spoolframe app · \<name\>". One that
    /// does not verify, or a registration that is over, is
    /// [`SdkError::InvalidCredentials`]: begin again.
    pub async fn finish_passkey_registration(
        &self,
        made: FinishPasskeyRegistration,
    ) -> Result<(), SdkError> {
        self.done(Request::FinishPasskeyRegistration(made)).await
    }

    /// This user's passkeys, oldest first: the app's and the web UI's, as
    /// My profile in the web UI lists them, so the user sees every way
    /// they sign in. Only those with [`PasskeyInfo::usable_here`] (made in
    /// an app, [`PasskeyInfo::app`]) sign in in the app.
    pub async fn passkeys(&self) -> Result<Vec<PasskeyInfo>, SdkError> {
        match self.call(Request::ListPasskeys).await? {
            Reply::Passkeys { passkeys } => Ok(passkeys),
            other => Err(unexpected(other)),
        }
    }

    /// Rename one of this user's passkeys (`id` from
    /// [`Session::passkeys`]). A name that is not 1 to 64 characters once
    /// trimmed is [`SdkError::InvalidInput`]; an `id` that is not one of
    /// this user's passkeys [`SdkError::NotFound`].
    pub async fn rename_passkey(
        &self,
        id: &spoolframe_protocol::CredentialId,
        name: &str,
    ) -> Result<(), SdkError> {
        self.done(Request::RenamePasskey {
            id: id.clone(),
            name: name.to_owned(),
        })
        .await
    }

    /// Remove one of this user's passkeys (`id` from
    /// [`Session::passkeys`]); a web UI's too. Only soon after signing in,
    /// as for adding one ([`SdkError::RecentSignInRequired`]: sign in
    /// again, then ask). Their last way to sign in, with no password or
    /// linked sign-in provider left, is [`SdkError::LastSignInMethod`]; an
    /// `id` that is not one of their passkeys [`SdkError::NotFound`].
    pub async fn remove_passkey(
        &self,
        id: &spoolframe_protocol::CredentialId,
    ) -> Result<(), SdkError> {
        self.done(Request::RemovePasskey { id: id.clone() }).await
    }

    /// Tie this user's account on this server to portable identity
    /// `identity`, proved by this device: with the identity's root
    /// if it holds it (the phone), else with its device credential for it
    /// ([`crate::Portable::tie_proof`]). The root is never sent. The
    /// account then lists the identity among its ties
    /// ([`UserSummary::portable`], [`Session::tie_info`]); no second
    /// account is made. An account ties any number of identities:
    /// its other ties stay.
    ///
    /// Only soon after signing in ([`SdkError::RecentSignInRequired`]:
    /// confirm, then ask again). An identity tied to another account here
    /// is [`SdkError::PortableIdTaken`]; one tied to this account already
    /// is `Ok`, changing nothing. A proof the server does not take (a key
    /// it has seen revoked, say) is [`SdkError::InvalidCredentials`].
    pub async fn tie(&self, identity: PortableUserId) -> Result<(), SdkError> {
        let nonce = match self.call(Request::TieBegin).await? {
            Reply::TieChallenge { nonce, server, .. } => {
                // Signed for the server dialled, whatever it names; one
                // that names another is not asking for itself.
                if server != crate::client::endpoint_key(&self.server) {
                    return Err(SdkError::Protocol(
                        "the tie challenge names another server".into(),
                    ));
                }
                nonce
            }
            other => return Err(unexpected(other)),
        };
        let proof = self
            .client
            .portable()
            .tie_proof(
                identity,
                &spoolframe_protocol::EndpointKey::from_bytes(*self.server.as_bytes()),
                &nonce,
                &self.user.username,
            )
            .await?;
        self.done(Request::TieFinish {
            user: identity,
            proof,
        })
        .await
    }

    /// Sever this account's tie to `identity`. Only that
    /// link goes: the account's other ties, its sessions and its watch
    /// state stay. Only soon after signing in, as for [`Session::tie`]; no
    /// tie to `identity` on this account is [`SdkError::NotFound`].
    pub async fn untie(&self, identity: PortableUserId) -> Result<(), SdkError> {
        self.done(Request::Untie { user: identity }).await
    }

    /// Leave this server. Once the server says it is done, this
    /// device removes this profile, and forgets the server when no other
    /// profile is kept for it ([`crate::Client::forget`]: its pin too).
    /// On a shared device, another user's profile and session on the
    /// server stay, and so does the pin. This session ends, on the server
    /// and here.
    ///
    /// What the server does depends on who signed in. A portable user's
    /// grant goes, and its watch history and settings there are deleted;
    /// coming back takes a new invite. A local account is set aside: its
    /// sessions end and it cannot sign in, its data stays, and the
    /// server's owner can restore it.
    ///
    /// Only soon after signing in ([`SdkError::RecentSignInRequired`]): a
    /// local user confirms ([`Session::reauth_options`]), then asks again;
    /// a portable user is signed in again here with its credential
    /// ([`crate::Client::sign_in_portable`]), asking nothing, and leaves
    /// from that session. The last admin gets [`SdkError::LastAdmin`]. A
    /// refused leave changes nothing, here or on the server.
    pub async fn leave_server(&self) -> Result<(), SdkError> {
        match self.done(Request::LeaveServer).await {
            Ok(()) => {}
            Err(SdkError::RecentSignInRequired) => {
                let Some(identity) = self.user.portable_id() else {
                    return Err(SdkError::RecentSignInRequired);
                };
                let fresh = self
                    .client
                    .sign_in_portable(&crate::client::endpoint_key(&self.server), identity)
                    .await?;
                fresh.done(Request::LeaveServer).await?;
                self.client
                    .left(self.server, &fresh.token, &self.user.username)
                    .await?;
            }
            Err(e) => return Err(e),
        }
        self.client
            .left(self.server, &self.token, &self.user.username)
            .await
    }

    /// How "Confirm it's you" confirms this user, after a change answered
    /// [`SdkError::RecentSignInRequired`]: with one of their app passkeys
    /// (the request to sign, for [`Session::finish_confirm_passkey`]), or,
    /// with none, their password ([`Session::confirm_password`]). Asking
    /// begins the passkey's challenge, as
    /// [`Session::begin_confirm_passkey`] does. A portable user needs
    /// neither: their credential signs in again
    /// ([`crate::Client::sign_in_portable`]).
    pub async fn reauth_options(&self) -> Result<Reauth, SdkError> {
        match self.begin_confirm_passkey().await {
            Ok(request) => Ok(Reauth::Passkey { request }),
            Err(SdkError::NotFound(_)) => Ok(Reauth::Password),
            Err(e) => Err(e),
        }
    }

    /// Whether the user may leave this server ([`Session::leave_server`]),
    /// as the server said when this session was made: signed in, resumed,
    /// or listed by [`crate::Client::profiles`]. `false` for the last
    /// admin, whom leaving would refuse with [`SdkError::LastAdmin`]:
    /// grey out "Leave this server" then. An admin made or demoted since
    /// is not seen here; [`Session::can_leave_now`] asks again, and
    /// leaving is still refused if it must be. A server that does not say
    /// counts as `true`.
    pub fn can_leave(&self) -> bool {
        self.can_leave
    }

    /// Whether the user may leave this server, as the server says now: as
    /// [`Session::can_leave`], read again, for a screen that offers
    /// leaving.
    pub async fn can_leave_now(&self) -> Result<bool, SdkError> {
        match self.call(Request::WhoAmI).await? {
            Reply::WhoAmI(reply) => Ok(reply.can_leave),
            other => Err(unexpected(other)),
        }
    }

    /// The portable identities this account is tied to, as the server
    /// says now: each with when it was tied and last signed
    /// in, the oldest tie first. Which is this device's own is the app's
    /// to mark, from [`crate::Portable::list`].
    pub async fn tie_info(&self) -> Result<Vec<PortableTie>, SdkError> {
        Ok(self.whoami().await?.portable)
    }

    /// Confirm it is this user with their account password, when
    /// a change answers [`SdkError::RecentSignInRequired`]: approving a
    /// device, adding or removing a passkey, no longer asking for the PIN.
    /// This session then counts as signed in now, for 10 minutes; ask
    /// again. Only this session: the user's others are as they were.
    ///
    /// Checked as [`Client::sign_in`](crate::Client::sign_in) checks it: a
    /// wrong one is a failed sign-in as this user from this device
    /// ([`SdkError::InvalidCredentials`], then [`SdkError::RateLimited`]).
    /// A user with no password gets [`SdkError::NoPassword`]: offer
    /// [`Session::begin_confirm_passkey`]. A locked profile gets
    /// [`SdkError::ProfileLocked`]. The PIN does not confirm it is them.
    /// This session was signed in with a one-time password an admin reset
    /// to (from [`crate::Client::sign_in`]): show "Choose a new password"
    /// and call [`Session::change_password`]. Every other request is
    /// [`SdkError::PasswordChangeRequired`] until then. False for a session
    /// found again ([`crate::Client::profiles`]); such a one answers its
    /// first request with that error instead.
    pub fn password_change_required(&self) -> bool {
        self.password_change_required.load(Ordering::Relaxed)
    }

    /// Change this user's password from `current` to `new`. A wrong
    /// `current` is [`SdkError::InvalidCredentials`], counted as a failed
    /// sign-in; a `new` the server does not take (too short, or the same
    /// as `current`) is [`SdkError::InvalidInput`]; a user with no password
    /// gets [`SdkError::NoPassword`] (they set one in the web UI). Every
    /// other session of theirs ends, on every device. After a one-time
    /// password, `current` is that password, and this session may do
    /// anything again.
    pub async fn change_password(&self, current: &str, new: &str) -> Result<(), SdkError> {
        let request = Request::ChangePassword(ChangePassword {
            current_password: current.to_owned(),
            new_password: new.to_owned(),
        });
        match self.call(request).await? {
            Reply::Done => {
                self.password_change_required
                    .store(false, Ordering::Relaxed);
                Ok(())
            }
            other => Err(unexpected(other)),
        }
    }

    pub async fn confirm_password(&self, password: &str) -> Result<(), SdkError> {
        let request = Request::ConfirmPassword(ConfirmPassword {
            password: password.to_owned(),
        });
        self.confirmed(request).await
    }

    /// Begin confirming it is this user with one of their app passkeys,
    /// as for [`Session::confirm_password`]: what the platform's passkey
    /// API signs, for [`PasskeyRequest::rp_id`] as for
    /// [`crate::Client::begin_passkey_sign_in`], listing only this user's
    /// app passkeys. The challenge is this session's on this device, for 5
    /// minutes; beginning again replaces it. A user with no app passkey
    /// gets [`SdkError::NotFound`]. The challenge is made for this
    /// session's server, as for [`crate::Client::begin_passkey_sign_in`].
    pub async fn begin_confirm_passkey(&self) -> Result<PasskeyRequest, SdkError> {
        match self.call(Request::BeginConfirmPasskey).await? {
            Reply::PasskeySignInBegun(begun) => {
                let server_id = self.client.pinned_server_id(self.server).await?;
                Ok(begun.for_server(
                    &spoolframe_protocol::EndpointKey::from_bytes(*self.server.as_bytes()),
                    &server_id,
                ))
            }
            other => Err(unexpected(other)),
        }
    }

    /// Finish it with what the passkey signed. Another user's passkey, a
    /// challenge that is over or not this session's, or anything else that
    /// does not verify is [`SdkError::InvalidCredentials`], counted as a
    /// failed passkey sign-in (then [`SdkError::RateLimited`]). An empty
    /// `user_handle` is sent as `None`, as
    /// [`crate::Client::finish_passkey_sign_in`] sends it.
    pub async fn finish_confirm_passkey(
        &self,
        signed: FinishPasskeySignIn,
    ) -> Result<(), SdkError> {
        let signed = crate::client::without_empty_user_handle(signed);
        self.confirmed(Request::FinishConfirmPasskey(signed)).await
    }

    /// The device showing sign-in code `code` (typed any way, or
    /// from a scanned [`crate::device_sign_in::parse_link`]), to ask "Sign
    /// in on 'Living room TV'?". A code that is not pending is
    /// [`SdkError::NotFound`]; too many of those [`SdkError::RateLimited`].
    ///
    /// The approval also shows where the device asked from
    /// ([`DeviceSignInRequest::requested_from`]): "The
    /// TV asked from 192.168.86.20.", or, for an address on the
    /// [`crate::AddressNetwork::Internet`] (or one this build does not
    /// know), a warning that the device is not on this network, so approve
    /// only one you can see: a code someone sent you is theirs.
    pub async fn lookup_device_sign_in(&self, code: &str) -> Result<DeviceSignInRequest, SdkError> {
        let request = Request::LookupDeviceSignIn {
            code: code.to_owned(),
        };
        match self.call(request).await? {
            Reply::DeviceSignInRequest(waiting) => Ok(waiting),
            other => Err(unexpected(other)),
        }
    }

    /// Sign the device showing `code` in as this user. It cannot be this
    /// device ([`SdkError::InvalidInput`]). Only soon after signing in: a
    /// session older than 10 minutes gets
    /// [`SdkError::RecentSignInRequired`] (confirm it is them with
    /// [`Session::confirm_password`] or [`Session::begin_confirm_passkey`],
    /// then ask).
    ///
    /// `remember` is the approver's answer to the device's request to be
    /// remembered ([`DeviceSignInRequest::remember`]): shown as
    /// "This device will be remembered", ticked, and untickable. The device
    /// is trusted only if it asked and this is true.
    pub async fn approve_device_sign_in(&self, code: &str, remember: bool) -> Result<(), SdkError> {
        self.done(Request::ApproveDeviceSignIn {
            code: code.to_owned(),
            remember,
        })
        .await
    }

    /// Refuse it; the device stops waiting.
    pub async fn deny_device_sign_in(&self, code: &str) -> Result<(), SdkError> {
        self.done(Request::DenyDeviceSignIn {
            code: code.to_owned(),
        })
        .await
    }

    /// Pick another subtitle (`None`: none) for a playing playback, shown
    /// as `bitmap` says. Direct play only changes what
    /// [`Session::read_subtitle`] gives; a converted playback restarts its
    /// encode at `position`: read the returned plan's epoch from offset 0.
    pub async fn change_subtitle(
        &self,
        handle: &PlaybackHandle,
        subtitle: Option<u32>,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<PlaybackChange, SdkError> {
        let replan = crate::Replan {
            bitmap,
            position,
            display: None,
        };
        self.change_subtitle_on(handle, subtitle, &replan).await
    }

    /// [`Session::change_subtitle`] as `replan` says, for the display a
    /// playback was opened for ([`crate::Replan::display`]).
    pub(crate) async fn change_subtitle_on(
        &self,
        handle: &PlaybackHandle,
        subtitle: Option<u32>,
        replan: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let request = Request::ChangeSubtitle {
            handle: handle.clone(),
            subtitle,
            bitmap: replan.bitmap,
            position_ms: millis(replan.position),
            // A mode switched since the start counts here, unless the
            // playback was opened for a display of its own.
            display: replan.display.clone().or_else(|| self.client.display()),
            onward_share: None,
        };
        self.call(request).await.and_then(playback_changed)
    }

    /// Pick another audio track (`audio`: its place in the item's audio
    /// tracks) for a playing playback (feature `spoolframe:change-audio`):
    /// it is planned again with the same subtitle and restarts at
    /// `position`, a converted one as a new epoch to read from offset 0,
    /// as after [`Session::change_subtitle`]. The server keeps the track
    /// as the person's pick for the series or movie. A server without
    /// the feature is [`SdkError::FeatureOff`], and nothing is sent:
    /// start the playback again with the track instead.
    pub async fn change_audio(
        &self,
        handle: &PlaybackHandle,
        audio: u32,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<PlaybackChange, SdkError> {
        let replan = crate::Replan {
            bitmap,
            position,
            display: None,
        };
        self.change_audio_on(handle, audio, &replan).await
    }

    /// [`Session::change_audio`] as `replan` says.
    pub(crate) async fn change_audio_on(
        &self,
        handle: &PlaybackHandle,
        audio: u32,
        replan: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        if !self.has_feature(Feature::ChangeAudio) {
            return Err(SdkError::FeatureOff {
                feature: Feature::ChangeAudio,
            });
        }
        let request = Request::ChangeAudio {
            handle: handle.clone(),
            audio,
            bitmap: replan.bitmap,
            position_ms: millis(replan.position),
            // As in `change_subtitle_on`.
            display: replan.display.clone().or_else(|| self.client.display()),
            onward_share: None,
        };
        self.call(request)
            .await
            .map_err(audio_change_refused)
            .and_then(playback_changed)
    }

    /// `quality` as the wire says it: `Auto` with the link's rate now.
    fn wire_quality(&self, quality: PlaybackQuality) -> Quality {
        match quality {
            PlaybackQuality::Auto => Quality::Auto {
                link_bitrate: self.link_rate(),
            },
            PlaybackQuality::Bitrate(max_bitrate) => Quality::Bitrate { max_bitrate },
            PlaybackQuality::Original => Quality::Original,
        }
    }

    /// Plan a playing playback again for the quality the viewer chose
    /// now. A plan that changes restarts at `position` as a new
    /// epoch: read it from offset 0, as after [`Session::change_subtitle`].
    /// One that is the same comes back as it is.
    pub async fn change_quality(
        &self,
        handle: &PlaybackHandle,
        quality: PlaybackQuality,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<PlaybackChange, SdkError> {
        let replan = crate::Replan {
            bitmap,
            position,
            display: None,
        };
        self.change_quality_on(handle, quality, &replan).await
    }

    /// [`Session::change_quality`] as `replan` says.
    pub(crate) async fn change_quality_on(
        &self,
        handle: &PlaybackHandle,
        quality: PlaybackQuality,
        replan: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let quality = self.wire_quality(quality);
        self.quality_request(handle, quality, replan).await
    }

    /// Tell the server the link carries only `link_bitrate` bits per
    /// second now: an `Auto` playback is planned again for it, as
    /// [`Session::change_quality`] plans one.
    pub async fn limit_playback(
        &self,
        handle: &PlaybackHandle,
        link_bitrate: u64,
        bitmap: BitmapSubtitles,
        position: Duration,
    ) -> Result<PlaybackChange, SdkError> {
        let replan = crate::Replan {
            bitmap,
            position,
            display: None,
        };
        self.limit_playback_on(handle, link_bitrate, &replan).await
    }

    /// [`Session::limit_playback`] as `replan` says.
    pub(crate) async fn limit_playback_on(
        &self,
        handle: &PlaybackHandle,
        link_bitrate: u64,
        replan: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let quality = Quality::Auto {
            link_bitrate: Some(link_bitrate),
        };
        self.quality_request(handle, quality, replan).await
    }

    async fn quality_request(
        &self,
        handle: &PlaybackHandle,
        quality: Quality,
        replan: &crate::Replan,
    ) -> Result<PlaybackChange, SdkError> {
        let request = Request::ChangeQuality {
            handle: handle.clone(),
            quality,
            bitmap: replan.bitmap,
            position_ms: millis(replan.position),
            // As in `change_subtitle_on`.
            display: replan.display.clone().or_else(|| self.client.display()),
            onward_share: None,
        };
        self.call(request).await.and_then(playback_changed)
    }

    /// End a playback now, and its encode. Otherwise it ends when it has
    /// not been read for a while.
    pub async fn stop_playback(&self, handle: &PlaybackHandle) -> Result<(), SdkError> {
        self.done(Request::StopPlayback {
            handle: handle.clone(),
        })
        .await
    }

    /// An HLS playback's playlist. The media playlist's segment
    /// URIs (`seg3.m4s`, `init.mp4`) name what [`Session::read_segment`]
    /// reads: 3, and 0. A ladder's multivariant playlist names
    /// each rung's media playlist `v{n}/media.m3u8`: `variant` is that `n`
    /// for a media playlist, 0 for one encode and the other kinds; under
    /// `v{n}/` the segments are rung `n`'s.
    pub async fn manifest(
        &self,
        handle: &PlaybackHandle,
        kind: ManifestKind,
        variant: u32,
    ) -> Result<String, SdkError> {
        let request = Request::GetManifest {
            handle: handle.clone(),
            kind,
            variant,
        };
        match self.call(request).await? {
            Reply::Manifest { text } => Ok(text),
            other => Err(unexpected(other)),
        }
    }

    /// Up to `length` bytes of a converted playback's output from
    /// `offset`, for its `epoch`. A read past what is encoded waits up to
    /// 10 s and may come back empty and not `complete`: ask again. Read
    /// until `complete` and `offset` reaches `size`.
    /// [`SdkError::PlaybackRestarted`] means a seek replaced `epoch`.
    pub async fn read_chunk(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        self.media(handle, epoch, None, 0, offset, length).await
    }

    /// As [`Session::read_chunk`], within HLS segment `n` (0 is the init
    /// segment) of rung `variant` (0 for one encode). A segment far
    /// from what is encoded, or of a rung not being encoded, restarts the
    /// encode there; the chunk's epoch says so.
    pub async fn read_segment(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        self.media(handle, epoch, Some(n), variant, offset, length)
            .await
    }

    /// [`Session::read_chunk`], its bytes handed on as they arrive.
    pub async fn read_chunk_stream(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        self.media_stream(handle, epoch, None, 0, offset, length)
            .await
    }

    /// [`Session::read_segment`], its bytes handed on as they arrive:
    /// the answer (`sent`, `size`, `complete`) comes first, and a
    /// bridge can promise a player the length and start the body at once.
    pub async fn read_segment_stream(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        variant: u32,
        n: u32,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        self.media_stream(handle, epoch, Some(n), variant, offset, length)
            .await
    }

    async fn media_stream(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        segment: Option<u32>,
        variant: u32,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        let request = MediaRead {
            session: self.token.clone(),
            handle: handle.clone(),
            offset,
            length,
            epoch,
            segment,
            variant,
        };
        self.open_media(&request, false).await
    }

    /// [`Session::read`], its bytes handed on as they arrive: a direct
    /// reader answers a read from the first bytes of a block while the
    /// rest is on the link. The read is timed whole, as [`Session::read`]
    /// is; `sent` may be less than `length`: ask again from where it
    /// stopped.
    pub async fn read_stream(
        &self,
        handle: &PlaybackHandle,
        offset: u64,
        length: u64,
    ) -> Result<ChunkStream, SdkError> {
        let request = MediaRead {
            session: self.token.clone(),
            handle: handle.clone(),
            offset,
            length,
            epoch: 0,
            segment: None,
            variant: 0,
        };
        self.open_media(&request, true).await
    }

    /// `request`'s answer, its body to read as it arrives; `direct` as
    /// [`Self::read_media`] takes it.
    async fn open_media(&self, request: &MediaRead, direct: bool) -> Result<ChunkStream, SdkError> {
        match self.read_media_open(request, direct).await? {
            (MediaReadResponse::Ok(reply), Some(body)) => Ok(ChunkStream {
                sent: reply.sent,
                size: reply.size,
                complete: reply.complete,
                epoch: reply.epoch,
                body: ChunkBody::Arriving(body),
                received: 0,
            }),
            (MediaReadResponse::Ok(_), None) => {
                Err(SdkError::Protocol("a media answer with no body".into()))
            }
            (MediaReadResponse::Err(e), _) => Err(self.failed(e).await),
        }
    }

    async fn media(
        &self,
        handle: &PlaybackHandle,
        epoch: u32,
        segment: Option<u32>,
        variant: u32,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, SdkError> {
        let request = MediaRead {
            session: self.token.clone(),
            handle: handle.clone(),
            offset,
            length,
            epoch,
            segment,
            variant,
        };
        match self.read_media(&request, false).await? {
            (MediaReadResponse::Ok(reply), bytes) => Ok(Chunk {
                bytes,
                size: reply.size,
                complete: reply.complete,
                epoch: reply.epoch,
            }),
            (MediaReadResponse::Err(e), _) => Err(self.failed(e).await),
        }
    }

    /// One media read, asked again on a new connection if the first one
    /// died under it: a read changes nothing.
    async fn read_media(
        &self,
        request: &MediaRead,
        direct: bool,
    ) -> Result<(MediaReadResponse, Vec<u8>), SdkError> {
        let timeouts = self.client.inner.timeouts;
        let trace = self.client.trace();
        let metering = self.metering(direct);
        self.at_revision(
            &request.handle,
            |revision| {
                let (metering, trace) = (&metering, &trace);
                self.client
                    .on_connection(self.server, Some(&self.token), true, move |conn| {
                        let (metering, trace) = (metering.clone(), trace.clone());
                        async move {
                            conn.read(
                                request,
                                revision,
                                trace,
                                timeouts.of_read(),
                                timeouts.request,
                                metering,
                            )
                            .await
                        }
                    })
            },
            |(response, _)| media_conflict(response),
        )
        .await
    }

    /// [`Self::read_media`]'s answer, with its body to read as it arrives.
    /// Asked again on a new connection if the first one died
    /// before the answer; once the body is under way, a lost connection is
    /// the body's error, and the caller reads on from where it stopped.
    async fn read_media_open(
        &self,
        request: &MediaRead,
        direct: bool,
    ) -> Result<(MediaReadResponse, Option<crate::connection::BodyStream>), SdkError> {
        let timeouts = self.client.inner.timeouts;
        let trace = self.client.trace();
        let metering = self.metering(direct);
        self.at_revision(
            &request.handle,
            |revision| {
                let (metering, trace) = (&metering, &trace);
                self.client
                    .on_connection(self.server, Some(&self.token), true, move |conn| {
                        let (metering, trace) = (metering.clone(), trace.clone());
                        async move {
                            conn.read_open(
                                request,
                                revision,
                                trace,
                                timeouts.of_read(),
                                timeouts.request,
                                metering,
                            )
                            .await
                        }
                    })
            },
            |(response, _)| media_conflict(response),
        )
        .await
    }

    /// `read` at the playback's revision. The server moves a playback on
    /// without this client's control reply saying so (a seek applied
    /// whose answer was lost, a paired origin's move) and then refuses
    /// every read at the cached revision with `RevisionConflict`: the
    /// revision it names is kept and the read asked once more at it. A
    /// second conflict is the answer, its revision kept too, so the next
    /// read or control call starts from the latest the server named.
    async fn at_revision<T, Fut>(
        &self,
        handle: &PlaybackHandle,
        read: impl Fn(u64) -> Fut,
        conflict: impl Fn(&T) -> Option<u64>,
    ) -> Result<T, SdkError>
    where
        Fut: Future<Output = Result<T, SdkError>>,
    {
        let revision = self
            .client
            .playback_revision(self.server, &self.token, handle)
            .await?;
        let answer = read(revision).await?;
        match conflict(&answer) {
            Some(current) if current != revision => {
                let again = self
                    .client
                    .revision_moved(self.server, &self.token, handle, revision, current)
                    .await;
                let answer = read(again).await?;
                if let Some(latest) = conflict(&answer).filter(|latest| *latest != again) {
                    self.client
                        .revision_moved(self.server, &self.token, handle, again, latest)
                        .await;
                }
                Ok(answer)
            }
            _ => Ok(answer),
        }
    }

    /// How a read is metered: a direct read whole; a converted one (an HLS
    /// segment, a chunk) from its first byte, the encode's time left out.
    fn metering(&self, direct: bool) -> crate::connection::Metering {
        let meter = self.client.link(self.server).meter();
        if direct {
            crate::connection::Metering::Whole(meter)
        } else {
            crate::connection::Metering::FromFirstByte(meter)
        }
    }

    /// How this user wants tracks chosen, on every device, and whether
    /// this server reads picture subtitles as text. When it does not, the
    /// picture subtitle choice (`subtitles.bitmap`) has no effect: show it
    /// disabled.
    pub async fn track_preferences(&self) -> Result<TrackPreferencesInfo, SdkError> {
        match self.call(Request::GetTrackPreferences).await? {
            Reply::TrackPreferences(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    pub async fn set_track_preferences(
        &self,
        preferences: &TrackPreferences,
    ) -> Result<(), SdkError> {
        self.done(Request::SetTrackPreferences {
            preferences: preferences.clone(),
        })
        .await
    }

    /// Keep the tracks of `selection` for the rest of `id`'s series (an
    /// episode) or for `id`. No subtitle in `selection` keeps them off.
    pub async fn set_track_override(
        &self,
        id: &MediaId,
        selection: Selection,
    ) -> Result<(), SdkError> {
        self.done(Request::SetTrackOverride {
            id: id.clone(),
            selection,
        })
        .await
    }

    /// Back to the preferences for `id`'s series or for `id`.
    pub async fn clear_track_override(&self, id: &MediaId) -> Result<(), SdkError> {
        self.done(Request::ClearTrackOverride { id: id.clone() })
            .await
    }

    /// Up to `length` bytes of a playback's file from `offset`; at most
    /// [`spoolframe_protocol::MAX_READ`], and none at the end of the file.
    /// Ask again from where a short read stopped. On
    /// [`SdkError::PlaybackExpired`], start the playback again.
    pub async fn read(
        &self,
        handle: &PlaybackHandle,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, SdkError> {
        let request = MediaRead {
            session: self.token.clone(),
            handle: handle.clone(),
            offset,
            length,
            epoch: 0,
            segment: None,
            variant: 0,
        };
        // Direct reads are timed whole; converted ones from their first
        // byte, as they wait on the encode.
        match self.read_media(&request, true).await? {
            (MediaReadResponse::Ok(_), bytes) => Ok(bytes),
            (MediaReadResponse::Err(e), _) => Err(self.failed(e).await),
        }
    }

    /// The selected external subtitle of a playback, whole. One the server
    /// reads as text is [`SdkError::SubtitleNotReady`] until it is
    /// done: play on, and ask again in a few seconds.
    ///
    /// The file is read in chunks, so one larger than a frame
    /// arrives too. The result is never a mix of two files: when the file
    /// is written again or replaced on the server while it is read, the
    /// read starts again, once, and gives the new file. If it changes
    /// again during that, the call fails with
    /// [`SdkError::SubtitleChanged`]: read it again.
    pub async fn read_subtitle(&self, handle: &PlaybackHandle) -> Result<Subtitle, SdkError> {
        let session = self;
        read_whole(&PlaybackSubtitle { session, handle }).await
    }

    /// Segment `n` (from 1) of an HLS playback's subtitle rendition:
    /// WebVTT, its URI `subs<n>.vtt` in [`ManifestKind::Subtitles`]'s
    /// playlist. [`SdkError::SubtitleNotReady`] while the server makes it.
    pub async fn read_subtitle_segment(
        &self,
        handle: &PlaybackHandle,
        n: u32,
    ) -> Result<Subtitle, SdkError> {
        let request = Request::ReadSubtitleSegment {
            handle: handle.clone(),
            n,
        };
        match self.call(request).await? {
            Reply::Subtitle { format, bytes } => Ok(Subtitle { format, bytes }),
            other => Err(unexpected(other)),
        }
    }

    /// The frame previews of a movie or episode, for scrubbing.
    /// [`SdkError::PreviewsNotReady`] while the server makes them: show
    /// the time alone and ask again in a few seconds. [`SdkError::NoPreviews`]
    /// for an item that will have none. Fetch each of `sheets` once with
    /// [`Session::artwork`] at [`ArtworkSize::Original`], keep them for the
    /// item, and draw [`Previews::tile`]'s rectangle for a time.
    pub async fn previews(&self, id: &MediaId) -> Result<Previews, SdkError> {
        match self.call(Request::GetPreviews { id: id.clone() }).await? {
            Reply::Previews(previews) => Ok(previews),
            other => Err(unexpected(other)),
        }
    }

    /// An image, at `size`.
    /// Images larger than 64 MiB are refused before allocating their body.
    pub async fn artwork(&self, id: &ArtworkId, size: ArtworkSize) -> Result<Vec<u8>, SdkError> {
        Ok(self.backdrop(id, size).await?.bytes)
    }

    /// An image, at `size`, and the faces in it if it is a backdrop whose
    /// faces are known ([`crate::Backdrop::faces`]), for
    /// [`crate::backdrop_crop`]: the same fractions at every size. As
    /// [`Self::artwork`] with no faces on a server without
    /// [`crate::Experimental::smart_crop`].
    pub async fn backdrop(
        &self,
        id: &ArtworkId,
        size: ArtworkSize,
    ) -> Result<crate::Backdrop, SdkError> {
        let request = ArtworkRequest {
            session: self.token.clone(),
            id: id.clone(),
            size,
        };
        let request = &request;
        let timeouts = self.client.inner.timeouts;
        let artwork =
            self.client
                .on_connection(self.server, Some(&self.token), true, |conn| async move {
                    conn.artwork(request, timeouts.request, timeouts.request)
                        .await
                });
        match artwork.await? {
            (ArtworkResponse::Ok(reply), bytes) => Ok(crate::Backdrop {
                bytes,
                faces: reply.faces,
            }),
            (ArtworkResponse::Err(e), _) => Err(self.failed(e).await),
        }
    }

    /// Where playback of `handle` has got to. Send it now and then while
    /// playing, and on pause and stop; the server decides what to keep.
    pub async fn update_progress(
        &self,
        handle: &PlaybackHandle,
        position: Duration,
    ) -> Result<(), SdkError> {
        // Keep the sequence cache entry alive until this report finishes,
        // so eviction cannot reuse a sequence while its request is in flight.
        let (sequence, _lease) = self
            .client
            .progress_sequence(self.server, &self.token, handle)
            .await?;
        let request = Request::UpdatePlaybackProgress {
            handle: handle.clone(),
            sequence,
            position_ms: millis(position),
        };
        self.done(request).await
    }

    pub async fn mark_watched(&self, id: &MediaId) -> Result<(), SdkError> {
        self.done(Request::MarkWatched { id: id.clone() }).await
    }

    pub async fn mark_unwatched(&self, id: &MediaId) -> Result<(), SdkError> {
        self.done(Request::MarkUnwatched { id: id.clone() }).await
    }

    /// "Remove from Continue watching" or "Next up": the card
    /// `id`, a movie or an episode, leaves this user's Home, and its
    /// progress and watched state stay. Only that card: the show's other
    /// episodes stay. Pass the card's own id, not its show's. Playing or
    /// marking it brings it back.
    pub async fn hide_from_continue(&self, id: &MediaId) -> Result<(), SdkError> {
        self.done(Request::HideFromContinueWatching { id: id.clone() })
            .await
    }

    /// Undo [`Session::hide_from_continue`].
    pub async fn unhide_from_continue(&self, id: &MediaId) -> Result<(), SdkError> {
        self.done(Request::UnhideFromContinueWatching { id: id.clone() })
            .await
    }

    async fn confirmed(&self, request: Request) -> Result<(), SdkError> {
        match self.call(request).await? {
            Reply::Confirmed => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub(crate) async fn done(&self, request: Request) -> Result<(), SdkError> {
        match self.call(request).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }
}

/// `e` is the server's refusal of a request: it did not do it. Not a
/// failure of the connection, a reply lost or the server unable to say,
/// after which it may have.
fn refused(e: &SdkError) -> bool {
    matches!(
        e,
        SdkError::SignInRequired
            | SdkError::RateLimited { .. }
            | SdkError::NotFound(_)
            | SdkError::ProfileLocked
            | SdkError::InvalidInput(_)
            | SdkError::RecentSignInRequired
            | SdkError::PasswordChangeRequired
            | SdkError::Unsupported { .. }
            | SdkError::NotAllowed
    )
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A relayed play from a paired server before 0.20 refuses
    /// `ChangeAudio` as unknown: the app is told the feature is off, so
    /// it starts again with the track.
    #[test]
    fn an_audio_change_the_origin_does_not_know_is_the_feature_off() {
        let refused = audio_change_refused(SdkError::NotOnServer {
            request: "change_audio".into(),
        });
        assert_eq!(
            refused,
            SdkError::FeatureOff {
                feature: Feature::ChangeAudio
            }
        );
        assert_eq!(
            audio_change_refused(SdkError::PlaybackExpired),
            SdkError::PlaybackExpired
        );
    }

    fn device(delivery: Vec<Delivery>) -> ClientCapabilities {
        ClientCapabilities {
            video: [spoolframe_types::VideoCodec::H264].into(),
            delivery,
            max_bitrate: Some(8_000_000),
            ..ClientCapabilities::default()
        }
    }

    #[test]
    fn no_delivery_leaves_hello_s_capabilities_to_the_server() {
        let device = device(vec![Delivery::Hls, Delivery::Progressive]);
        assert_eq!(play_capabilities(&device, None, None), None);
    }

    #[test]
    fn a_delivery_goes_first_and_the_rest_of_the_device_goes_with_it() {
        let device = device(vec![Delivery::Range, Delivery::Hls, Delivery::Progressive]);
        let sent = play_capabilities(&device, Some(ConversionDelivery::Progressive), None);
        assert_eq!(
            sent,
            Some(ClientCapabilities {
                delivery: vec![Delivery::Progressive, Delivery::Range, Delivery::Hls],
                ..device
            })
        );
    }

    /// An empty list means range reads: a delivery added to it must not
    /// turn every direct play into a conversion.
    #[test]
    fn a_device_that_listed_no_way_in_keeps_its_range_reads() {
        let sent = play_capabilities(&device(Vec::new()), Some(ConversionDelivery::Hls), None);
        assert_eq!(
            sent.map(|caps| caps.delivery),
            Some(vec![Delivery::Hls, Delivery::Range])
        );
    }

    fn surround(max_channels: Option<u32>) -> PlaybackAudio {
        PlaybackAudio {
            codecs: [AudioCodec::Aac, AudioCodec::Eac3].into(),
            max_channels,
        }
    }

    #[test]
    fn audio_replaces_the_device_s_list_and_the_rest_of_the_device_goes_with_it() {
        let device = ClientCapabilities {
            audio: [AudioCodec::Aac, AudioCodec::Ac3].into(),
            max_audio_channels: Some(2),
            ..device(vec![Delivery::Range, Delivery::Hls])
        };
        let sent = play_capabilities(&device, None, Some(surround(Some(6))));
        assert_eq!(
            sent,
            Some(ClientCapabilities {
                audio: [AudioCodec::Aac, AudioCodec::Eac3].into(),
                max_audio_channels: Some(6),
                ..device
            })
        );
    }

    #[test]
    fn audio_that_says_no_channels_keeps_the_device_s() {
        let device = ClientCapabilities {
            max_audio_channels: Some(2),
            ..device(vec![Delivery::Hls])
        };
        let sent = play_capabilities(&device, None, Some(surround(None)));
        assert_eq!(sent.and_then(|caps| caps.max_audio_channels), Some(2));
    }

    /// One capabilities object: neither overwrites the other's part.
    #[test]
    fn a_delivery_and_audio_go_in_one_object() {
        let device = device(vec![Delivery::Hls, Delivery::Progressive]);
        let sent = play_capabilities(
            &device,
            Some(ConversionDelivery::Progressive),
            Some(surround(None)),
        );
        assert_eq!(
            sent,
            Some(ClientCapabilities {
                audio: [AudioCodec::Aac, AudioCodec::Eac3].into(),
                delivery: vec![Delivery::Progressive, Delivery::Hls],
                ..device
            })
        );
    }

    /// `None` leaves the device's list; an empty list is a list.
    #[test]
    fn an_empty_list_is_sent_as_no_codec() {
        let empty = PlaybackAudio {
            codecs: BTreeSet::new(),
            max_channels: None,
        };
        let sent = play_capabilities(
            &ClientCapabilities {
                audio: [AudioCodec::Aac].into(),
                ..device(vec![Delivery::Hls])
            },
            None,
            Some(empty),
        );
        assert_eq!(sent.map(|caps| caps.audio), Some(BTreeSet::new()));
    }

    #[tokio::test]
    async fn sessions_kept_before_profiles_were_are_automatic() {
        let storage = crate::storage::MemoryStorage::default();
        let server = iroh::SecretKey::from_bytes(&[7; 32]).public();
        // As SDKs before saved profiles wrote it: every entry a token.
        let old = br#"[{"token": "abc", "username": "alice", "display_name": "Alice"}]"#;
        storage
            .set_secret(&keys::sessions(&server.to_string()), Some(old.to_vec()))
            .await
            .unwrap();
        let stored = load(&storage, &server).await.unwrap();
        let profiles: Vec<SavedProfile> = stored.iter().map(SavedProfile::from).collect();
        assert_eq!(
            profiles,
            [SavedProfile {
                username: "alice".into(),
                display_name: "Alice".into(),
                sign_in: ProfileSignIn::Automatic,
                method: None,
                portable: None,
                // Kept before the role was: not an admin.
                admin: false,
            }]
        );
    }

    #[tokio::test]
    async fn a_store_from_before_sign_in_methods_keeps_its_profiles_without_one() {
        let storage = crate::storage::MemoryStorage::default();
        let server = iroh::SecretKey::from_bytes(&[7; 32]).public();
        // As SDKs before sign-in methods wrote it: a kept session and an
        // ended one, neither with a method.
        let old = br#"[
            {"token": "abc", "username": "alice", "display_name": "Alice"},
            {"token": null, "username": "bob", "display_name": "Bob"}
        ]"#;
        storage
            .set_secret(&keys::sessions(&server.to_string()), Some(old.to_vec()))
            .await
            .unwrap();
        let stored = load(&storage, &server).await.unwrap();
        let read: Vec<_> = stored
            .iter()
            .map(SavedProfile::from)
            .map(|p| (p.username, p.sign_in, p.method))
            .collect();
        assert_eq!(
            read,
            [
                ("alice".to_owned(), ProfileSignIn::Automatic, None),
                ("bob".to_owned(), ProfileSignIn::Password, None),
            ]
        );
    }

    #[tokio::test]
    async fn a_profile_s_sign_in_method_is_kept_in_the_store() {
        let storage = crate::storage::MemoryStorage::default();
        let server = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let profiles = [
            (SignInMethod::Password, "alice"),
            (SignInMethod::Passkey, "bob"),
            (SignInMethod::Device, "carol"),
        ];
        let stored: Vec<_> = profiles
            .iter()
            .map(|&(method, name)| StoredSession {
                token: None,
                username: name.into(),
                display_name: name.into(),
                method: Some(method),
                portable: None,
                admin: false,
            })
            .collect();
        save(&storage, &server, &stored).await.unwrap();
        let read: Vec<_> = load(&storage, &server)
            .await
            .unwrap()
            .iter()
            .map(SavedProfile::from)
            .map(|p| (p.method.unwrap(), p.username))
            .collect();
        let expected: Vec<_> = profiles.iter().map(|&(m, n)| (m, n.to_owned())).collect();
        assert_eq!(read, expected);
    }

    /// Six bytes of SubRip, version 1, of which `have` have arrived.
    fn chunks(have: &[u8]) -> Chunks {
        Chunks {
            format: SubtitleFormat::Srt,
            total: 6,
            version: 1,
            bytes: have.to_vec(),
        }
    }

    /// A chunk of that file.
    fn chunk(bytes: &[u8]) -> SubtitleChunk {
        SubtitleChunk {
            format: SubtitleFormat::Srt,
            bytes: bytes.to_vec(),
            total: 6,
            version: 1,
        }
    }

    fn protocol_error(result: Result<(), SdkError>) -> String {
        match result {
            Err(SdkError::Protocol(message)) => message,
            other => panic!("not a protocol error: {other:?}"),
        }
    }

    #[test]
    fn chunks_join_in_order_until_the_total() {
        let mut chunks = chunks(b"");
        chunks.add(chunk(b"abcd")).unwrap();
        assert!(!chunks.complete());
        chunks.add(chunk(b"ef")).unwrap();
        assert!(chunks.complete());
        assert_eq!(chunks.bytes, b"abcdef");
    }

    #[test]
    fn an_empty_subtitle_is_complete_with_its_empty_chunk() {
        let mut chunks = Chunks {
            total: 0,
            ..chunks(b"")
        };
        chunks
            .add(SubtitleChunk {
                total: 0,
                ..chunk(b"")
            })
            .unwrap();
        assert!(chunks.complete());
    }

    /// The server answered a chunk of a longer or a shorter file, and did
    /// not say that the file changed.
    #[test]
    fn a_total_that_changes_between_chunks_fails_the_read() {
        for total in [5, 7] {
            let error = protocol_error(chunks(b"abcd").add(SubtitleChunk {
                total,
                ..chunk(b"e")
            }));
            assert!(error.contains("changed"), "{error}");
        }
    }

    /// A read that would never end: the server says there is more, and
    /// sends none of it.
    #[test]
    fn a_chunk_with_no_bytes_before_the_total_fails_the_read() {
        let error = protocol_error(chunks(b"abcd").add(chunk(b"")));
        assert!(error.contains("no bytes"), "{error}");
    }

    #[test]
    fn a_chunk_that_passes_the_total_fails_the_read() {
        let error = protocol_error(chunks(b"abcd").add(chunk(b"efg")));
        assert!(error.contains("7 bytes"), "{error}");
    }

    /// `ChangeSubtitle` between two chunks: the rest is another subtitle.
    #[test]
    fn a_format_that_changes_between_chunks_fails_the_read() {
        let error = protocol_error(chunks(b"abcd").add(SubtitleChunk {
            format: SubtitleFormat::WebVtt,
            ..chunk(b"ef")
        }));
        assert!(error.contains("changed"), "{error}");
    }

    /// The server answered a chunk of another file of the same length,
    /// and did not say that the file changed.
    #[test]
    fn a_version_that_changes_between_chunks_fails_the_read() {
        let error = protocol_error(chunks(b"abcd").add(SubtitleChunk {
            version: 2,
            ..chunk(b"ef")
        }));
        assert!(error.contains("changed"), "{error}");
    }

    /// A stand-in server that answers four bytes a chunk. Its subtitle is
    /// `files[0]`, and the next of `files` from each request (counted
    /// from 0) that `replaced_at` names: the file was replaced just
    /// before the server read that request. A file's version is its place
    /// in `files`.
    struct Server {
        files: Vec<&'static [u8]>,
        replaced_at: Vec<usize>,
        /// Each request: its offset and version.
        requests: RefCell<Vec<(u64, Option<u64>)>>,
    }

    impl Server {
        fn new(files: &[&'static [u8]], replaced_at: &[usize]) -> Self {
            Server {
                files: files.to_vec(),
                replaced_at: replaced_at.to_vec(),
                requests: RefCell::default(),
            }
        }

        async fn read(&self) -> Result<Subtitle, SdkError> {
            read_whole(self).await
        }
    }

    impl SubtitleChunks for Server {
        async fn chunk(
            &self,
            offset: u64,
            version: Option<u64>,
        ) -> Result<SubtitleChunk, SdkError> {
            let request = self.requests.borrow().len();
            self.requests.borrow_mut().push((offset, version));
            let now = self.replaced_at.iter().filter(|at| **at <= request).count();
            if version.is_some_and(|read| read != now as u64) {
                return Err(SdkError::from_server(
                    spoolframe_protocol::Error::SubtitleChanged,
                ));
            }
            let file = self.files[now];
            let from = (offset as usize).min(file.len());
            let to = (from + 4).min(file.len());
            Ok(SubtitleChunk {
                format: SubtitleFormat::Srt,
                bytes: file[from..to].to_vec(),
                total: file.len() as u64,
                version: now as u64,
            })
        }
    }

    #[tokio::test]
    async fn each_chunk_after_the_first_is_asked_for_with_the_first_one_s_version() {
        let server = Server::new(&[b"abcdefghij"], &[]);
        let subtitle = server.read().await.unwrap();
        assert_eq!(subtitle.bytes, b"abcdefghij");
        assert_eq!(
            *server.requests.borrow(),
            [(0, None), (4, Some(0)), (8, Some(0))]
        );
    }

    /// The file is replaced by another of the same length after its first
    /// chunk is read: the result is the new file whole, and nothing of
    /// the old one.
    #[tokio::test]
    async fn a_subtitle_replaced_between_chunks_is_read_again_from_the_start() {
        let server = Server::new(&[b"aaaaaa", b"bbbbbb"], &[1]);
        let subtitle = server.read().await.unwrap();
        assert_eq!(subtitle.bytes, b"bbbbbb");
        assert_eq!(
            *server.requests.borrow(),
            [(0, None), (4, Some(0)), (0, None), (4, Some(1))]
        );
    }

    /// Replaced during the first read and again during the second: the
    /// read fails, and does not start a third time.
    #[tokio::test]
    async fn a_subtitle_replaced_during_both_reads_fails_the_read() {
        let server = Server::new(&[b"aaaaaa", b"bbbbbb", b"cccccc"], &[1, 3]);
        assert_eq!(server.read().await, Err(SdkError::SubtitleChanged));
        assert_eq!(server.requests.borrow().len(), 4);
    }
}
