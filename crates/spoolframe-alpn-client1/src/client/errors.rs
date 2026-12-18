//! What client/1 tells a device of each service's errors: each error type
//! as the wire's `Error`.

use super::*;

pub(super) fn no_such_download() -> Error {
    Error::NotFound {
        what: "download".into(),
    }
}

/// A download's refusal on the wire (PX-38).
pub(super) fn downloads_error(e: crate::downloads::DownloadError) -> Error {
    use crate::downloads::DownloadError;
    match e {
        DownloadError::Plan(e) => Error::InvalidInput {
            message: e.to_string(),
        },
        DownloadError::NoProfile(name) => Error::NotFound {
            what: format!("profile {name}"),
        },
        DownloadError::Media(e) => {
            tracing::warn!(error = %e, "cannot read a download's media file");
            Error::Unavailable {
                message: "the media file could not be read".into(),
            }
        }
        DownloadError::NotFound => no_such_download(),
        DownloadError::NotReady => Error::DownloadNotReady,
        DownloadError::Open(e) => {
            tracing::warn!(error = %e, "cannot open a download's file");
            Error::Unavailable {
                message: "the download's file could not be read".into(),
            }
        }
        DownloadError::Store(e) => internal(e),
    }
}

/// A pairing relay's refusal on the wire (P7-08).
pub(super) fn relay_error(e: crate::pairing_relay::RelayError) -> Error {
    use crate::pairing_relay::RelayError;
    match e {
        RelayError::NotFound => Error::NotFound {
            what: "pairing request".into(),
        },
        RelayError::Taken | RelayError::WrongAnswer => Error::InvalidInput {
            message: e.to_string(),
        },
        RelayError::Full => Error::RateLimited {
            retry_after_ms: crate::pairing_relay::RELAY_TTL.as_millis() as u64,
        },
    }
}

/// A redemption that made no account, for the client.
pub(super) fn redeem_error(e: crate::invites::RedeemError) -> Error {
    use crate::invites::RedeemError;
    match e {
        RedeemError::Invalid => Error::InviteInvalid,
        RedeemError::Expired => Error::InviteExpired,
        RedeemError::Exhausted => Error::InviteExhausted,
        RedeemError::UsernameTaken => Error::UsernameTaken,
        RedeemError::WrongKind => Error::WrongInviteKind,
        RedeemError::InvalidInput(message) => Error::InvalidInput { message },
        RedeemError::RateLimited { retry_after } => rate_limited(retry_after),
        RedeemError::Store(e) => internal(e),
        RedeemError::Hash(e) => internal(e),
    }
}

/// A password that did not pass, for the client: the same answers at
/// sign-in and wherever else it is asked for.
pub(super) fn login_error(e: LoginError) -> Error {
    match e {
        LoginError::InvalidCredentials => Error::InvalidCredentials,
        LoginError::RateLimited { retry_after } => rate_limited(retry_after),
        LoginError::Internal(e) => {
            tracing::error!(error = %e, "login failed");
            Error::Internal
        }
    }
}

/// `session` and `who`, unless a one-time password opened it.
pub(super) fn unrestricted(session: SessionId, who: Who) -> Result<(SessionId, Who), Error> {
    if who.password_change_only() {
        return Err(Error::PasswordChangeRequired);
    }
    Ok((session, who))
}

pub(super) fn create_invite_error(e: crate::invites::CreateError) -> Error {
    use crate::invites::CreateError;
    use crate::store::invites::InviteError;
    match e {
        CreateError::Invalid(message) => Error::InvalidInput { message },
        CreateError::Invite(e @ InviteError::NotYet(_)) => Error::InvalidInput {
            message: e.to_string(),
        },
        CreateError::Invite(e) => internal(e),
    }
}

