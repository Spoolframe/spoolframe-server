//! How client/1 handles each request, by its kind: one exhaustive table
//! ([`class`]). Every request is placed here on purpose. A request the
//! protocol adds is a new `RequestKind`, which fails to build until it is
//! given its class. The classifiers before it were wildcard matches,
//! which gave a new request whatever their wildcard said.
//!
//! What needs a request's fields (its playback's handle, its item) is
//! read by the extractors beside the dispatch, which keep a wildcard as
//! `Request` is `#[non_exhaustive]`. `request_classes.rs` (spoolframe-server)
//! holds them to the classes ([`crate::client::extractors_disagree`]).

use spoolframe_protocol::{PlaybackHandle, Request, RequestKind};
use spoolframe_services::operations::Pool;

use crate::remote_sessions::RemoteAsk;

/// Where a request's hidden-library scope (P9-12) is entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// By the catalog service, from the caller (RFC-016 §3.9): the arms
    /// that call [`spoolframe_services::catalog_service`].
    Catalog,
    /// By the playback service, from the caller (RFC-016 §3.9): the arms
    /// that call [`spoolframe_services::vod`].
    Vod,
    /// Here, around the request's whole answer.
    Here,
}

/// Which code answers a signed-in request: one module per service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    /// Answered before any session (or not known): never by the
    /// signed-in answers.
    PreAuth,
    /// The account's own: its profile, PIN, passkeys, password, devices
    /// and sessions.
    Account,
    /// The catalog's: browsing, playlists, watch state, subtitles' timing.
    Catalog,
    /// A playback's.
    Vod,
    /// The paired servers' (P8).
    Federation,
    /// Other devices' sign-ins, ties and invites.
    Devices,
    /// Downloads and what is kept offline.
    Downloads,
}

/// Whether a request is given up when its asker stops waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Abandon {
    /// A catalog read: it changes nothing, so no one misses its end.
    WhenUnwaited,
    RunToEnd,
}

/// The rate budget a request draws on before it is answered (PX-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Budget {
    /// The strangers' sign-in budget (PX-10; P6-01, P7-05, P7-06, P7-08):
    /// the sign-ins a stranger makes, and the public identity data,
    /// pairing codes and play tokens guessed only at that rate. Each is
    /// also in the anonymous sign-in pool, [`Pool::SignIn`].
    Strangers,
    None,
}

/// What a request's outcome may take, reserved while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reserve {
    /// `Done`, a session, a code or an error.
    Small,
    /// A passkey ceremony's options.
    Ceremony,
    /// A whole frame: a playback's reply carries a plan and its tracks.
    Outcome,
}

/// How long a request's outcome is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Briefly: a progress report. A player sends them all the time, and
    /// a report held to its expiry counts against everything else its user
    /// does; the next one says the same and more, and its sequence keeps
    /// one from applying twice, so only a retry after a lost reply needs
    /// it.
    Briefly,
    /// As long as its pool keeps outcomes.
    Normally,
}

/// Whether a request needs a platform with downloads (PX-38, PX-51).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadsGate {
    None,
    /// Always.
    Offered,
    /// Unless a paired server asks for its user's device (P8-07), which
    /// names the device's platform with the request.
    OfferedUnlessRemote,
    /// And of this server's own items only: a download add-on.
    OwnItemsOffered,
}

/// Whether a request sets a paired server's rows or progress, only with
/// the experimental `federation` feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rows {
    Federated,
    Any,
}

/// What of a request's fields the extractors read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Carries {
    Nothing,
    /// A playback's handle (`playback_of`).
    Handle,
    /// An item whose subtitle timings it hears of (`subtitle_heard`).
    SubtitleItem,
}

/// How client/1 handles one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestClass {
    pub scope: Scope,
    pub service: Service,
    pub abandon: Abandon,
    /// The pool its operation is held in: [`Pool::SignIn`] for the
    /// sign-ins a stranger makes only with a token from the bucket all
    /// strangers share ([`Budget::Strangers`]), which the bucket's rate
    /// keeps from filling theirs; [`Pool::Device`] for those that draw on
    /// no rate limit and are held by what they wait on (a device's few
    /// pending sign-ins, each waited on once at a time, a trusted device's
    /// resume, P7-08's collect); [`Pool::SignedIn`] for any other, made
    /// with a session.
    pub pool: Pool,
    pub budget: Budget,
    pub reserve: Reserve,
    pub keep: Keep,
    pub downloads: DownloadsGate,
    pub rows: Rows,
    pub carries: Carries,
}

