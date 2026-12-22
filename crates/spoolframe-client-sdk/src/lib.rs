//! The SDK for Spoolframe client apps: it finds and dials servers over
//! Iroh, keeps the saved servers, signs in, and plays media.
//!
//! Start with [`Client::open`], then open a [`Session`] on a saved server.
//! A Rust app uses the SDK directly; an app in another language wraps it
//! through FFI.
//!
//! Licensed MIT OR Apache-2.0, so proprietary apps can link it. It never
//! depends on an AGPL crate.
//!
//! The public surface is concrete types with async methods and owned
//! values, no generics, so a UniFFI layer can wrap it. What the SDK
//! needs from the platform comes in from the app: the [`Device`] and its
//! [`Storage`].
//!
//! Every request has a time limit ([`Timeouts`]); one not answered in time
//! is [`SdkError::TimedOut`]. An app calls [`Client::resume`] when it comes
//! back to the foreground or the device wakes, so connections that died
//! while it was away are dropped before a request waits on one.

// rustc 1.98 (the SDK's MSRV) runs out of query depth at the default 128
// computing the layout of the session's deepest async blocks (the
// catalog view's, through a read's revision retry); later compilers do
// not. Raising it changes nothing in the code built.
#![recursion_limit = "256"]

mod app_links;
mod call_scope;
pub use call_scope::CallScope;
mod catalog_cache;
mod catalog_view;
mod client;
mod connection;
mod crop;
pub use crop::{Backdrop, BackdropCrop, backdrop_crop};
pub mod describe;
mod discovery;
mod downloads;
mod error;
mod experimental;
mod federation;
pub mod gate;
mod home_network;
pub use home_network::at_home;
mod dns_discovery;
mod held;
mod invite_admin;
mod invites;
mod lan_servers;
mod likes;
mod link;
mod link_meter;
mod paired;
pub mod pairing;
mod pairing_relay;
mod perf;
mod phone_sign_in;
mod playlist_cursor;
mod playlist_edits;
pub mod playlists;
mod plays;
pub mod portable;
mod portable_sign_in;
mod profile_events;
mod profile_store;
mod quality;
pub mod queue;
mod reachability;
mod refusals;
mod relay_policy;
mod search_result;
mod server_events;
mod server_lookup;
mod server_sign_ins;
mod servers;
mod session;
mod sign_in_rules;
pub mod storage;
mod subtitle_search;
mod subtitle_sync;
#[cfg(test)]
mod test_fixtures;
#[cfg(any(test, feature = "test-holds"))]
#[doc(hidden)]
pub mod test_holds;
mod watch_events;
pub mod webauthn;
mod whos_watching;