/// A passkey not renamed or removed, for the client.
pub(super) fn passkey_error(e: PasskeyError, id: &str) -> Error {
    match e {
        PasskeyError::NoSuchPasskey => Error::NotFound {
            what: format!("passkey {id}"),
        },
        PasskeyError::InvalidName | PasskeyError::Exists => Error::InvalidInput {
            message: e.to_string(),
        },
        PasskeyError::LastSignInMethod => Error::LastSignInMethod,
        PasskeyError::Store(e) => internal(e),
    }
}

/// An app passkey that signed no one in, for the client: as a wrong
/// password is answered. The log has the reason.
pub(super) fn sign_in_error(e: SignInError) -> Error {
    match e {
        SignInError::Refused => Error::InvalidCredentials,
        SignInError::RateLimited { retry_after } => rate_limited(retry_after),
        SignInError::Unavailable(e) | SignInError::Internal(e) => internal(e),
    }
}

/// An app passkey that was not kept, for the client.
pub(super) fn ceremony_error(e: CeremonyError) -> Error {
    match e {
        CeremonyError::NoCeremony | CeremonyError::Refused(_) => {
            tracing::warn!(reason = %e, "app passkey refused");
            Error::InvalidCredentials
        }
        CeremonyError::Passkey(e @ (PasskeyError::InvalidName | PasskeyError::Exists)) => {
            Error::InvalidInput {
                message: e.to_string(),
            }
        }
        CeremonyError::Passkey(e) => internal(e),
        CeremonyError::Unavailable(e) | CeremonyError::Internal(e) => internal(e),
    }
}

/// Why `PairServer` made no pair, for the client (P8-01): the other
/// server's refusal of the code as the invite's own error.
pub(super) fn pair_error(e: crate::federation::PairError) -> Error {
    use crate::federation::PairError;
    use spoolframe_federation::DialError;
    use spoolframe_protocol::federation::PairingRefused;
    let message = e.to_string();
    match e {
        PairError::NotALink | PairError::NoCode | PairError::WrongKind | PairError::Itself => {
            Error::InvalidInput { message }
        }
        PairError::Starting => Error::Unavailable { message },
        PairError::AlreadyPaired => Error::PairingRefused {
            reason: PairingRefused::AlreadyPaired,
        },
        PairError::KeyHeld => Error::PairingRefused {
            reason: PairingRefused::KeyHeld,
        },
        PairError::Dial(DialError::Refused(reason)) => match reason {
            PairingRefused::InviteInvalid => Error::InviteInvalid,
            PairingRefused::InviteExpired => Error::InviteExpired,
            PairingRefused::InviteExhausted => Error::InviteExhausted,
            PairingRefused::WrongInviteKind => Error::WrongInviteKind,
            PairingRefused::RateLimited { retry_after_secs } => {
                rate_limited(Duration::from_secs(retry_after_secs))
            }
            reason => Error::PairingRefused { reason },
        },
        PairError::Dial(_) | PairError::Unexpected(_) => Error::Unavailable { message },
        PairError::Store(e) => internal(e),
    }
}

/// Why a paired server's item got no hints or token, for the client
/// (P8-04). Every play or download of it (a grant, a proxied start, a
/// download prepared or read through this server) is told so here. A
/// paired server that is up, but cannot serve its items now (its own
/// source is down), is offline to the device, as one not reached is
/// (FD-118): no raw refusal text.
pub(super) fn assert_error(e: crate::federation::AssertError) -> Error {
    use crate::federation::AssertError;
    use spoolframe_federation::DialError;
    use spoolframe_protocol::federation::AssertionRefused;
    let message = e.to_string();
    match e {
        AssertError::NotFederated(_) => Error::InvalidInput { message },
        AssertError::NotPaired(_)
        | AssertError::Dial(DialError::NotGranted(AssertionRefused::NotShared)) => {
            Error::NotFound {
                what: "a paired server's item".into(),
            }
        }
        AssertError::Offline
        | AssertError::Dial(DialError::NotGranted(AssertionRefused::Unavailable)) => {
            Error::OriginOffline
        }
        AssertError::NotALocalUser => Error::NotForPortableUsers,
        AssertError::Dial(_) => Error::Unavailable { message },
        AssertError::Store(e) => internal(e),
    }
}

