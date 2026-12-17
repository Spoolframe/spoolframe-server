//! What a paired server's token's session (P8-04, P8-07) may ask, for
//! every `Request` the protocol has: each scope, its own item and another,
//! with and without a named download, through client/1's `remote_ask`,
//! `remote_sessions::allows` and `reaches_download`. The table is
//! `remote_matrix.txt`, next to this file; a change to what a remote
//! session reaches changes it, and is seen in review.
//!
//! RFC-016 moves these rules (step 3) and then changes their input from
//! the wire `Request` to a protocol-neutral one (step 21). Neither may
//! change an answer: the table is the proof, recorded before either.
//!
//! Every variant is listed in [`samples`]: one the protocol adds fails
//! [`every_request_is_in_the_matrix`] until it is listed, and so is given
//! its row on purpose. `Request` is `#[non_exhaustive]`, so no `match`
//! here can be exhaustive; its source is read as text instead, as
//! `spoolframe-protocol/tests/non_exhaustive.rs` reads it.
//!
//! `REMOTE_MATRIX_BLESS=1` writes the table this build makes.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use spoolframe_protocol::federation::TokenScope;
use spoolframe_protocol::portable::RootSignature;
use spoolframe_protocol::*;
use spoolframe_server::client::remote_ask;
use spoolframe_server::principal::RemoteServerId;
use spoolframe_server::remote_sessions::{
    Reach, RemoteAsk, RemoteSessionUser, allows, reaches_download,
};
use spoolframe_types::{LibraryId, MediaId, MediaKind, Namespace, PersonId};

const TABLE: &str = include_str!("remote_matrix.txt");
const MESSAGES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../spoolframe-protocol/src/messages.rs"
));
const FEDERATION: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../spoolframe-protocol-types/src/federation.rs"
));

fn item(key: &str) -> MediaId {
    MediaId::new(Namespace::Plex, MediaKind::Movie, key).unwrap()
}

fn own() -> MediaId {
    item("1")
}

fn other() -> MediaId {
    item("2")
}