pub use app_links::{AppLink, invite_share_link, is_invite_link, parse_app_link};
pub use catalog_cache::{CacheConfig, CatalogChanged, CatalogChanges, CatalogKey};
pub use catalog_view::{
    AlbumTracks, ItemsSource, LibraryPager, SeasonEpisodes, ShowDetail, ShowTree, WatchScope,
};
pub use client::{
    CONNECTION_WINDOW, Client, ClientOptions, Device, DeviceSignIn, ROUND_RETRY, STREAM_WINDOW,
    ServersWatch, TraceParent, TraceSource, WeakClient, default_features, parse_server_key,
};
pub use connection::Timeouts;
pub use profile_store::{ProfileStore, profile_hash, profile_hash_as_spelled};
pub use server_sign_ins::{ServerSignIn, ServerSignIns};
pub use sign_in_rules::{
    AddressClass, PASSWORD_MIN, PIN_MAX_DIGITS, PIN_MIN_DIGITS, PasswordProblem, Pin, PinFailure,
    PinRefusal, address_class, password_problem,
};
pub use whos_watching::{
    LastProfile, LaunchTarget, PairedSignIn, ProfileOpens, WatchingProfile, WhosWatching,
};
// Downloads for offline viewing, and their wire types.
pub use downloads::{
    AddonFormat, AddonKind, AddonState, DownloadAddon, DownloadTrack, DownloadTrackSource,
};
pub use downloads::{
    AppState, DownloadEvent, DownloadPhase, DownloadSpace, Downloads, LocalArtwork, LocalDownload,
    LocalWatch, RunCancel, RunEnd, ShownDownloadEvents, SyncedWatch, WATCHED_NEAR_END,
};
pub use downloads::{
    Applied, BatchStart, ChildPlan, DownloadAction, DownloadLibrary, DownloadList, DownloadedShow,
    DownloadsHere, FailedChild, ProfileHere, REFRESH_EVERY, RefreshMissed, RefreshReport,
    RunProgress, RunTally, SkipReason, SkippedChild, UNITS_PER_DOWNLOAD,
};
// Music offline, and its wire types.
pub use dns_discovery::{DomainLookup, TxtError, TxtLookup};
pub use downloads::{
    AlbumTrack, CacheSpace, DEFAULT_CACHE_MAX_BYTES, DownloadSettings, MusicDownload, MusicPhase,
    MusicQuality, MusicSynced, MusicTarget, NetworkKind, OfflineAlbum, OfflineArtist, OfflineMark,
    OfflineMusic, OfflinePlaylist, OfflinePlaylistEntry, OfflineTrack, SyncedPlay, TrackOnDevice,
};
pub use error::{DnsFailure, ErrorKind, LookupFailure, SdkError};
pub use experimental::{Experimental, HttpPlayback, HttpPlaybackRefusal};
pub use gate::{Gate, Invited, On};
pub use invite_admin::{
    InviteCreator, InviteKind, InviteOrigin, InviteSpec, InviteSummary, MintedInvite,
};
pub use invites::{
    InviteInfo, InviteLookup, InviteNext, InviteOutcome, InviteRefusal, PortableInviteRedeemed,
    invite_next, parse_code,
};
pub use lan_servers::LanServerInfo;
pub use link::{ConnectionPath, ConnectionState, SignOutWatch, StateWatch};
pub use link_meter::LinkMeter;
pub use server_lookup::ServerLookup;
pub use spoolframe_protocol::downloads::{
    AddonAudio, AddonSubtitle, DownloadAddonOptions, DownloadFailure, DownloadFile,
    DownloadOptionsInfo, DownloadSource, DownloadState, DownloadTracks, FailureRemedy, FileTracks,
    LeftOutSubtitle, OfflineWatchOutcome, OriginalDownload,
};
// Diagnostics sent to the server (`On<Diagnostics>`), and their limits.
pub use spoolframe_protocol::diagnostics::{self, DiagnosticsReport};
pub use spoolframe_protocol::federation::{PairingRefused, PeerServer};
pub use spoolframe_protocol::{Feature, Features, NextMode};
// The ids the SDK's calls and records take, so an app needs no
// dependency of its own on the protocol crate to name them.
pub use spoolframe_protocol::{
    DownloadId, EndpointKey, InviteId, PlaylistId, SessionId, SubtitleDownloadId, UserId,
};
// Pairing a guest onto this device by QR code.
pub use pairing::{Connected, Paired, Pairing, PairingError, PairingOffer};
// Signing a TV in with a phone, by the same QR code.
pub use held::{HeldOffer, HeldPairing, HeldPhoneSignIn, HeldSignIn, HoldEnd};
pub use phone_sign_in::{
    ChoiceProfile, PhoneConnected, PhoneSignIn, SignInChoice, SignInFailure, SignInOffer,
    SignInOfferOutcome, SignInOfferResult,
};
pub use spoolframe_protocol::invite::InviteLinkKind;
pub use spoolframe_protocol::next_up::BlockedShow;
pub use spoolframe_protocol::pairing::PairedServer;
// Whose each rating is (`spoolframe:rating-sources`), on `MergeFacts`.
pub use spoolframe_protocol::recently_played::{
    self, PlaySource, RecentCard, RecentMoviesMode, RecentMusicMode, RecentShowsMode,
    RecentlyPlayedPreferences,
};
pub use spoolframe_types::{RatingProvider, RatingScale, RatingSource, RatingState};
// Portable identities and their device credentials.
pub use federation::{
    DIRECT_DIAL, LibrariesChanged, RemoteDownload, RemoteMode, RemotePlayback, ServerRef,
};
pub use likes::{LikeCache, Pending};
pub use paired::{LibraryDiff, LibraryGroup, PairedServers, ServerOf, SharingServer, Unshared};
pub use pairing_relay::{RelayAnswer, RelayOffer, RelayPairing};
pub use playlist_cursor::{PlayFrom, PlaylistCursor, PlaylistSource, UpNext, UpNextNote};
pub use playlist_edits::{Edited, PLAYLIST_PAGE};
pub use playlists::{PlaylistChange, PlaylistEdited, PlaylistEvent, PlaylistList, PlaylistUpdate};
pub use portable::{
    CredentialError, CredentialId, DevicePublicKey, GuestPairing, GuestServer, HANDLE_LEN,
    IdentityGenesis, IdentityRecord, KeyAssertion, MAX_IDENTITY_NAME, PORTABLE_RP, PhraseError,
    Portable, PortableIdentity, PortableIdentityState, PortableRoot, PortableUserId,
    RecoveryPhrase, RevokedKey, RootKey, RootLocation, RootRegistration, RootSet, RootSignature,
    RootSigner, RootSyncRefused, Roots, SecurityKey, SecurityKeyError, SoftSecurityKey, StateError,
    TieProof, UserDeviceCredential, WebAuthnError,
};
pub use profile_events::{OwnProfileEvents, ProfileChange, ProfileEvent, SessionEndReason};
pub use quality::NotAQuality;
pub use reachability::{
    DialReport, DialStage, KnownPath, LivePath, LookupOutcome, LookupResult, PathKind,
    Reachability, SavedAddr, iso_utc,
};
pub use spoolframe_protocol::federation::{RemoteGranted, RemoteHints};
pub use subtitle_sync::SubtitleTimingEvent;
pub use watch_events::WatchEvent;
// Playlists' wire types, as the calls take and return them.
pub use servers::{ServerEntry, display_host};
pub use session::{
    ActiveProfile, Chunk, ChunkStream, ConversionDelivery, DeviceRef, ItemDetail, ItemsPage, Plan,
    Playback, PlaybackAudio, PlaybackChange, PlaybackOptions, PlaybackQuality, ProfileSignIn,
    Reauth, SavedProfile, Session, SignInMethod, Subtitle,
};
pub use spoolframe_protocol::playlists::{
    Builtin, EntryId, ItemKind, Kinds, Liked, PinNote, PinNoteReason, PlaySettings, PlaylistEdit,
    PlaylistEntry, PlaylistNext, PlaylistOwnerKind, PlaylistPage, PlaylistRef, PlaylistShare,
    PlaylistSummary, PlexImport, PlexImported, PlexUnmapped, Repeat, ShareCandidate,
    ShareCandidatePage, UserKind, Visibility,
};
// The wire types the calls take and return, so an app needs only the SDK.
pub use spoolframe_protocol::{
    AddressNetwork, ArtworkFace, ArtworkSize, AudioAction, BitmapSubtitles, ChosenTracks,
    ConvertedAudio, ConvertedSubtitle, ConvertedVideo, DeviceAddress, DeviceInfo,
    DeviceSignInRequest, HomeScreen, MAX_READ, ManifestKind, PinProof, PinState, PlannedAudio,
    PlannedSubtitle, PlaybackHandle, PlaybackPlan, PlexLink, PlexSyncSummary, PortableTie,
    PreviewTile, Previews, Quality, Rung, SearchCounts, SearchGroup, SearchRequest, SearchResults,
    SeenPath, SeenPathKind, Selection, SessionInfo, SubtitleAction, SubtitleDelivery, TopResult,
    TrackPreferencesInfo, TrackReason, TrustedProfile, UserSummary,
};
// A plan as an info panel shows it ([`PlaybackPlan::summary`]).
pub use spoolframe_protocol::{
    AudioSummary, PlanKind, PlanSummary, SubtitleHow, SubtitleSummary, VideoSummary,
};
// Experimental federation: a search's hits and a title's copies.
pub use spoolframe_protocol::{
    Copies, HiddenUnder, PlayFromChoice, SearchHit, SearchResult, TitleCopy,
};
// One server's events for a connection banner.
pub use server_events::{ServerEvent, ServerEvents};
// One kind of result for both searches.
pub use search_result::search_results;
// What a TV features from Home ([`HomeScreen::featured`]).
pub use spoolframe_protocol::{Featured, FeaturedLimits, FeaturedRow};
// Passkeys in the app: the raw WebAuthn bytes the platform's
// passkey API takes and gives. The relying party is each server's own,
// named in the request. `LEGACY_APP_RP_ID` marks passkeys made for a
// shared relying party; they sign in nowhere.
pub use spoolframe_protocol::{
    FinishPasskeyRegistration, FinishPasskeySignIn, LEGACY_APP_RP_ID, MAX_NAME_CHARS,
    PasskeyCreation, PasskeyInfo, PasskeyRequest, ServerId, fit_name,
};
// Fingerprints for the "Server identity changed" alert.
pub use spoolframe_protocol::fingerprint;
// Sign-in codes and the links their QR codes carry.
pub use spoolframe_protocol::device_sign_in;
// Invite links: the codec, for an app that makes or checks one.
pub use spoolframe_protocol::invite;
pub use spoolframe_types as types;
pub use storage::{MemoryStorage, Storage, StorageError};

#[cfg(feature = "uniffi")]
mod uniffi_types;
#[cfg(feature = "uniffi")]
uniffi::setup_scaffolding!();

mod managed;
mod markers;
pub use markers::{
    MarkerAction, MarkerOffer, MarkerOptions, MarkerTracker, Markers, SKIP_END_MARGIN, UNDO_WINDOW,
    UP_NEXT_LEAD, UP_NEXT_MIN_LENGTH, credits_start,
};
pub mod tracks;
mod unreached;
pub use managed::seek_gate::SeekGate;
pub use managed::{
    Ended, ManagedPlayback, Place, PlaybackBackend, PlaybackEvent, PlaybackShare, PlaybackStopped,
    PlayerSession, PlayerState, Reacquire, Replan, RestartCause, SegmentStream, ShareWatch,
    SubtitleFile, WeakPlayback, moves_player,
};
pub mod driver;
pub use driver::{LocalController, LocalSpawn, PlaybackController, PlaybackDriver};
mod profile_scope;
pub use profile_scope::{ProfileScope, ProfileToken};

#[cfg(feature = "media-readers")]
pub mod progressive;
#[cfg(feature = "media-readers")]
pub mod reader;
#[cfg(all(test, feature = "media-readers"))]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod reader_tests;