/// Why `ShareLibraries` shared nothing, for the client (P8-03).
pub(super) fn share_error(e: crate::federation::ShareError) -> Error {
    use crate::federation::ShareError;
    let message = e.to_string();
    match e {
        ShareError::NoSuchPeer(_) => Error::NotFound { what: message },
        ShareError::NoSuchLibrary(_) => Error::InvalidInput { message },
        ShareError::Catalog(_) => Error::Unavailable { message },
        ShareError::Store(e) => internal(e),
    }
}

/// A rate-limit reply for a limiter's `wait`: saturating, and never 0 ms,
/// so a client always backs off.
pub(super) fn rate_limited(wait: Duration) -> Error {
    Error::RateLimited {
        retry_after_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX).max(1),
    }
}

/// A PIN that did not pass, for the client: the same answers wherever it
/// was entered.
pub(super) fn pin_error(e: UnlockError) -> Error {
    match e {
        UnlockError::Wrong => Error::InvalidCredentials,
        UnlockError::RateLimited { retry_after } => rate_limited(retry_after),
        UnlockError::Revoked => Error::Unauthenticated,
        UnlockError::Internal(e) => internal(e),
    }
}

/// A subtitle timing refusal as the client sees it (PX-03).
pub(super) fn timing_error(e: crate::subtitle_sync::TimingError) -> Error {
    use crate::subtitle_sync::TimingError;
    match e {
        TimingError::NoSuchTrack(_) => Error::NotFound {
            what: "a subtitle track of this item".into(),
        },
        TimingError::NotExternalText | TimingError::OffsetTooLarge => Error::InvalidInput {
            message: e.to_string(),
        },
        // Its paths go to the log, not to the client.
        TimingError::Io(message) => {
            tracing::warn!(error = %message, "a subtitle's timing could not be changed");
            Error::Unavailable {
                message: "the subtitle could not be read or written".into(),
            }
        }
        TimingError::Store(e) => internal(e),
    }
}

/// Why an item to flush was not found, for the client, naming no id
/// and logging nothing: an item not there and one not served are both
/// not found.
pub(super) fn flush_lookup_error(e: CatalogError) -> Error {
    match e {
        CatalogError::NotFound(_) | CatalogError::ForeignId(_) | CatalogError::NotServed(_) => {
            Error::NotFound {
                what: "that item".into(),
            }
        }
        CatalogError::NotSetUp => Error::NotSetUp,
        _ => Error::Unavailable {
            message: "the library is unavailable".into(),
        },
    }
}

/// A playlist failure as the client sees it (PX-40).
pub(super) fn playlists_error(e: crate::playlists::PlaylistsError) -> Error {
    use crate::playlists::PlaylistsError;
    match e {
        PlaylistsError::NotFound => Error::NotFound {
            what: "playlist".into(),
        },
        PlaylistsError::NoItem(id) => Error::NotFound {
            what: id.to_string(),
        },
        PlaylistsError::ReadOnly => Error::PlaylistReadOnly,
        PlaylistsError::AdminRequired => Error::AdminRequired,
        PlaylistsError::KindNotAllowed(kind) | PlaylistsError::NotLikeable(kind) => {
            Error::KindNotAllowed { kind: kind.into() }
        }
        PlaylistsError::InvalidInput(message) => Error::InvalidInput { message },
        PlaylistsError::Conflict { revision } => Error::PlaylistConflict { revision },
        PlaylistsError::NotAllowed => Error::NotAllowed,
        PlaylistsError::ImageTooLarge => image_too_large(),
        PlaylistsError::ImageUnreadable(why) => {
            tracing::debug!(why, "an uploaded cover was refused");
            Error::ImageUnreadable
        }
        PlaylistsError::Unavailable(message) => Error::Unavailable { message },
        PlaylistsError::Catalog(e) => catalog_error(e),
        PlaylistsError::Store(e) => internal(e),
        PlaylistsError::Io(e) => internal(e),
    }
}

