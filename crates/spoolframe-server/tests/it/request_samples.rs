//! One of each `Request` the protocol has, and the variants its source
//! declares: what the tables over every request (`remote_matrix`,
//! `request_classes`) are made of and held complete by.

use std::collections::BTreeSet;

use spoolframe_protocol::portable::RootSignature;
use spoolframe_protocol::*;
use spoolframe_types::{LibraryId, MediaId, MediaKind, Namespace, PersonId};

const MESSAGES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../spoolframe-protocol/src/messages.rs"
));
pub(crate) fn item(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Movie, key).unwrap()
}

pub(crate) fn own() -> MediaId {
    item("1")
}

fn handle() -> PlaybackHandle {
    PlaybackHandle("h".into())
}

fn signature() -> RootSignature {
    RootSignature::Ed25519(ed25519_dalek::Signature::from_bytes(&[0; 64]))
}

fn device_key() -> DevicePublicKey {
    let key = ed25519_dalek::SigningKey::from_bytes(&[2; 32]).verifying_key();
    DevicePublicKey::from_bytes(key.to_bytes()).unwrap()
}

fn credential() -> UserDeviceCredential {
    UserDeviceCredential {
        user: PortableUserId::from_bytes([1; 32]).unwrap(),
        device_key: device_key(),
        serial: 1,
        issued_at: 0,
        expires_at: 1,
        signature: signature(),
        root: None,
        genesis: None,
    }
}

fn portable_sign_in() -> PortableSignIn {
    PortableSignIn {
        credential: credential(),
        proof: ed25519_dalek::Signature::from_bytes(&[0; 64]),
        states: Vec::new(),
        display_name: None,
    }
}

fn passkey_assertion() -> FinishPasskeySignIn {
    FinishPasskeySignIn {
        credential_id: vec![1],
        authenticator_data: vec![2],
        client_data_json: vec![3],
        signature: vec![4],
        user_handle: None,
    }
}

fn passkey_registration() -> FinishPasskeyRegistration {
    FinishPasskeyRegistration {
        credential_id: vec![1],
        attestation_object: vec![2],
        client_data_json: vec![3],
        name: "key".into(),
    }
}

fn relay_code() -> pairing::RelayCode {
    pairing::RelayCode::from_random([0; pairing::RELAY_CODE_LEN])
}

pub(crate) fn library() -> LibraryId {
    LibraryId::new(Namespace::Plex, "1").unwrap()
}