/// A signed-in request with nothing special about it: the catalog's, as
/// most are.
const SIGNED_IN: RequestClass = RequestClass {
    scope: Scope::Here,
    service: Service::Catalog,
    abandon: Abandon::RunToEnd,
    pool: Pool::SignedIn,
    budget: Budget::None,
    reserve: Reserve::Small,
    keep: Keep::Normally,
    downloads: DownloadsGate::None,
    rows: Rows::Any,
    carries: Carries::Nothing,
};

/// Every request placed: no wildcard, so a request the protocol adds does
/// not build until it is given its class here.
pub(crate) const fn class(kind: RequestKind) -> RequestClass {
    use RequestKind as K;
    match kind {
        K::Hello | K::AuthMethods | K::Ping | K::TrustedProfiles | K::Unknown => RequestClass {
            service: Service::PreAuth,
            ..SIGNED_IN
        },
        K::LoginPassword
        | K::FinishPasskeySignIn
        | K::RedeemInvite
        | K::RedeemInviteWithPasskey
        | K::LookupInvite
        | K::BeginPortableSignIn
        | K::FinishPortableSignIn
        | K::RedeemPortableInvite
        | K::IdentityRecord
        | K::IdentityRecordByHandle
        | K::OfferPairing
        | K::FetchPairing
        | K::AnswerPairing
        | K::RedeemPlayToken => RequestClass {
            service: Service::PreAuth,
            pool: Pool::SignIn,
            budget: Budget::Strangers,
            ..SIGNED_IN
        },
        K::ActivateProfile
        | K::WhoAmI
        | K::Logout
        | K::ListSessions
        | K::SetPin
        | K::ClearPin
        | K::UnlockProfile
        | K::ListDevices
        | K::FinishPasskeyRegistration
        | K::ListPasskeys
        | K::RenamePasskey
        | K::RemovePasskey
        | K::ConfirmPassword
        | K::ChangePassword
        | K::FinishConfirmPasskey
        | K::GetPlexLink
        | K::SetPinRequired
        | K::SetDeviceTrust
        | K::ForgetDevice
        | K::SendDiagnostics => RequestClass {
            service: Service::Account,
            ..SIGNED_IN
        },
        K::PlaybackProgressSequence
        | K::StopPlayback
        | K::PlaybackRevision
        | K::GetManifest
        | K::ReadSubtitle
        | K::ReadSubtitleSegment
        | K::HttpPlaybackUrl => RequestClass {
            scope: Scope::Vod,
            service: Service::Vod,
            carries: Carries::Handle,
            ..SIGNED_IN
        },
        K::BeginDeviceSignIn | K::AwaitDeviceSignIn | K::ResumeProfile | K::CollectPairing => {
            RequestClass {
                service: Service::PreAuth,
                pool: Pool::Device,
                ..SIGNED_IN
            }
        }
        K::BeginPasskeySignIn | K::BeginInvitePasskey => RequestClass {
            service: Service::PreAuth,
            pool: Pool::SignIn,
            budget: Budget::Strangers,
            reserve: Reserve::Ceremony,
            ..SIGNED_IN
        },
        K::Libraries | K::Items | K::ItemFilterValues | K::Search | K::Home => RequestClass {
            scope: Scope::Catalog,
            abandon: Abandon::WhenUnwaited,
            ..SIGNED_IN
        },
        K::Item
        | K::NextEpisode
        | K::ShowNext
        | K::EpisodeOrder
        | K::ShowEpisodes
        | K::SetEpisodeOrder
        | K::PersonItems
        | K::MarkWatched
        | K::MarkUnwatched
        | K::HideFromContinueWatching
        | K::UnhideFromContinueWatching
        | K::HideShowFromNextUp
        | K::UnhideShowFromNextUp
        | K::BlockShowFromNextUp
        | K::UnblockShowFromNextUp
        | K::ShowsBlockedFromNextUp
        | K::GetTrackPreferences
        | K::SetTrackPreferences
        | K::SetTrackOverride
        | K::ClearTrackOverride
        | K::ListPlaylists
        | K::GetPlaylist
        | K::CreatePlaylist
        | K::UpdatePlaylist
        | K::EditPlaylist
        | K::DeletePlaylist
        | K::PinPlaylist
        | K::UnpinPlaylist
        | K::PlayPlaylist
        | K::NextInPlaylist
        | K::UpcomingInPlaylist
        | K::SetPlaylistSettings
        | K::ImportPlexPlaylists
        | K::DismissPinNotes
        | K::Like
        | K::Unlike
        | K::ListShareCandidates
        | K::RecentlyPlayed
        | K::RemovePlaylistArt
        | K::SearchSubtitles
        | K::DownloadSubtitle
        | K::RemoveSubtitleDownload
        | K::RecentlyPlayedRow
        | K::RecentlyPlayedPreferences
        | K::SetRecentlyPlayedPreferences
        | K::FlushCatalog => RequestClass {
            scope: Scope::Catalog,
            ..SIGNED_IN
        },
        K::Tracks | K::SyncSubtitle | K::UseOriginalSubtitleTiming | K::SetSubtitleOffset => {
            RequestClass {
                scope: Scope::Catalog,
                carries: Carries::SubtitleItem,
                ..SIGNED_IN
            }
        }
        K::PlaybackPlan => RequestClass {
            scope: Scope::Vod,
            service: Service::Vod,
            ..SIGNED_IN
        },
        K::StartPlayback => RequestClass {
            scope: Scope::Vod,
            service: Service::Vod,
            reserve: Reserve::Outcome,
            carries: Carries::SubtitleItem,
            ..SIGNED_IN
        },
        K::SeekPlayback | K::ChangeSubtitle | K::ChangeAudio | K::ChangeQuality => RequestClass {
            scope: Scope::Vod,
            service: Service::Vod,
            reserve: Reserve::Outcome,
            carries: Carries::Handle,
            ..SIGNED_IN
        },
        K::BeginPasskeyRegistration | K::BeginConfirmPasskey => RequestClass {
            service: Service::Account,
            reserve: Reserve::Ceremony,
            ..SIGNED_IN
        },
        K::LookupDeviceSignIn
        | K::ApproveDeviceSignIn
        | K::DenyDeviceSignIn
        | K::TieBegin
        | K::TieFinish
        | K::Untie
        | K::CreateInvite
        | K::ListInvites
        | K::RevokeInvite
        | K::LeaveServer
        | K::OfferDeviceSignIn => RequestClass {
            service: Service::Devices,
            ..SIGNED_IN
        },
        K::GetPreviews => SIGNED_IN,
        K::UpdatePlaybackProgress => RequestClass {
            scope: Scope::Vod,
            service: Service::Vod,
            keep: Keep::Briefly,
            carries: Carries::Handle,
            ..SIGNED_IN
        },
        K::UpdateWatchProgress => RequestClass {
            scope: Scope::Catalog,
            keep: Keep::Briefly,
            rows: Rows::Federated,
            ..SIGNED_IN
        },
        K::SavePosition => RequestClass {
            scope: Scope::Catalog,
            keep: Keep::Briefly,
            ..SIGNED_IN
        },
        K::PairServer | K::ShareLibraries | K::RemoteHints | K::RemoteGrant => RequestClass {
            service: Service::Federation,
            ..SIGNED_IN
        },
        K::SetServerRow | K::SetPlayFrom => RequestClass {
            scope: Scope::Catalog,
            rows: Rows::Federated,
            ..SIGNED_IN
        },
        K::DownloadOptions
        | K::PrepareDownload
        | K::DownloadStatus
        | K::CancelDownload
        | K::SyncOfflineWatch => RequestClass {
            service: Service::Downloads,
            downloads: DownloadsGate::OfferedUnlessRemote,
            ..SIGNED_IN
        },
        K::MusicDownloadChanges | K::SyncOfflinePlays => RequestClass {
            service: Service::Downloads,
            downloads: DownloadsGate::Offered,
            ..SIGNED_IN
        },
        K::DownloadAddonOptions | K::ReadTrackSubtitle | K::PrepareAudioAddon => RequestClass {
            service: Service::Downloads,
            downloads: DownloadsGate::OwnItemsOffered,
            ..SIGNED_IN
        },
    }
}