/// A cover past the limits (PX-53), saying them.
pub(super) fn image_too_large() -> Error {
    Error::ImageTooLarge {
        max_bytes: spoolframe_protocol::playlists::MAX_ART_BYTES,
        max_pixels: spoolframe_protocol::playlists::MAX_ART_PIXELS,
    }
}

pub(super) fn watch_error(e: WatchError) -> Error {
    match e {
        WatchError::NotTracked(id) => Error::NotFound {
            what: format!("watch state for {id}"),
        },
        WatchError::Catalog(e) => catalog_error(e),
        WatchError::Store(e) => internal(e),
        WatchError::Busy(_) => Error::Unavailable {
            message: e.to_string(),
        },
    }
}

/// Why a paired server's item could not play through this server (P8-04).
pub(super) fn proxy_error(e: crate::federation::ProxyError) -> Error {
    use crate::federation::ProxyError;
    match e {
        ProxyError::Assert(e) => assert_error(e),
        ProxyError::Origin(e) => e,
    }
}

/// Why a playback's request was refused or failed, on the wire.
pub(super) fn vod_error(e: VodError) -> Error {
    match e {
        VodError::Playback(e) => playback_error(e),
        VodError::RevisionConflict(revision) => Error::RevisionConflict { revision },
        VodError::DeviceFull => Error::Busy,
        VodError::WanStreamsFull { max } => Error::WanStreamsFull { max },
        VodError::CannotPlay(reasons) => Error::CannotPlay { reasons },
        VodError::Invalid(message) => Error::InvalidInput { message },
        VodError::NotFound(what) => Error::NotFound { what },
        VodError::Media(e) => media_error(e),
        VodError::Catalog(e) => catalog_error(e),
        VodError::Watch(e) => watch_error(e),
        VodError::Store(e) => internal(e),
        VodError::Proxy(e) => proxy_error(e),
        VodError::Origin(e) => origin_error(&e),
    }
}

/// A playback, or a read of it, refused, on the wire.
pub(super) fn playback_error(e: PlaybackError) -> Error {
    match e {
        PlaybackError::Refused(refusal) => playback_refusal(refusal),
        PlaybackError::StaleProgress => Error::StaleProgress,
        PlaybackError::Restarted { epoch } => Error::PlaybackRestarted { epoch },
        PlaybackError::Failed(reason) => Error::PlaybackFailed { reason },
        PlaybackError::NotFound(what) => Error::NotFound { what },
        PlaybackError::Unavailable(message) => Error::Unavailable { message },
        PlaybackError::Busy => Error::Busy,
        PlaybackError::TextNotReady { done_percent } => Error::SubtitleNotReady { done_percent },
        PlaybackError::Internal => Error::Internal,
    }
}

/// Why a handle cannot be used, on the wire.
pub(super) fn playback_refusal(refusal: Refusal) -> Error {
    match refusal {
        Refusal::Expired => Error::PlaybackExpired,
        Refusal::Stopped => Error::PlaybackStopped,
        Refusal::SignedOut | Refusal::NotYours => Error::Unauthenticated,
    }
}

/// What the paired server a playback plays from answered (P8-04), as the
/// device is told it: the paired server's own error, which it said in
/// this protocol, unchanged. An origin that is no client/1 server is
/// told by how its playback ended, or as unavailable.
pub(super) fn origin_error(e: &OriginError) -> Error {
    if let Some(answered) = e.detail::<Error>() {
        return answered.clone();
    }
    match e.ended {
        Some(OriginEnd::Expired) => Error::PlaybackExpired,
        Some(OriginEnd::Stopped) => Error::PlaybackStopped,
        Some(OriginEnd::Unauthenticated) => Error::Unauthenticated,
        Some(OriginEnd::Offline) => Error::OriginOffline,
        None => Error::Unavailable {
            message: e.to_string(),
        },
    }
}