/// One of each `Request`, every item it names being `id`.
pub(crate) fn samples(id: &MediaId) -> Vec<Request> {
    let id = || id.clone();
    vec![
        Request::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            client_version: "1".into(),
            platform: spoolframe_types::Platform::Linux,
            device_name: None,
            capabilities: None,
            experimental: Vec::new(),
            features: Features::default(),
            language: None,
        }),
        Request::AuthMethods,
        Request::LoginPassword(LoginPassword {
            username: "ann".into(),
            password: "pw".into(),
            remember: false,
        }),
        Request::Ping,
        Request::ActivateProfile,
        Request::PlaybackProgressSequence { handle: handle() },
        Request::BeginDeviceSignIn { remember: false },
        Request::AwaitDeviceSignIn {
            request: "r".into(),
        },
        Request::BeginPasskeySignIn { username: None },
        Request::FinishPasskeySignIn {
            signed: passkey_assertion(),
            remember: false,
        },
        Request::TrustedProfiles,
        Request::ResumeProfile {
            user_id: "u".into(),
        },
        Request::RedeemInvite(RedeemInvite {
            code: "c".into(),
            username: "ann".into(),
            display_name: None,
            password: "pw".into(),
        }),
        Request::BeginInvitePasskey(BeginInvitePasskey {
            code: "c".into(),
            username: "ann".into(),
            display_name: None,
        }),
        Request::RedeemInviteWithPasskey(RedeemInviteWithPasskey {
            code: "c".into(),
            finish: passkey_registration(),
            remember: false,
        }),
        Request::LookupInvite(LookupInvite { code: "c".into() }),
        Request::BeginPortableSignIn,
        Request::FinishPortableSignIn(portable_sign_in()),
        Request::RedeemPortableInvite(RedeemPortableInvite {
            code: "c".into(),
            sign_in: portable_sign_in(),
        }),
        Request::IdentityRecord {
            user: PortableUserId::from_bytes([1; 32]).unwrap(),
        },
        Request::IdentityRecordByHandle { handle: [0; 32] },
        Request::OfferPairing(pairing::PairingOffer {
            code: relay_code(),
            device_key: device_key(),
            name: "phone".into(),
        }),
        Request::FetchPairing { code: relay_code() },
        Request::AnswerPairing {
            code: relay_code(),
            answer: pairing::PairingAnswer {
                credential: Box::new(credential()),
                state: None,
                servers: Vec::new(),
            },
        },
        Request::CollectPairing { code: relay_code() },
        Request::Libraries,
        Request::Items {
            library: library(),
            offset: 0,
            limit: 1,
            sort: None,
            filter: None,
        },
        Request::ItemFilterValues {
            library: library(),
            scope: None,
        },
        Request::Item { id: id() },
        Request::NextEpisode {
            item: id(),
            mode: NextMode::InOrder,
            specials: false,
        },
        Request::ShowNext { show: id() },
        Request::EpisodeOrder { show: id() },
        Request::ShowEpisodes { show: id() },
        Request::SetEpisodeOrder {
            show: id(),
            order: spoolframe_types::EpisodeOrder::Seasons,
        },
        Request::Search(SearchRequest {
            query: "q".into(),
            limit: 1,
            scope: spoolframe_types::SearchScope::All,
            kind: None,
            library: None,
        }),
        Request::PersonItems {
            person: PersonId::new(Namespace::Plex, "1").unwrap(),
            offset: 0,
            limit: 1,
        },
        Request::Tracks { id: id() },
        Request::WhoAmI,
        Request::Logout,
        Request::ListSessions,
        Request::PlaybackPlan {
            id: id(),
            selection: None,
            bitmap: BitmapSubtitles::Auto,
            display: None,
        },
        Request::StartPlayback {
            id: id(),
            selection: None,
            start_ms: None,
            bitmap: BitmapSubtitles::Auto,
            quality: Quality::Original,
            display: None,
            capabilities: None,
            onward_share: None,
            source: None,
        },
        Request::StopPlayback { handle: handle() },
        Request::PlaybackRevision { handle: handle() },
        Request::SeekPlayback {
            handle: handle(),
            position_ms: 0,
        },
        Request::SetPin {
            pin: "1234".into(),
            proof: None,
        },
        Request::ClearPin {
            proof: PinProof::Pin { pin: "1234".into() },
        },
        Request::UnlockProfile { pin: "1234".into() },
        Request::ListDevices,
        Request::BeginPasskeyRegistration,
        Request::FinishPasskeyRegistration(passkey_registration()),
        Request::ListPasskeys,
        Request::RenamePasskey {
            id: "k".into(),
            name: "n".into(),
        },
        Request::RemovePasskey { id: "k".into() },
        Request::ConfirmPassword(ConfirmPassword {
            password: "pw".into(),
        }),
        Request::ChangePassword(ChangePassword {
            current_password: "a".into(),
            new_password: "b".into(),
        }),
        Request::BeginConfirmPasskey,
        Request::FinishConfirmPasskey(passkey_assertion()),
        Request::GetPlexLink,
        Request::SetPinRequired {
            device: None,
            required: true,
        },
        Request::LookupDeviceSignIn { code: "c".into() },
        Request::ApproveDeviceSignIn {
            code: "c".into(),
            remember: false,
        },
        Request::SetDeviceTrust {
            device: None,
            trusted: true,
            auto_login: false,
        },
        Request::ForgetDevice { device: "d".into() },
        Request::DenyDeviceSignIn { code: "c".into() },
        Request::ChangeSubtitle {
            handle: handle(),
            subtitle: None,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 0,
            display: None,
            onward_share: None,
        },
        Request::ChangeAudio {
            handle: handle(),
            audio: 0,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 0,
            display: None,
            onward_share: None,
        },
        Request::ChangeQuality {
            handle: handle(),
            quality: Quality::Original,
            bitmap: BitmapSubtitles::Auto,
            position_ms: 0,
            display: None,
            onward_share: None,
        },
        Request::GetManifest {
            handle: handle(),
            kind: ManifestKind::Media,
            variant: 0,
        },
        Request::ReadSubtitle {
            handle: handle(),
            offset: 0,
            version: None,
        },
        Request::ReadSubtitleSegment {
            handle: handle(),
            n: 0,
        },
        Request::GetPreviews { id: id() },
        Request::UpdatePlaybackProgress {
            handle: handle(),
            sequence: 1,
            position_ms: 0,
        },
        Request::UpdateWatchProgress {
            id: id(),
            position_ms: 0,
        },
        Request::SavePosition {
            id: id(),
            position_ms: 0,
            ago_ms: None,
        },
        Request::MarkWatched { id: id() },
        Request::MarkUnwatched { id: id() },
        Request::HideFromContinueWatching { id: id() },
        Request::UnhideFromContinueWatching { id: id() },
        Request::HideShowFromNextUp { show: id() },
        Request::UnhideShowFromNextUp { show: id() },
        Request::BlockShowFromNextUp { show: id() },
        Request::UnblockShowFromNextUp { show: id() },
        Request::ShowsBlockedFromNextUp,
        Request::Home,
        Request::GetTrackPreferences,
        Request::SetTrackPreferences {
            preferences: Default::default(),
        },
        Request::SetTrackOverride {
            id: id(),
            selection: Selection::default(),
        },
        Request::ClearTrackOverride { id: id() },
        Request::TieBegin,
        Request::TieFinish {
            user: PortableUserId::from_bytes([1; 32]).unwrap(),
            proof: TieProof::Root {
                signature: signature(),
                root: None,
                genesis: None,
            },
        },
        Request::Untie {
            user: PortableUserId::from_bytes([1; 32]).unwrap(),
        },
        Request::CreateInvite(invite_admin::CreateInvite {
            kind: invite_admin::InviteKind::CreateUser,
            note: None,
            uses: None,
            expires_in_secs: None,
            role: None,
        }),
        Request::ListInvites,
        Request::RevokeInvite { id: "i".into() },
        Request::HttpPlaybackUrl { handle: handle() },
        Request::PairServer(federation::PairServer { link: "l".into() }),
        Request::ShareLibraries(federation::ShareLibraries {
            server_id: "s".into(),
            libraries: Vec::new(),
        }),
        Request::SetServerRow {
            server_id: "s".into(),
            shown: true,
        },
        Request::RedeemPlayToken(federation::RedeemPlayToken { token: "t".into() }),
        Request::RemoteHints { id: id() },
        Request::RemoteGrant {
            id: id(),
            download: None,
        },
        Request::SetPlayFrom {
            title: id(),
            from: None,
        },
        Request::LeaveServer,
        Request::ListPlaylists,
        Request::GetPlaylist {
            id: "p".into(),
            offset: 0,
            limit: 1,
        },
        Request::CreatePlaylist {
            name: "n".into(),
            kinds: playlists::Kinds::default(),
            visibility: playlists::Visibility::Personal,
        },
        Request::UpdatePlaylist {
            id: "p".into(),
            name: None,
            kinds: None,
            visibility: None,
        },
        Request::EditPlaylist {
            id: "p".into(),
            revision: 0,
            edits: Vec::new(),
        },
        Request::DeletePlaylist { id: "p".into() },
        Request::PinPlaylist {
            id: "p".into(),
            position: 0,
        },
        Request::UnpinPlaylist { id: "p".into() },
        Request::PlayPlaylist {
            id: "p".into(),
            from: None,
            shuffle: false,
            repeat: playlists::Repeat::Off,
            skip_watched: false,
        },
        Request::NextInPlaylist {
            id: "p".into(),
            after: 0,
        },
        Request::UpcomingInPlaylist {
            id: "p".into(),
            limit: 1,
        },
        Request::SetPlaylistSettings {
            id: "p".into(),
            shuffle: false,
            repeat: playlists::Repeat::Off,
            skip_watched: false,
        },
        Request::ImportPlexPlaylists { dry_run: true },
        Request::DismissPinNotes,
        Request::Like { items: vec![id()] },
        Request::Unlike { items: vec![id()] },
        Request::ListShareCandidates {
            id: "p".into(),
            query: "q".into(),
            offset: 0,
            limit: 1,
        },
        Request::RecentlyPlayed {
            kinds: None,
            offset: 0,
            limit: 1,
        },
        Request::RemovePlaylistArt { id: "p".into() },
        Request::SyncSubtitle { id: id(), track: 0 },
        Request::UseOriginalSubtitleTiming { id: id(), track: 0 },
        Request::SetSubtitleOffset {
            id: id(),
            track: 0,
            offset_ms: 0,
        },
        Request::SearchSubtitles {
            id: id(),
            language: None,
        },
        Request::DownloadSubtitle {
            id: id(),
            result: "r".into(),
        },
        Request::RemoveSubtitleDownload {
            id: id(),
            download: "d".into(),
        },
        Request::DownloadOptions {
            id: id(),
            device: None,
        },
        Request::PrepareDownload {
            id: id(),
            source: downloads::DownloadSource::Original,
            tracks: downloads::DownloadTracks::All,
            device: None,
        },
        Request::DownloadStatus {
            ids: vec!["d".into()],
        },
        Request::CancelDownload { id: "d".into() },
        Request::SyncOfflineWatch {
            device_now: 0,
            entries: Vec::new(),
        },
        Request::MusicDownloadChanges {
            artists: vec![id()],
            playlists: Vec::new(),
            liked: false,
            since: None,
        },
        Request::SyncOfflinePlays {
            device_now: 0,
            plays: Vec::new(),
            liked: Vec::new(),
        },
        Request::DownloadAddonOptions { id: id() },
        Request::ReadTrackSubtitle {
            id: id(),
            subtitle: 0,
            offset: 0,
            version: None,
        },
        Request::PrepareAudioAddon { id: id(), audio: 0 },
        Request::SendDiagnostics {
            report: diagnostics::DiagnosticsReport {
                device_model: "m".into(),
                os_name: "o".into(),
                os_version: "1".into(),
                app_name: "a".into(),
                app_version: "1".into(),
                log: String::new(),
                note: None,
            },
        },
        Request::OfferDeviceSignIn {
            device: "d".into(),
            device_name: "n".into(),
            platform: spoolframe_types::Platform::Linux,
            remember: false,
        },
        Request::RecentlyPlayedRow { limit: 1 },
        Request::RecentlyPlayedPreferences,
        Request::SetRecentlyPlayedPreferences {
            preferences: Default::default(),
        },
        Request::FlushCatalog {
            target: FlushTarget::Item { id: id() },
        },
        Request::Unknown,
    ]
}