fn user(scope: TokenScope, download: Option<&str>) -> RemoteSessionUser {
    RemoteSessionUser {
        server: RemoteServerId::from(&ServerId::parse("mzxw6ytbojtg633c").unwrap()),
        user: uuid::Uuid::from_u128(8),
        display_name: "Ann".into(),
        peer: "peer".into(),
        library: "plex:1".into(),
        item: own(),
        scope,
        proxied: false,
        preferences: None,
        download: download.map(str::to_owned),
    }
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

fn library() -> LibraryId {
    LibraryId::new(Namespace::Plex, "1").unwrap()
}

/// One of each `Request`, every item it names being `id`.
fn samples(id: &MediaId) -> Vec<Request> {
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
fn name(request: &Request) -> String {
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
fn variants(source: &str, name: &str) -> BTreeSet<String> {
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

/// `I` for [`Reach::Item`], `H` for [`Reach::Held`], `-` refused.
fn cell(reach: Option<Reach>) -> char {
    match reach {
        Some(Reach::Item) => 'I',
        Some(Reach::Held) => 'H',
        None => '-',
    }
}

/// Every scope a token has, one column pair each. `TokenScope` is
/// `#[non_exhaustive]` too: [`every_token_scope_is_in_the_matrix`] holds
/// this list to its declaration.
const SCOPES: [TokenScope; 3] = [TokenScope::Play, TokenScope::Download, TokenScope::Unknown];

/// The sessions of the columns: scope, and the download a token names.
fn columns() -> Vec<(&'static str, RemoteSessionUser)> {
    let mut columns = Vec::new();
    for scope in SCOPES {
        columns.push((scope.name(), user(scope, None)));
        columns.push((scope.name(), user(scope, Some("dl-1"))));
    }
    columns
}

/// A column's heading: the scope, `+dl` when the token names a download.
fn heading(scope: &str, session: &RemoteSessionUser) -> String {
    let named = if session.download.is_some() {
        "+dl"
    } else {
        ""
    };
    format!("{scope}{named}")
}

/// What `session` may ask with `request`, as client/1 asks it: the
/// request named as a remote ask (RFC-016 step 21), then the rule.
fn asks(session: &RemoteSessionUser, request: &Request) -> Option<Reach> {
    remote_ask(request).and_then(|ask| allows(session, &ask))
}

/// The table: a line per variant, a cell per session and item.
fn table() -> String {
    let columns = columns();
    let mut out = String::from(
        "# What a paired server's token's session may ask (tests/it/remote_matrix.rs).\n\
         # I: allowed, held to where the item is now (Reach::Item); H: allowed, checked where\n\
         # served (Reach::Held); -: Unauthenticated. Each pair of cells: the token's item, another.\n\
         # Columns: scope/download named\n",
    );
    let _ = write!(out, "{:<28}", "request");
    for (scope, session) in &columns {
        let _ = write!(out, " {:>12}", heading(scope, session));
    }
    out.push('\n');
    for (mine, theirs) in samples(&own()).iter().zip(samples(&other()).iter()) {
        let _ = write!(out, "{:<28}", name(mine));
        for (_, session) in &columns {
            let cells = format!(
                "{}{}",
                cell(asks(session, mine)),
                cell(asks(session, theirs))
            );
            let _ = write!(out, " {cells:>12}");
        }
        out.push('\n');
    }
    out.push_str(
        "\n# reaches_download(id, media): the token's item or another, its download or another\n",
    );
    for (scope, session) in &columns {
        let _ = write!(out, "{:<28}", heading(scope, session));
        for media in [own(), other()] {
            for id in ["dl-1", "dl-2"] {
                let reaches = reaches_download(session, id, &media.to_string());
                let _ = write!(out, " {}", if reaches { 'Y' } else { '-' });
            }
        }
        out.push('\n');
    }
    out
}

#[test]
fn every_request_is_in_the_matrix() {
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

/// A scope the protocol adds gets its columns on purpose, as a variant of
/// `Request` gets its row: otherwise the table would not change however
/// that scope's sessions were answered.
#[test]
fn every_token_scope_is_in_the_matrix() {
    let sampled: BTreeSet<String> = SCOPES.iter().map(|s| format!("{s:?}")).collect();
    assert_eq!(sampled.len(), SCOPES.len(), "a scope is listed twice");
    let declared = variants(FEDERATION, "TokenScope");
    assert_eq!(
        sampled, declared,
        "SCOPES must list every TokenScope variant, and the table be blessed again \
         with the new columns"
    );
}

#[test]
fn what_a_remote_session_may_ask_is_unchanged() {
    let made = table();
    // Only `1` rewrites the table: any other value, `0` included, compares.
    if std::env::var_os("REMOTE_MATRIX_BLESS").is_some_and(|v| v == "1") {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/remote_matrix.txt");
        std::fs::write(path, &made).unwrap();
        return;
    }
    if made != TABLE {
        let (now, was): (Vec<_>, Vec<_>) = (made.lines().collect(), TABLE.lines().collect());
        let mut changed: Vec<_> = now
            .iter()
            .zip(&was)
            .filter(|(made, kept)| made != kept)
            .map(|(made, kept)| format!("  was {kept}\n  now {made}"))
            .collect();
        // Lines past the shorter table's end: a row added or gone.
        changed.extend(
            was.iter()
                .skip(now.len())
                .map(|kept| format!("  gone {kept}")),
        );
        changed.extend(
            now.iter()
                .skip(was.len())
                .map(|made| format!("  new  {made}")),
        );
        panic!(
            "what a remote session may ask changed ({} lines; recorded {}, now {}; \
             REMOTE_MATRIX_BLESS=1 writes the new table, to be reviewed as a change of \
             authorization):\n{}",
            changed.len(),
            was.len(),
            now.len(),
            changed.join("\n")
        );
    }
}

/// RFC-007: a paired server's session, of either token, cannot flush what
/// was kept from Plex, not even of its own item: it is `Unauthenticated`
/// as for no session. (The matrix's `FlushCatalog` row holds it for an
/// item; this names each target.)
#[test]
fn a_paired_server_s_session_cannot_flush() {
    for (_, session) in columns() {
        for target in [
            FlushTarget::Item { id: own() },
            FlushTarget::Library { id: library() },
            FlushTarget::Everything,
        ] {
            assert_eq!(asks(&session, &Request::FlushCatalog { target }), None);
        }
    }
}

/// A download's read is a resource request, not a `Request`, so it has
/// no row: a download token's session reads (the download it reaches,
/// checked where the read is served), whether or not the token names one,
/// and no other session does. As the read checked the scope itself
/// before it asked `allows` (RFC-016 step 21).
#[test]
fn only_a_download_token_s_session_reads_a_download() {
    for (_, session) in columns() {
        let expected = (session.scope == TokenScope::Download).then_some(Reach::Held);
        assert_eq!(
            allows(&session, &RemoteAsk::ReadDownload),
            expected,
            "{session:?}"
        );
    }
}