/// An item's media, or a subtitle's text, not had, on the wire.
pub(super) fn media_error(e: spoolframe_services::media::MediaError) -> Error {
    use spoolframe_services::media::MediaError;
    match e {
        MediaError::Catalog(e) => catalog_error(e),
        MediaError::Unreadable => Error::Unavailable {
            message: "the media file could not be read".into(),
        },
        MediaError::Store(e) => internal(e),
        MediaError::SubtitleUnreadable => Error::Unavailable {
            message: "the subtitle file could not be read".into(),
        },
        MediaError::SubtitleChanged => Error::SubtitleChanged,
    }
}

/// A picture, or an item's previews, not had or kept, on the wire.
pub(super) fn asset_error(e: spoolframe_services::assets::AssetError) -> Error {
    use spoolframe_services::assets::AssetError;
    match e {
        AssetError::NotFound(what) => Error::NotFound { what },
        AssetError::Catalog(e) => catalog_error(e),
        AssetError::BadSize(size) | AssetError::Artwork(ArtworkError::BadSize(size)) => {
            Error::Malformed {
                message: format!("artwork size {} is not served", size.as_str()),
            }
        }
        AssetError::Artwork(ArtworkError::Catalog(e)) => catalog_error(e),
        AssetError::Artwork(other) => internal(other),
        AssetError::Playlists(e) => playlists_error(e),
        AssetError::ImageTooLarge => image_too_large(),
        AssetError::PreviewsNotReady { done_percent } => Error::PreviewsNotReady { done_percent },
        AssetError::NoPreviews => Error::NoPreviews,
    }
}

/// A download, or an offline sync, refused or failed, on the wire
/// (PX-38).
pub(super) fn download_service_error(e: spoolframe_services::download::DownloadError) -> Error {
    use spoolframe_services::download::DownloadError;
    match e {
        DownloadError::Invalid(message) => Error::InvalidInput { message },
        e @ DownloadError::NotOffered(_) => Error::Unsupported {
            request: e.to_string(),
        },
        DownloadError::NoSuchDownload => no_such_download(),
        DownloadError::Unavailable(message) => Error::Unavailable { message },
        DownloadError::Media(e) => media_error(e),
        DownloadError::Catalog(e) => catalog_error(e),
        DownloadError::Downloads(e) => downloads_error(e),
        DownloadError::Proxy(e) => proxy_error(e),
        DownloadError::Playlists(e) => playlists_error(e),
        DownloadError::Watch(e) => watch_error(e),
        DownloadError::Store(e) => internal(e),
        DownloadError::Read(e) => playback_error(e),
    }
}