/// The variant's name, as `Debug` begins.
pub(crate) fn name(request: &Request) -> String {
    format!("{request:?}")
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect()
}

/// The variants `Request` declares in the protocol's source.
fn declared() -> BTreeSet<String> {
    variants(MESSAGES, "Request")
}

/// The variants `enum name` declares in `source`: the names at its first
/// indent.
pub(crate) fn variants(source: &str, name: &str) -> BTreeSet<String> {
    let start = source
        .find(&format!("\npub enum {name} {{\n"))
        .unwrap_or_else(|| panic!("`pub enum {name}` in the protocol's source"));
    let body = &source[start..];
    let body = &body[..body
        .find("\n}\n")
        .unwrap_or_else(|| panic!("the end of `{name}`"))];
    body.lines()
        .skip(2)
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|line| line.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(|line| {
            line.chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect()
        })
        .collect()
}

/// [`samples`] lists every variant `Request` declares, each once: one the
/// protocol adds fails until it is listed, and so is given its row in
/// every table on purpose.
pub(crate) fn assert_every_request_sampled() {
    let sampled: Vec<String> = samples(&own()).iter().map(name).collect();
    let unique: BTreeSet<String> = sampled.iter().cloned().collect();
    assert_eq!(unique.len(), sampled.len(), "a variant is listed twice");
    let declared = declared();
    let missing: Vec<_> = declared.difference(&unique).collect();
    let extra: Vec<_> = unique.difference(&declared).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "samples() must list every Request variant: missing {missing:?}, not declared {extra:?}"
    );
}