/// `request`'s class.
pub(crate) const fn of(request: &Request) -> RequestClass {
    class(request.kind())
}

/// The item whose subtitle timings a request makes its connection hear
/// of (PX-03), once the request is served: its tracks asked, or one of
/// its subtitles played, synced or offset.
pub(super) fn subtitle_heard(request: &Request) -> Option<&spoolframe_types::MediaId> {
    match request {
        Request::Tracks { id }
        | Request::StartPlayback { id, .. }
        | Request::SyncSubtitle { id, .. }
        | Request::UseOriginalSubtitleTiming { id, .. }
        | Request::SetSubtitleOffset { id, .. } => Some(id),
        _ => None,
    }
}
/// The item of a download add-on `request` asks for. Download add-ons,
/// on the same platforms, and of this server's own items only: a paired
/// server's would be planned and read there, which its proxy does not do
/// (yet).
pub(super) fn addon_item(request: &Request) -> Option<&spoolframe_types::MediaId> {
    match request {
        Request::DownloadAddonOptions { id }
        | Request::ReadTrackSubtitle { id, .. }
        | Request::PrepareAudioAddon { id, .. } => Some(id),
        _ => None,
    }
}
/// The playback `request` is about, if it is about one.
pub(super) fn playback_of(request: &Request) -> Option<&PlaybackHandle> {
    match request {
        Request::UpdatePlaybackProgress { handle, .. }
        | Request::ChangeSubtitle { handle, .. }
        | Request::ChangeAudio { handle, .. }
        | Request::ChangeQuality { handle, .. }
        | Request::SeekPlayback { handle, .. }
        | Request::StopPlayback { handle }
        | Request::PlaybackProgressSequence { handle }
        | Request::PlaybackRevision { handle }
        | Request::GetManifest { handle, .. }
        | Request::ReadSubtitle { handle, .. }
        | Request::ReadSubtitleSegment { handle, .. }
        | Request::HttpPlaybackUrl { handle } => Some(handle),
        _ => None,
    }
}
/// What a paired server's token's session asks with `request`, as
/// client/1 names it (RFC-016 §3.4): `None` for every request such a
/// session may not make, refused as `Unauthenticated`, so one the
/// protocol adds later is refused until it is listed here.
#[doc(hidden)]
pub fn remote_ask(request: &Request) -> Option<RemoteAsk<'_>> {
    Some(match request {
        Request::StartPlayback { id, .. } => RemoteAsk::Start(id),
        Request::SyncSubtitle { id, .. }
        | Request::UseOriginalSubtitleTiming { id, .. }
        | Request::SetSubtitleOffset { id, .. } => RemoteAsk::SubtitleTiming(id),
        Request::UpdatePlaybackProgress { .. }
        | Request::ChangeSubtitle { .. }
        | Request::ChangeAudio { .. }
        | Request::ChangeQuality { .. }
        | Request::SeekPlayback { .. }
        | Request::StopPlayback { .. }
        | Request::PlaybackProgressSequence { .. }
        | Request::PlaybackRevision { .. }
        | Request::GetManifest { .. }
        | Request::ReadSubtitle { .. }
        | Request::ReadSubtitleSegment { .. } => RemoteAsk::Playback,
        Request::DownloadOptions { id, .. } => RemoteAsk::DownloadOptions(id),
        Request::PrepareDownload { id, .. } => RemoteAsk::PrepareDownload(id),
        Request::DownloadStatus { .. } => RemoteAsk::DownloadStatus,
        Request::CancelDownload { .. } => RemoteAsk::CancelDownload,
        Request::Logout => RemoteAsk::Logout,
        _ => return None,
    })
}