/// A session's or a stranger's request refused or failed, on the wire:
/// each as the arm that served it before the service answered it.
pub(super) fn session_error(e: SessionError) -> Error {
    match e {
        SessionError::Unauthenticated => Error::Unauthenticated,
        SessionError::InvalidCredentials => Error::InvalidCredentials,
        SessionError::Invalid(message) => Error::InvalidInput { message },
        SessionError::NotFound(what) => Error::NotFound { what },
        SessionError::Unsupported(request) => Error::Unsupported { request },
        SessionError::Unavailable(message) => Error::Unavailable { message },
        SessionError::RateLimited(wait) => rate_limited(wait),
        SessionError::NotForPortableUsers => Error::NotForPortableUsers,
        SessionError::AdminRequired => Error::AdminRequired,
        SessionError::RecentSignInRequired => Error::RecentSignInRequired,
        SessionError::NoPassword => Error::NoPassword,
        SessionError::LastAdmin => Error::LastAdmin,
        SessionError::PortableIdTaken => Error::PortableIdTaken,
        SessionError::TieChallengeExpired => Error::TieChallengeExpired,
        SessionError::DeviceSignInDenied => Error::DeviceSignInDenied,
        SessionError::DeviceSignInExpired => Error::DeviceSignInExpired,
        SessionError::Pin(e) => pin_error(e),
        SessionError::Login(e) => login_error(e),
        SessionError::SignIn(e) => sign_in_error(e),
        SessionError::Ceremony(e) => ceremony_error(e),
        SessionError::Passkey { error, id } => passkey_error(error, &id),
        SessionError::Redeem(e) => redeem_error(e),
        SessionError::Relay(e) => relay_error(e),
        SessionError::CreateInvite(e) => create_invite_error(e),
        SessionError::Pair(e) => pair_error(e),
        SessionError::Assert(e) => assert_error(e),
        SessionError::Share(e) => share_error(e),
        SessionError::Proxy(e) => proxy_error(e),
        SessionError::Catalog(e) => catalog_error(e),
        SessionError::Store(e) => internal(e),
        SessionError::Internal(e) => internal(e),
    }
}

/// A catalog request refused or failed, on the wire: each as the arm
/// that served it before the service answered it.
pub(super) fn catalog_service_error(
    e: spoolframe_services::catalog_service::CatalogServiceError,
) -> Error {
    use crate::playlists::plex_import::ImportError;
    use spoolframe_services::catalog_service::CatalogServiceError;
    match e {
        CatalogServiceError::Invalid(message) => Error::InvalidInput { message },
        CatalogServiceError::NotFound(what) => Error::NotFound { what },
        CatalogServiceError::Unsupported(request) => Error::Unsupported { request },
        CatalogServiceError::NotSetUp => Error::NotSetUp,
        CatalogServiceError::AdminRequired => Error::AdminRequired,
        CatalogServiceError::NotForPortableUsers => Error::NotForPortableUsers,
        CatalogServiceError::RateLimited(wait) => rate_limited(wait),
        CatalogServiceError::Unavailable(message) => Error::Unavailable { message },
        CatalogServiceError::Catalog(e) => catalog_error(e),
        CatalogServiceError::FlushLookup(e) => flush_lookup_error(e),
        CatalogServiceError::Watch(e) => watch_error(e),
        CatalogServiceError::Playlists(e) => playlists_error(e),
        CatalogServiceError::Store(e) => internal(e),
        CatalogServiceError::Media(e) => media_error(e),
        CatalogServiceError::SubtitleDownload(e) => download_error(e),
        CatalogServiceError::Timing(e) => timing_error(e),
        CatalogServiceError::PlayFrom(e) => match e {
            crate::federation::PlayFromError::NoTitle(_) => Error::InvalidInput {
                message: e.to_string(),
            },
            crate::federation::PlayFromError::NoSuchServer(_) => Error::NotFound {
                what: e.to_string(),
            },
            crate::federation::PlayFromError::Store(e) => internal(e),
        },
        CatalogServiceError::ServerRow(e) => match e {
            crate::federation::ServerRowError::NoSuchServer(_) => Error::NotFound {
                what: e.to_string(),
            },
            crate::federation::ServerRowError::Store(e) => internal(e),
        },
        CatalogServiceError::PlexImport(e) => match e {
            ImportError::NotLinked => Error::NotFound {
                what: "a linked Plex account".into(),
            },
            ImportError::Playlists(e) => playlists_error(e),
            ImportError::Sync(e) => {
                tracing::warn!(error = %e, "a Plex playlist import failed");
                Error::Unavailable {
                    message: "Plex could not be read".into(),
                }
            }
        },
        CatalogServiceError::Remote(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of each catalog error. The match names every variant, so a new
    /// one does not build until it is sampled here too.
    fn every_catalog_error() -> Vec<CatalogError> {
        let id = crate::test_support::movie().id().clone();
        let every = vec![
            CatalogError::NotFound("x".into()),
            CatalogError::ForeignId("x".into()),
            CatalogError::NotPlayable(id.clone()),
            CatalogError::MediaFileUnavailable(Box::new(spoolframe_catalog::UnavailableFile {
                id,
                reported: "/a".into(),
                mapping: None,
                local: "/b".into(),
                reason: "gone".into(),
            })),
            CatalogError::Unreachable {
                url: "u".into(),
                call: "c".into(),
                source: "down".into(),
            },
            CatalogError::Backend {
                url: "u".into(),
                call: "c".into(),
                item: None,
                message: "m".into(),
            },
            CatalogError::NotSetUp,
            CatalogError::NotServed("x".into()),
            CatalogError::TooLarge {
                what: "x".into(),
                items: 1,
                bytes: 1,
            },
            CatalogError::CannotBrowse("x".into()),
        ];
        for e in &every {
            match e {
                CatalogError::NotFound(_)
                | CatalogError::ForeignId(_)
                | CatalogError::NotPlayable(_)
                | CatalogError::MediaFileUnavailable(_)
                | CatalogError::Unreachable { .. }
                | CatalogError::Backend { .. }
                | CatalogError::NotSetUp
                | CatalogError::NotServed(_)
                | CatalogError::TooLarge { .. }
                | CatalogError::CannotBrowse(_) => {}
            }
        }
        every
    }

    /// FD-118: a paired server that is up but refuses an assertion as
    /// unable to serve its items now is `OriginOffline` to the device,
    /// however its play or download reached that refusal: a grant (by the
    /// session), a proxied start, a download prepared or read through
    /// this server.
    #[test]
    fn a_pair_that_cannot_serve_its_items_now_is_offline_on_every_path() {
        use crate::federation::{AssertError, ProxyError};
        use spoolframe_federation::DialError;
        use spoolframe_protocol::federation::AssertionRefused;
        let refused = || AssertError::Dial(DialError::NotGranted(AssertionRefused::Unavailable));
        let told = [
            ("session", session_error(SessionError::Assert(refused()))),
            (
                "grant",
                session_error(SessionError::Proxy(ProxyError::Assert(refused()))),
            ),
            (
                "proxied start",
                vod_error(VodError::Proxy(ProxyError::Assert(refused()))),
            ),
            (
                "download",
                download_service_error(spoolframe_services::download::DownloadError::Proxy(
                    ProxyError::Assert(refused()),
                )),
            ),
        ];
        for (path, told) in told {
            assert_eq!(told, Error::OriginOffline, "{path}");
        }
    }

    /// A flush counts the outcome the client is told (RFC-007): for every
    /// catalog error its lookup or its library's can fail with, the
    /// service's not found and unavailable are the wire's.
    #[test]
    fn a_flush_counts_what_its_failure_tells_the_client() {
        use spoolframe_services::catalog_service::{
            CatalogServiceError, told_not_found, told_unavailable,
        };
        let failures = every_catalog_error()
            .into_iter()
            .map(CatalogServiceError::Catalog)
            .chain(
                every_catalog_error()
                    .into_iter()
                    .map(CatalogServiceError::FlushLookup),
            )
            .chain([CatalogServiceError::NotFound("a library".into())]);
        let mismatched: Vec<String> = failures
            .filter_map(|e| {
                let counted = (told_not_found(&e), told_unavailable(&e));
                let shown = format!("{e:?}");
                let told = match catalog_service_error(e) {
                    Error::NotFound { .. } => (true, false),
                    Error::Unavailable { .. } => (false, true),
                    _ => (false, false),
                };
                (counted != told).then_some(shown)
            })
            .collect();
        assert!(
            mismatched.is_empty(),
            "counted unlike what the client is told: {mismatched:?}"
        );
    }
}
